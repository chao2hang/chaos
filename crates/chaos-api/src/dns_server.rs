//! Embedded local UDP DNS responder for static `dns_hosts` mappings.
//!
//! Only intended to be queried by `dae` via `chaos_hosts: 'udp://127.0.0.1:5353'`.

use std::net::IpAddr;
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::sync::RwLock;

use chaos_core::dns_hosts::{
    build_dns_response, DnsHostRecord, DEFAULT_DNS_HOSTS_ADDR, DEFAULT_DNS_HOST_TTL,
    MAX_DNS_HOST_TTL,
};

pub type SharedDnsHosts = Arc<RwLock<Vec<DnsHostRecord>>>;

/// Resolve the local bind address for the embedded DNS hosts responder.
pub fn resolve_dns_hosts_addr() -> String {
    std::env::var("CHAOS_DNS_HOSTS_ADDR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_DNS_HOSTS_ADDR.to_string())
}

/// Convert SQLite `dns_hosts` rows into compiled in-memory records.
pub fn records_from_rows(rows: &[chaos_store::DnsHost]) -> Vec<DnsHostRecord> {
    rows.iter()
        .filter_map(|row| {
            let ip: IpAddr = match row.ip.trim().parse() {
                Ok(addr) => addr,
                Err(_) => {
                    tracing::warn!(pattern = %row.pattern, ip = %row.ip, "ignoring invalid dns_hosts IP");
                    return None;
                }
            };
            let ttl = if row.ttl <= 0 {
                DEFAULT_DNS_HOST_TTL
            } else {
                (row.ttl as u64).min(MAX_DNS_HOST_TTL as u64) as u32
            };
            Some(DnsHostRecord {
                pattern: row.pattern.clone(),
                ip,
                ttl,
                enabled: row.enabled != 0,
            })
        })
        .collect()
}

/// Spawn the background UDP DNS responder task.
///
/// Logs a warning and exits cleanly if the socket cannot be bound so a port
/// conflict never prevents the control plane API from starting.
pub async fn spawn_dns_hosts_server(addr: String, records: SharedDnsHosts) {
    let socket = match UdpSocket::bind(&addr).await {
        Ok(socket) => socket,
        Err(err) => {
            tracing::warn!(%addr, error = %err, "failed to bind embedded dns_hosts responder");
            return;
        }
    };
    tracing::info!(%addr, "embedded dns_hosts responder listening");

    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            let (len, peer) = match socket.recv_from(&mut buf).await {
                Ok(res) => res,
                Err(err) => {
                    tracing::warn!(error = %err, "dns_hosts recv_from failed");
                    continue;
                }
            };
            let response = {
                let guard = records.read().await;
                build_dns_response(&buf[..len], &guard)
            };
            if let Some(packet) = response {
                if let Err(err) = socket.send_to(&packet, peer).await {
                    tracing::debug!(%peer, error = %err, "dns_hosts send_to failed");
                }
            }
        }
    });
}
