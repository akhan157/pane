use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use anyhow::{Context, Result};
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use qrcode::QrCode;
use qrcode::render::unicode;
use serde::Deserialize;
use tracing::{info, warn};

use crate::interfaces::list_ipv4_interfaces;
use crate::telemetry::NetworkPath;

pub const MDNS_SERVICE_TYPE: &str = "_pane._udp.local.";
pub const DEFAULT_PREFERRED_IFACE: &str = "enp6s0";

/// Renders a scannable UTF-8 terminal QR code using half-block characters (`▀`, `▄`, `█`, ` `).
pub fn render_terminal_qr(payload: &str) -> Result<String> {
    let code = QrCode::new(payload.as_bytes())
        .map_err(|err| anyhow::anyhow!("encode QR code payload: {err}"))?;
    let rendered = code
        .render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build();
    Ok(rendered)
}

/// Returns the IPv4 address bound to a specific network interface, if up.
pub fn detect_iface_ipv4(iface_name: &str) -> Option<Ipv4Addr> {
    list_ipv4_interfaces()
        .into_iter()
        .find(|(name, ip)| name == iface_name && !ip.is_unspecified())
        .map(|(_, ip)| ip)
}

/// Detects the Tailscale IPv4 address (`tailscale0`) if present.
pub fn detect_tailscale_ipv4() -> Option<Ipv4Addr> {
    detect_iface_ipv4("tailscale0").or_else(|| {
        list_ipv4_interfaces()
            .into_iter()
            .find(|(_, ip)| is_tailscale_ip(IpAddr::V4(*ip)))
            .map(|(_, ip)| ip)
    })
}

/// Picks the preferred host IPv4 address:
/// 1. `preferred_iface` (e.g. `enp6s0`)
/// 2. Any non-loopback, non-Tailscale, non-container LAN IPv4
/// 3. `tailscale0`
/// 4. `127.0.0.1`
pub fn detect_preferred_ipv4(preferred_iface: &str) -> (String, Ipv4Addr) {
    let ifaces = list_ipv4_interfaces();

    if let Some((name, ip)) = ifaces
        .iter()
        .find(|(name, ip)| name == preferred_iface && !ip.is_loopback() && !ip.is_unspecified())
    {
        return (name.clone(), *ip);
    }

    if let Some((name, ip)) = ifaces.iter().find(|(name, ip)| {
        !ip.is_loopback()
            && !ip.is_unspecified()
            && !ip.is_link_local()
            && !is_tailscale_ip(IpAddr::V4(*ip))
            && !name.starts_with("docker")
            && !name.starts_with("br-")
            && !name.starts_with("veth")
            && !name.starts_with("virbr")
    }) {
        return (name.clone(), *ip);
    }

    if let Some((name, ip)) = ifaces
        .iter()
        .find(|(_, ip)| is_tailscale_ip(IpAddr::V4(*ip)))
    {
        return (name.clone(), *ip);
    }

    ("lo".to_string(), Ipv4Addr::LOCALHOST)
}

/// Configuration for mDNS `_pane._udp.local.` advertisement.
#[derive(Debug, Clone)]
pub struct MdnsOptions {
    pub host_name: String,
    pub port: u16,
    pub fingerprint_compact: String,
    pub preferred_iface: String,
    pub ipv4: Option<Ipv4Addr>,
    pub tailscale_ipv4: Option<Ipv4Addr>,
}

/// Keeps the `_pane._udp.local.` mDNS advertisement alive until dropped.
pub struct MdnsAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
    bound_iface: String,
    advertised_ip: Ipv4Addr,
}

impl MdnsAdvertiser {
    pub fn advertise(opts: MdnsOptions) -> Result<Self> {
        let daemon = ServiceDaemon::new().context("start mDNS service daemon")?;

        let (bound_iface, advertised_ip) = if let Some(ip) = opts.ipv4 {
            (opts.preferred_iface.clone(), ip)
        } else {
            detect_preferred_ipv4(&opts.preferred_iface)
        };

        // Bind strictly to preferred Ethernet interface (e.g. enp6s0) when available so
        // mDNS doesn't advertise slower Wi-Fi or virtual bridge addresses by mistake.
        if bound_iface != "lo" && detect_iface_ipv4(&bound_iface).is_some() {
            if let Err(err) = daemon.disable_interface(IfKind::All) {
                warn!("mDNS disable_interface(All) failed: {err}");
            } else if let Err(err) = daemon.enable_interface(IfKind::Name(bound_iface.clone())) {
                warn!("mDNS enable_interface({bound_iface}) failed, re-enabling IPv4: {err}");
                let _ = daemon.enable_interface(IfKind::IPv4);
            }
        }

        let clean_host: String = opts
            .host_name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let clean_host = if clean_host.is_empty() {
            "pane-host".to_string()
        } else {
            clean_host
        };
        let host_fqdn = format!("{clean_host}.local.");

        let mut props: Vec<(&str, String)> = vec![
            ("fp", opts.fingerprint_compact),
            ("proto", pane_proto::PROTOCOL_VERSION.to_string()),
            ("host", opts.host_name.clone()),
        ];
        if let Some(ts_ip) = opts.tailscale_ipv4 {
            props.push(("ts", ts_ip.to_string()));
        }
        let prop_refs: Vec<(&str, &str)> = props.iter().map(|(k, v)| (*k, v.as_str())).collect();

        let service_info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &clean_host,
            &host_fqdn,
            IpAddr::V4(advertised_ip),
            opts.port,
            prop_refs.as_slice(),
        )
        .context("build mDNS ServiceInfo")?;

        let fullname = service_info.get_fullname().to_string();
        daemon
            .register(service_info)
            .context("register _pane._udp.local. mDNS service")?;

        info!(
            service = %fullname,
            iface = %bound_iface,
            ip = %advertised_ip,
            port = opts.port,
            "mDNS advertising _pane._udp.local."
        );

        Ok(Self {
            daemon,
            fullname,
            bound_iface,
            advertised_ip,
        })
    }

    pub fn bound_iface(&self) -> &str {
        &self.bound_iface
    }

    pub fn advertised_ip(&self) -> Ipv4Addr {
        self.advertised_ip
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// Checks whether an IP address belongs to Tailscale's CGNAT (`100.64.0.0/10`) or ULA (`fd7a:115c:a1e0::/48`) range.
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0
        }
    }
}

#[derive(Debug, Deserialize)]
struct TailscaleStatus {
    #[serde(rename = "Peer", default)]
    peers: HashMap<String, TailscalePeer>,
}

#[derive(Debug, Deserialize)]
struct TailscalePeer {
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Vec<String>,
    #[serde(rename = "CurAddr", default)]
    cur_addr: String,
    #[serde(rename = "Relay", default)]
    relay: String,
    #[serde(rename = "PeerRelay", default)]
    peer_relay: String,
}

/// Pure parser for `tailscale status --json` output to classify a peer's connection path.
pub fn parse_tailscale_status_json(json: &str, peer_ip: IpAddr) -> NetworkPath {
    if !is_tailscale_ip(peer_ip) {
        return NetworkPath::LanDirect;
    }

    let peer_str = peer_ip.to_string();
    let parsed: TailscaleStatus = match serde_json::from_str(json) {
        Ok(s) => s,
        Err(_) => {
            return NetworkPath::TailscaleDerp {
                relay: "unknown".to_string(),
            };
        }
    };

    for peer in parsed.peers.values() {
        if peer.tailscale_ips.iter().any(|ip| ip == &peer_str) {
            let cur = peer.cur_addr.trim();
            if !cur.is_empty() {
                return NetworkPath::TailscaleDirect {
                    endpoint: cur.to_string(),
                };
            }
            let relay = if !peer.peer_relay.trim().is_empty() {
                format!("peer:{}", peer.peer_relay.trim())
            } else {
                peer.relay.trim().to_string()
            };
            return NetworkPath::TailscaleDerp { relay };
        }
    }

    // Peer is in Tailscale IP range but not listed with a direct CurAddr yet -> treat cautiously
    NetworkPath::TailscaleDerp {
        relay: "unlisted".to_string(),
    }
}

/// Queries local Tailscale daemon (`tailscale status --json`) to detect whether `peer_ip`
/// is arriving via direct UDP, Tailscale DERP relay, or local LAN.
pub async fn detect_tailscale_path(peer_ip: IpAddr) -> NetworkPath {
    if !is_tailscale_ip(peer_ip) {
        return NetworkPath::LanDirect;
    }

    let mut cmd = tokio::process::Command::new("tailscale");
    cmd.args(["status", "--json"]);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let cmd = cmd.output();

    match tokio::time::timeout(Duration::from_secs(2), cmd).await {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_tailscale_status_json(&stdout, peer_ip)
        }
        Ok(Ok(out)) => {
            warn!(
                code = ?out.status.code(),
                "tailscale status --json returned non-zero; assuming DERP conservative path"
            );
            NetworkPath::TailscaleDerp {
                relay: "unknown".to_string(),
            }
        }
        Ok(Err(err)) => {
            warn!("failed to run tailscale CLI: {err}; assuming DERP conservative path");
            NetworkPath::TailscaleDerp {
                relay: "unknown".to_string(),
            }
        }
        Err(_) => {
            warn!("tailscale status --json timed out; assuming DERP conservative path");
            NetworkPath::TailscaleDerp {
                relay: "timeout".to_string(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_renders_non_empty_unicode() {
        let uri = "pane://192.168.1.20:48990?fp=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let qr = render_terminal_qr(uri).unwrap();
        assert!(qr.lines().count() >= 15);
        assert!(qr.contains('▀') || qr.contains('▄') || qr.contains('█'));
    }

    #[test]
    fn tailscale_status_classifies_direct_vs_derp_vs_lan() {
        let sample = r#"{
            "Peer": {
                "nodekey:aaa": {
                    "TailscaleIPs": ["100.80.1.5", "fd7a:115c:a1e0::1"],
                    "CurAddr": "192.168.1.99:41641",
                    "Relay": "nyc"
                },
                "nodekey:bbb": {
                    "TailscaleIPs": ["100.80.2.9"],
                    "CurAddr": "",
                    "Relay": "nyc"
                }
            }
        }"#;

        assert_eq!(
            parse_tailscale_status_json(sample, "192.168.1.50".parse().unwrap()),
            NetworkPath::LanDirect
        );
        assert_eq!(
            parse_tailscale_status_json(sample, "100.80.1.5".parse().unwrap()),
            NetworkPath::TailscaleDirect {
                endpoint: "192.168.1.99:41641".into()
            }
        );
        assert_eq!(
            parse_tailscale_status_json(sample, "100.80.2.9".parse().unwrap()),
            NetworkPath::TailscaleDerp {
                relay: "nyc".into()
            }
        );
    }

    #[test]
    fn tailscale_ip_range_check() {
        assert!(is_tailscale_ip("100.101.102.103".parse().unwrap()));
        assert!(is_tailscale_ip("100.64.0.1".parse().unwrap()));
        assert!(is_tailscale_ip(
            "fd7a:115c:a1e0::ab35:ae73".parse().unwrap()
        ));
        assert!(!is_tailscale_ip("192.168.1.20".parse().unwrap()));
        assert!(!is_tailscale_ip("100.128.0.1".parse().unwrap()));
    }
}
