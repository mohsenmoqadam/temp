use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RegisterRequest {
    pub token: String,
    pub client_id: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RegisterResponse {
    pub network_name: String,
    pub cidr: String,
    pub assigned_ip: String,
    pub peer_ips: Vec<String>,
    pub tunnel_endpoint: String,
    pub protocol_version: u16,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TunnelHandshake {
    pub token: String,
    pub client_id: String,
    pub protocol_version: u16,
}
