use anyhow::{Context, Result};
use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
use protocol::{RegisterRequest, RegisterResponse, TunnelHandshake, PROTOCOL_VERSION};
use serde::Deserialize;
use std::{collections::HashMap, fs, net::SocketAddr, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, RwLock},
};
use tracing::{error, info, warn};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_target(false)
        .init();

    let config_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "server-config.yaml".to_string());

    let settings = ServerSettings::from_file(&config_path)
        .with_context(|| format!("failed to load config from {}", config_path))?;

    let http_addr = settings.http_listen;
    let tunnel_addr = settings.tunnel_listen;
    let state = Arc::new(AppState::new(settings));

    info!("HTTP control plane listening on {}", http_addr);
    info!("Tunnel endpoint listening on {}", tunnel_addr);

    let http_listener = TcpListener::bind(http_addr).await?;
    let http_app = Router::new()
        .route("/register", post(register_handler))
        .with_state(state.clone());

    let http_task = tokio::spawn(async move {
        if let Err(err) = axum::serve(http_listener, http_app.into_make_service()).await {
            error!(error = ?err, "http server terminated");
        }
    });

    let tunnel_task = tokio::spawn(run_tunnel_listener(tunnel_addr, state));

    let (_, tunnel_result) = tokio::join!(http_task, tunnel_task);
    tunnel_result??;
    Ok(())
}

async fn register_handler(
    State(state): State<Arc<AppState>>,
    Json(request): Json<RegisterRequest>,
) -> Result<Json<RegisterResponse>, (StatusCode, String)> {
    let network = state
        .settings
        .network_by_token(&request.token)
        .ok_or_else(|| (StatusCode::UNAUTHORIZED, "invalid token".to_string()))?;

    let client = network
        .client(&request.client_id)
        .ok_or_else(|| (StatusCode::FORBIDDEN, "unknown client id".to_string()))?;

    let peer_ips = network
        .clients
        .iter()
        .filter(|peer| peer.id != request.client_id)
        .map(|peer| peer.address.clone())
        .collect::<Vec<_>>();

    let response = RegisterResponse {
        network_name: network.name.clone(),
        cidr: network.cidr.clone(),
        assigned_ip: client.address.clone(),
        peer_ips,
        tunnel_endpoint: state.settings.tunnel_listen.to_string(),
        protocol_version: PROTOCOL_VERSION,
    };

    Ok(Json(response))
}

async fn run_tunnel_listener(addr: SocketAddr, state: Arc<AppState>) -> Result<()> {
    let listener = TcpListener::bind(addr).await?;
    loop {
        let (socket, peer_addr) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_tunnel_connection(socket, state).await {
                warn!(error = ?err, remote = %peer_addr, "tunnel connection closed");
            }
        });
    }
}

async fn handle_tunnel_connection(stream: TcpStream, state: Arc<AppState>) -> Result<()> {
    let peer_addr = stream.peer_addr().ok();
    let mut stream = stream;

    let handshake = read_handshake(&mut stream).await?;
    if handshake.protocol_version != PROTOCOL_VERSION {
        anyhow::bail!(
            "protocol mismatch: got {}, expected {}",
            handshake.protocol_version,
            PROTOCOL_VERSION
        );
    }

    let network = state
        .settings
        .network_by_token(&handshake.token)
        .context("invalid token in handshake")?;
    network
        .client(&handshake.client_id)
        .context("unknown client id in handshake")?;

    info!(
        client = %handshake.client_id,
        network = %network.name,
        remote = ?peer_addr,
        "client connected to tunnel"
    );

    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);

    state
        .register_client(handshake.client_id.clone(), handshake.token.clone(), tx)
        .await;

    let writer_client_id = handshake.client_id.clone();
    let writer_state = state.clone();
    let writer_handle = tokio::spawn(async move {
        while let Some(packet) = rx.recv().await {
            if let Err(err) = write_packet(&mut writer, &packet).await {
                warn!(
                    client = %writer_client_id,
                    error = ?err,
                    "failed to write packet to client"
                );
                break;
            }
        }
        writer_state.unregister_client(&writer_client_id).await;
    });

    loop {
        let packet = match read_packet(&mut reader).await {
            Ok(packet) => packet,
            Err(err) => {
                if !err.kind().should_log_as_disconnect() {
                    warn!(
                        client = %handshake.client_id,
                        error = ?err,
                        "failed to read packet from client"
                    );
                }
                break;
            }
        };
        state
            .broadcast(&handshake.token, &handshake.client_id, packet)
            .await;
    }

    state.unregister_client(&handshake.client_id).await;
    let _ = writer_handle.await;
    Ok(())
}

async fn read_handshake(stream: &mut TcpStream) -> Result<TunnelHandshake> {
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf).await?;
    let len = u16::from_be_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    let handshake: TunnelHandshake = serde_json::from_slice(&buf)?;
    Ok(handshake)
}

async fn read_packet<R>(reader: &mut R) -> std::io::Result<Vec<u8>>
where
    R: AsyncReadExt + Unpin,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn write_packet<W>(writer: &mut W, packet: &[u8]) -> std::io::Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let len = packet.len() as u32;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(packet).await?;
    writer.flush().await
}

struct AppState {
    settings: ServerSettings,
    connections: RwLock<HashMap<String, ClientConnection>>,
}

impl AppState {
    fn new(settings: ServerSettings) -> Self {
        Self {
            settings,
            connections: RwLock::new(HashMap::new()),
        }
    }

    async fn register_client(
        &self,
        client_id: String,
        network_token: String,
        sender: mpsc::Sender<Vec<u8>>,
    ) {
        self.connections.write().await.insert(
            client_id,
            ClientConnection {
                network_token,
                sender,
            },
        );
    }

    async fn unregister_client(&self, client_id: &str) {
        self.connections.write().await.remove(client_id);
    }

    async fn broadcast(&self, network_token: &str, origin: &str, packet: Vec<u8>) {
        let mut stale = Vec::new();
        {
            let connections = self.connections.read().await;
            for (client_id, conn) in connections.iter() {
                if client_id == origin {
                    continue;
                }
                if conn.network_token != network_token {
                    continue;
                }
                if let Err(err) = conn.sender.send(packet.clone()).await {
                    warn!(client = %client_id, error = ?err, "failed to enqueue packet");
                    stale.push(client_id.clone());
                }
            }
        }

        if !stale.is_empty() {
            let mut connections = self.connections.write().await;
            for client_id in stale {
                connections.remove(&client_id);
            }
        }
    }
}

struct ClientConnection {
    network_token: String,
    sender: mpsc::Sender<Vec<u8>>,
}

#[derive(Debug, Deserialize, Clone)]
struct RawConfig {
    http_listen: String,
    tunnel_listen: String,
    networks: Vec<RawNetwork>,
}

#[derive(Debug, Deserialize, Clone)]
struct RawNetwork {
    name: String,
    token: String,
    cidr: String,
    clients: Vec<RawClient>,
}

#[derive(Debug, Deserialize, Clone)]
struct RawClient {
    id: String,
    address: String,
}

#[derive(Clone)]
struct ServerSettings {
    http_listen: SocketAddr,
    tunnel_listen: SocketAddr,
    networks: HashMap<String, NetworkConfig>,
}

impl ServerSettings {
    fn from_file(path: &str) -> Result<Self> {
        let contents = fs::read_to_string(path)?;
        let raw: RawConfig = serde_yaml::from_str(&contents)?;

        let http_listen: SocketAddr = raw.http_listen.parse()?;
        let tunnel_listen: SocketAddr = raw.tunnel_listen.parse()?;
        let mut networks = HashMap::new();

        for network in raw.networks {
            if networks.contains_key(&network.token) {
                anyhow::bail!("duplicate token {} in config", network.token);
            }
            let token = network.token.clone();
            networks.insert(
                token,
                NetworkConfig {
                    name: network.name,
                    cidr: network.cidr,
                    clients: network
                        .clients
                        .into_iter()
                        .map(|client| ClientConfig {
                            id: client.id,
                            address: client.address,
                        })
                        .collect(),
                },
            );
        }

        Ok(Self {
            http_listen,
            tunnel_listen,
            networks,
        })
    }

    fn network_by_token(&self, token: &str) -> Option<&NetworkConfig> {
        self.networks.get(token)
    }
}

#[derive(Clone)]
struct NetworkConfig {
    name: String,
    cidr: String,
    clients: Vec<ClientConfig>,
}

impl NetworkConfig {
    fn client(&self, client_id: &str) -> Option<&ClientConfig> {
        self.clients.iter().find(|c| c.id == client_id)
    }
}

#[derive(Clone)]
struct ClientConfig {
    id: String,
    address: String,
}

trait IoErrorExt {
    fn should_log_as_disconnect(&self) -> bool;
}

impl IoErrorExt for std::io::ErrorKind {
    fn should_log_as_disconnect(&self) -> bool {
        matches!(
            self,
            std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
        )
    }
}
