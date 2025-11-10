use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use protocol::{RegisterRequest, RegisterResponse, TunnelHandshake, PROTOCOL_VERSION};
use reqwest::blocking::Client as HttpClient;
use std::{
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, TcpStream},
    sync::mpsc::{self, TryRecvError},
    thread,
    time::Duration,
};
use tun::{create, Configuration, Device as _, Layer};

const MAX_PACKET_SIZE: usize = 65535;

#[derive(Debug, Parser)]
#[command(
    author,
    version,
    about = "POC client for simple private network overlay"
)]
struct Cli {
    /// Base URL for the control-plane API (e.g. http://server:8080)
    #[arg(long, default_value = "http://127.0.0.1:8080")]
    server: String,

    /// Optional override for the tunnel endpoint (host:port)
    #[arg(long)]
    tunnel: Option<String>,

    /// Shared credential for the network
    #[arg(long)]
    token: String,

    /// Logical client identifier
    #[arg(long, value_name = "ID")]
    client_id: String,

    /// Desired TUN interface name
    #[arg(long, default_value = "tun-poc0")]
    interface: String,

    /// Optional MTU to set on the TUN interface
    #[arg(long)]
    mtu: Option<u16>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    run(cli)
}

fn run(cli: Cli) -> Result<()> {
    let http = HttpClient::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("failed to build HTTP client")?;

    let register_response = register(&cli, &http)?;
    if register_response.protocol_version != PROTOCOL_VERSION {
        bail!(
            "protocol mismatch: server={}, client={}",
            register_response.protocol_version,
            PROTOCOL_VERSION
        );
    }

    let tunnel_endpoint = cli
        .tunnel
        .clone()
        .unwrap_or(register_response.tunnel_endpoint.clone());

    println!(
        "Joined network '{}' (cidr: {}) as {}",
        register_response.network_name, register_response.cidr, register_response.assigned_ip
    );
    if register_response.peer_ips.is_empty() {
        println!("No peers listed in configuration yet");
    } else {
        println!("Peers: {}", register_response.peer_ips.join(", "));
    }
    println!("Tunnel endpoint: {}", tunnel_endpoint);

    let (_network_ip, prefix) = parse_cidr(&register_response.cidr)?;
    let assigned_ip = register_response
        .assigned_ip
        .parse::<Ipv4Addr>()
        .context("invalid assigned IP from server")?;

    let mut config = Configuration::default();
    config
        .name(&cli.interface)
        .layer(Layer::L3)
        .address(assigned_ip)
        .netmask(prefix_to_netmask(prefix))
        .up();

    if let Some(mtu) = cli.mtu {
        config.mtu(mtu as i32);
    }

    let device = create(&config).context("failed to create TUN interface")?;
    let actual_name = device.name().unwrap_or_else(|_| cli.interface.clone());
    println!("TUN device ready: {}", actual_name);

    device
        .set_nonblock()
        .context("failed to set TUN device non-blocking")?;

    let (mut tun_reader, mut tun_writer) = device.split();

    let mut tunnel_stream =
        TcpStream::connect(&tunnel_endpoint).context("failed to connect tunnel socket")?;
    tunnel_stream
        .set_nodelay(true)
        .context("failed to configure TCP_NODELAY")?;

    send_handshake(
        &mut tunnel_stream,
        &TunnelHandshake {
            token: cli.token.clone(),
            client_id: cli.client_id.clone(),
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .context("failed to send tunnel handshake")?;

    let mut server_reader = tunnel_stream
        .try_clone()
        .context("failed to clone tunnel stream for reading")?;
    let server_writer = tunnel_stream;

    let (tx_shutdown, rx_shutdown) = mpsc::channel();

    let writer_handle = thread::spawn({
        let client_id = cli.client_id.clone();
        move || -> Result<()> {
            let mut buf = vec![0u8; MAX_PACKET_SIZE];
            let mut writer = server_writer;

            loop {
                match rx_shutdown.try_recv() {
                    Ok(_) | Err(TryRecvError::Disconnected) => {
                        println!("{}: writer thread shutting down", client_id);
                        break;
                    }
                    Err(TryRecvError::Empty) => {}
                }

                let size = match tun_reader.read(&mut buf) {
                    Ok(size) if size == 0 => continue,
                    Ok(size) => size,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(err) => {
                        return Err(anyhow!("error reading from TUN: {}", err));
                    }
                };

                if let Err(err) = send_packet(&mut writer, &buf[..size]) {
                    return Err(anyhow!("failed to forward packet to server: {}", err));
                }
            }

            Ok(())
        }
    });

    let result = receive_loop(&cli.client_id, &mut server_reader, &mut tun_writer);

    // Notify writer thread to exit and join.
    let _ = tx_shutdown.send(());
    let writer_result = writer_handle
        .join()
        .unwrap_or_else(|_| Err(anyhow!("writer thread panicked")));

    result?;
    writer_result?;

    Ok(())
}

fn register(cli: &Cli, http: &HttpClient) -> Result<RegisterResponse> {
    let url = format!("{}/register", cli.server.trim_end_matches('/'));

    let response = http
        .post(url)
        .json(&RegisterRequest {
            token: cli.token.clone(),
            client_id: cli.client_id.clone(),
        })
        .send()
        .context("HTTP request to register failed")?
        .error_for_status()
        .context("registration returned error status")?;

    response
        .json::<RegisterResponse>()
        .context("failed to parse registration response")
}

fn parse_cidr(cidr: &str) -> Result<(Ipv4Addr, u8)> {
    let mut parts = cidr.split('/');
    let ip_str = parts
        .next()
        .ok_or_else(|| anyhow!("missing IP part in CIDR {}", cidr))?;
    let prefix_str = parts
        .next()
        .ok_or_else(|| anyhow!("missing prefix in CIDR {}", cidr))?;

    let network_ip = ip_str
        .parse::<Ipv4Addr>()
        .context("invalid CIDR network address")?;
    let prefix = prefix_str
        .parse::<u8>()
        .context("invalid CIDR prefix length")?;
    if prefix > 32 {
        bail!("invalid CIDR prefix length {}", prefix);
    }
    Ok((network_ip, prefix))
}

fn prefix_to_netmask(prefix: u8) -> Ipv4Addr {
    if prefix == 0 {
        return Ipv4Addr::new(0, 0, 0, 0);
    }

    let mask = u32::MAX.checked_shl(32 - prefix as u32).unwrap_or(0);
    Ipv4Addr::from(mask)
}

fn send_handshake(stream: &mut TcpStream, handshake: &TunnelHandshake) -> Result<()> {
    let payload = serde_json::to_vec(handshake)?;
    if payload.len() > u16::MAX as usize {
        bail!("handshake payload too large");
    }
    let len = payload.len() as u16;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(&payload)?;
    stream.flush()?;
    Ok(())
}

fn send_packet(stream: &mut TcpStream, packet: &[u8]) -> std::io::Result<()> {
    let len = packet.len() as u32;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(packet)?;
    stream.flush()
}

fn receive_loop(
    client_id: &str,
    stream: &mut TcpStream,
    tun_writer: &mut tun::platform::posix::Writer,
) -> Result<()> {
    loop {
        let packet = match read_packet(stream) {
            Ok(packet) => packet,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                println!("{}: server closed the tunnel", client_id);
                break;
            }
            Err(err) => {
                return Err(anyhow!("error reading from tunnel: {}", err));
            }
        };

        tun_writer
            .write_all(&packet)
            .context("failed to write packet to TUN device")?;
    }

    Ok(())
}

fn read_packet(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_PACKET_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("packet too large: {} bytes", len),
        ));
    }

    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}
