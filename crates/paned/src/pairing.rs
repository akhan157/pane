//! Links that let a new device in.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use pane_transport::auth::ClientStore;
use pane_transport::{
    DEFAULT_PREFERRED_IFACE, Identity, detect_preferred_ipv4, detect_tailscale_ipv4,
};

use crate::system;

pub struct Pairing {
    pub name: String,
    pub identity: Identity,
    pub clients: ClientStore,
    pub port: u16,
}

impl Pairing {
    pub fn load(config_dir: &Path, port: u16) -> Result<Self> {
        let name = system::host_name();
        Ok(Self {
            identity: Identity::load_or_generate(&config_dir.join("identity.der"), &name)?,
            clients: ClientStore::new(config_dir),
            name,
            port,
        })
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.identity.fingerprint_sha256
    }

    /// A link that works once, and when it expires. Every address a phone might reach this PC at
    /// travels in it: the app tries them all.
    pub fn link(&self, hours: u64) -> Result<(String, u64)> {
        let ttl = hours.clamp(1, 24 * 7) * 3600;
        let (_, lan) = detect_preferred_ipv4(DEFAULT_PREFERRED_IFACE);
        let mut uri = self.identity.pairing_uri(lan.to_string(), self.port);
        uri.tailscale_ip = detect_tailscale_ipv4().map(|ip| ip.to_string());
        uri.host_name = Some(self.name.clone());
        uri.token = Some(self.clients.create_token(ttl)?);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Ok((uri.to_uri_string(), now + ttl))
    }
}
