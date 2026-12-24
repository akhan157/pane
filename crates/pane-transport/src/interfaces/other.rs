use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result};

/// Windows sends from the interface that owns the source address, and quinn replies from the
/// address a packet was sent to.
pub const NEEDS_SOCKET_PER_INTERFACE: bool = false;

pub fn bind_shared_udp(addr: SocketAddr, interface: Option<&str>) -> Result<UdpSocket> {
    anyhow::ensure!(interface.is_none(), "not supported on this system");
    UdpSocket::bind(addr).with_context(|| format!("bind {addr}"))
}

pub fn interface_index(name: &str) -> Option<u32> {
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find(|i| i.name == name)?
        .index
}

pub fn list_ipv4_interfaces() -> Vec<(String, Ipv4Addr)> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(ip) => Some((i.name, ip)),
            IpAddr::V6(_) => None,
        })
        .collect()
}
