## Transparent LAN POC

This proof of concept connects multiple private LANs over the internet while keeping workloads on their original `192.168.x.x` ranges. The design is intentionally simple:

- A control-plane server reads YAML configuration, authenticates clients, hands out static IP assignments, and relays packets between tunnels.
- A CLI client registers with the server, brings up a TUN interface, and shuttles raw IP packets over a TCP tunnel.

Both components are written in plain Rust with minimal dependencies so that you can evolve the architecture later (e.g. replace TCP with WireGuard, add persistent storage, etc.).

---

### Repository layout

- `server/` – control-plane and relay service.
- `client/` – CLI agent that runs on each site.
- `protocol/` – shared structs (`RegisterRequest`, handshake messages, protocol version).
- `server/example-config.yaml` – starter configuration for a two-site test.

---

### Build

```bash
cargo build --release
```

Release binaries land in `target/release/server` and `target/release/client`.

> **Note:** creating TUN interfaces requires root (or CAP_NET_ADMIN). Run the client binary with `sudo` or inside a privileged container.

---

### Server configuration

The server reads a YAML file that declares listening addresses, a shared token per network, and static IP assignments:

```yaml
# server/example-config.yaml
http_listen: "0.0.0.0:8080"
tunnel_listen: "0.0.0.0:7000"
networks:
  - name: "demo-net"
    token: "demo-token"
    cidr: "10.10.0.0/24"
    clients:
      - id: "tehran"
        address: "10.10.0.2"
      - id: "berlin"
        address: "10.10.0.3"
```

Tokens authenticate the CLI; client IDs must match entries in the config.

---

### Run the server

```bash
cargo run -p server -- server/example-config.yaml
```

The process starts an HTTP control plane on `:8080` and a TCP tunnel listener on `:7000`. Logs show when clients register and when packets are forwarded.

---

### Run clients on bare metal

1. In two separate shells (or hosts), run:

   ```bash
   sudo ./target/release/client \
     --server http://SERVER_IP:8080 \
     --tunnel SERVER_IP:7000 \
     --token demo-token \
     --client-id tehran \
     --interface tun-tehran
   ```

   ```bash
   sudo ./target/release/client \
     --server http://SERVER_IP:8080 \
     --tunnel SERVER_IP:7000 \
     --token demo-token \
     --client-id berlin \
     --interface tun-berlin
   ```

   Replace `SERVER_IP` with the actual address of the server host.

2. The CLI creates `tun-*` interfaces, assigns the IP from the control plane, and begins forwarding. You can verify connectivity with:

   ```bash
   # on tehran workload
   ping 10.10.0.3
   ```

   ```bash
   # on berlin workload
   ping 10.10.0.2
   ```

---

### Quick Docker smoke test

The clients rely on `/dev/net/tun`, so Docker containers must run with `--privileged` and (for simplicity) `--network host`.

1. Start the server on the host:

   ```bash
   cargo run -p server -- server/example-config.yaml
   ```

2. Launch two privileged Rust containers for the clients:

   ```bash
   # Terminal A
   docker run --rm -it --privileged --network host \
     -v "$PWD":/workspace -w /workspace rust:1.82 \
     bash -c "apt-get update && apt-get install -y iproute2 && \
              cargo build --release -p client && \
              sudo ./target/release/client \
                --server http://127.0.0.1:8080 \
                --tunnel 127.0.0.1:7000 \
                --token demo-token \
                --client-id tehran \
                --interface tun-tehran"
   ```

   ```bash
   # Terminal B
   docker run --rm -it --privileged --network host \
     -v "$PWD":/workspace -w /workspace rust:1.82 \
     bash -c "apt-get update && apt-get install -y iproute2 && \
              cargo build --release -p client && \
              sudo ./target/release/client \
                --server http://127.0.0.1:8080 \
                --tunnel 127.0.0.1:7000 \
                --token demo-token \
                --client-id berlin \
                --interface tun-berlin"
   ```

   Each container builds the client (cached after the first run), brings up a TUN device, and connects to the host server. Use `ping` inside either container to confirm packet flow through the overlay network.

---

### Docker Compose workflow

You can launch the control-plane server and two clients with a single command by using the included `docker-compose.yml`:

1. Build the shared Rust image once (installs `iproute2`, `iputils-ping`, and `curl`, and seeds Cargo caches):
   ```bash
   docker compose build
   ```
2. Bring up the full stack—Compose spawns the server plus both clients, reusing the host source tree via bind mounts:
   ```bash
   docker compose up
   ```
   The client containers wait until the control plane accepts registrations before they configure their tunnels.
3. Run connectivity checks from within either client container:
   ```bash
   docker compose exec client_tehran ping 10.10.0.3
   ```
4. When finished, stop the processes and clean up the ephemeral containers/networks:
   ```bash
   docker compose down
   ```

---

### Next steps

- Replace the TCP tunnel with WireGuard or QUIC for strong encryption.
- Persist network membership in a datastore rather than YAML.
- Add dynamic IP allocation and health monitoring.
- Expose metrics / admin API for observability.
