pub mod clip;
pub mod congestion;
pub mod flow;
pub mod pairing;
pub mod repair;
pub mod telemetry;

#[cfg(not(target_os = "android"))]
pub mod auth;

#[cfg(not(target_os = "android"))]
pub mod discovery;

#[cfg(not(target_os = "android"))]
mod interfaces;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use pane_proto::{
    ControlMessage, MAX_CONTROL_MSG_BYTES, PairingUri, decode_body, encode_framed,
    format_fingerprint_colon, format_fingerprint_compact,
};
use quinn::{Connection, Endpoint, RecvStream, SendStream, TransportConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use sha2::{Digest, Sha256};

#[cfg(not(target_os = "android"))]
pub use discovery::{
    DEFAULT_PREFERRED_IFACE, MDNS_SERVICE_TYPE, MdnsAdvertiser, MdnsOptions, detect_iface_ipv4,
    detect_preferred_ipv4, detect_tailscale_ipv4, detect_tailscale_path, is_tailscale_ip,
    parse_tailscale_status_json, render_terminal_qr,
};
pub use flow::{FlowController, LinkBudget};
#[cfg(not(target_os = "android"))]
pub use interfaces::list_ipv4_interfaces;
pub use repair::{FrameAssembler, FrameSender, ReceivedFrame, SentFrame};
pub use telemetry::{FrameTelemetry, NetworkPath, TelemetrySnapshot};

pub const ALPN_PANE: &[u8] = b"pane/2";

/// QUIC application close codes.
pub const CLOSE_NORMAL: u32 = 0;
/// Another session took over; the client must not reconnect by itself.
pub const CLOSE_REPLACED: u32 = 3;
pub const CLOSE_UNAUTHORIZED: u32 = 4;
pub const CLOSE_VERSION: u32 = 5;
/// The daemon is stopping or restarting; reconnecting may work in a moment.
pub const CLOSE_SHUTDOWN: u32 = 6;

/// Returns the shared `ring` TLS crypto provider.
/// `ring` is retained instead of `aws-lc-rs` so `pane-transport` cross-compiles cleanly
/// to `aarch64-linux-android` without requiring CMake/bindgen in Android NDK builds.
#[allow(deprecated)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Self-signed Ed25519 identity (used by the host and by each client) + pinned SHA-256 fingerprint (used for QR pairing).
pub struct Identity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: PrivateKeyDer<'static>,
    pub fingerprint_sha256: [u8; 32],
}

impl Identity {
    pub fn generate(host_name: &str) -> Result<Self> {
        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
        Self::from_key_pair(host_name, key_pair)
    }

    fn from_key_pair(host_name: &str, key_pair: rcgen::KeyPair) -> Result<Self> {
        // Certificate names are ASCII only, device names are not ("José's Phone"). Peers check
        // the fingerprint, never the name, so one that does not fit is left out.
        let mut sans = vec![host_name.to_string(), "localhost".to_string()];
        sans.retain(|name| name.is_ascii());
        sans.dedup();
        let params = rcgen::CertificateParams::new(sans)?;
        let cert = params.self_signed(&key_pair)?;
        let cert_der = cert.der().clone();
        let fingerprint_sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
        Ok(Self {
            cert_der,
            key_der,
            fingerprint_sha256,
        })
    }

    /// `%LOCALAPPDATA%\pane\identity.der`, which only this user and administrators can read.
    #[cfg(windows)]
    pub fn default_identity_path() -> Result<PathBuf> {
        let dir = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
        Ok(PathBuf::from(dir).join("pane").join("identity.der"))
    }

    /// Resolves `~/.config/pane/identity.der` (respecting `$XDG_CONFIG_HOME`).
    #[cfg(not(windows))]
    pub fn default_identity_path() -> Result<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return Ok(PathBuf::from(xdg).join("pane").join("identity.der"));
        }
        let home = std::env::var("HOME").context("HOME environment variable is not set")?;
        Ok(PathBuf::from(home)
            .join(".config")
            .join("pane")
            .join("identity.der"))
    }

    /// Companion certificate path stored next to `identity.der` so the exact X.509 cert
    /// (and therefore its SHA-256 fingerprint) stays identical across restarts.
    fn companion_cert_path(key_path: &Path) -> PathBuf {
        let stem = key_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("identity");
        key_path.with_file_name(format!("{stem}.cert.der"))
    }

    /// Loads a persisted Ed25519 identity from `key_path` (e.g. `~/.config/pane/identity.der`)
    /// or generates and persists a new one on first run.
    pub fn load_or_generate(key_path: &Path, host_name: &str) -> Result<Self> {
        let cert_path = Self::companion_cert_path(key_path);

        if key_path.exists() {
            let key_bytes = std::fs::read(key_path)
                .with_context(|| format!("read host key {}", key_path.display()))?;
            let key_pair = rcgen::KeyPair::try_from(key_bytes.as_slice())
                .with_context(|| format!("parse Ed25519 PKCS#8 key {}", key_path.display()))?;

            if cert_path.exists() {
                let cert_bytes = std::fs::read(&cert_path)
                    .with_context(|| format!("read host cert {}", cert_path.display()))?;
                if !cert_bytes.is_empty() {
                    let cert_der = CertificateDer::from(cert_bytes);
                    let fingerprint_sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();
                    let key_der =
                        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
                    return Ok(Self {
                        cert_der,
                        key_der,
                        fingerprint_sha256,
                    });
                }
            }

            // Key exists but companion cert missing: derive cert from existing key and persist it
            let identity = Self::from_key_pair(host_name, key_pair)?;
            write_file_with_mode(&cert_path, identity.cert_der.as_ref(), 0o644)?;
            return Ok(identity);
        }

        if let Some(parent) = key_path.parent() {
            create_private_dir(parent)
                .with_context(|| format!("create identity dir {}", parent.display()))?;
        }

        let identity = Self::generate(host_name)?;
        write_file_with_mode(key_path, identity.key_der.secret_der(), 0o600)?;
        write_file_with_mode(&cert_path, identity.cert_der.as_ref(), 0o644)?;
        Ok(identity)
    }

    /// Loads or generates the host Ed25519 identity at `~/.config/pane/identity.der`.
    pub fn load_or_generate_default(host_name: &str) -> Result<Self> {
        let path = Self::default_identity_path()?;
        Self::load_or_generate(&path, host_name)
    }

    pub fn fingerprint_hex(&self) -> String {
        format_fingerprint_colon(&self.fingerprint_sha256)
    }

    pub fn fingerprint_compact_hex(&self) -> String {
        format_fingerprint_compact(&self.fingerprint_sha256)
    }

    pub fn pairing_uri(&self, ip: impl Into<String>, port: u16) -> PairingUri {
        PairingUri::new(ip, port, self.fingerprint_sha256)
    }
}

/// Atomically writes `bytes`, with `mode` applied from the moment the file exists. Windows has no
/// modes: files there inherit who may read them from their directory.
fn write_file_with_mode(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    #[cfg(not(unix))]
    let _ = mode;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let write = || -> std::io::Result<()> {
        let mut f = options.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().with_context(|| format!("write {}", path.display()))
}

/// Creates a directory only the current user can look into. One that exists stays as it is.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)
}

/// Atomically writes a file only the current user can read.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    write_file_with_mode(path, bytes, 0o600)
}

/// Verifies that the peer certificate matches the pinned SHA-256 fingerprint from pairing.
#[derive(Debug)]
struct PinnedCertVerifier {
    expected_sha256: [u8; 32],
    crypto_provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if actual == self.expected_sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "host certificate fingerprint mismatch".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.crypto_provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.crypto_provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.crypto_provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Requires a client certificate and proof of its private key, but accepts any identity: an
/// unknown phone must be able to connect far enough to ask for pairing. Whether it is *allowed* to
/// do anything is decided by the session, which checks [`peer_fingerprint`] before all else.
#[derive(Debug)]
struct AnyClientIdentity {
    crypto_provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ClientCertVerifier for AnyClientIdentity {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 required".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        // The only kind of key Pane makes. Others can be large, and slow to check.
        if dss.scheme != SignatureScheme::ED25519 {
            return Err(rustls::Error::General("not a key of Pane".into()));
        }
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.crypto_provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// SHA-256 of the certificate the peer proved ownership of during the TLS handshake.
pub fn peer_fingerprint(conn: &Connection) -> Option<[u8; 32]> {
    let identity = conn.peer_identity()?;
    let certs = identity.downcast_ref::<Vec<CertificateDer<'static>>>()?;
    Some(Sha256::digest(certs.first()?.as_ref()).into())
}

fn build_transport_config() -> Arc<TransportConfig> {
    let mut transport = TransportConfig::default();
    // A dead path should surface in seconds so the client can reconnect. Pinging every 3 s only
    // happens while a session is open; the app closes it after a minute in the background.
    transport.keep_alive_interval(Some(Duration::from_secs(3)));
    transport.max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()));
    transport.congestion_controller_factory(Arc::new(congestion::InteractiveConfig));
    transport.max_concurrent_uni_streams(256u32.into());
    transport.max_concurrent_bidi_streams(8u32.into());
    transport.datagram_receive_buffer_size(Some(256 * 1024));
    transport.datagram_send_buffer_size(256 * 1024);
    Arc::new(transport)
}

fn make_server_config(identity: &Identity) -> Result<quinn::ServerConfig> {
    let provider = crypto_provider();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(AnyClientIdentity {
            crypto_provider: crypto_provider(),
        }))
        .with_single_cert(
            vec![identity.cert_der.clone()],
            identity.key_der.clone_key(),
        )?;
    tls.alpn_protocols = vec![ALPN_PANE.to_vec()];

    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(tls)?,
    ));
    server_config.transport_config(build_transport_config());
    Ok(server_config)
}

pub fn make_server_endpoint(bind_addr: SocketAddr, identity: &Identity) -> Result<Endpoint> {
    Endpoint::server(make_server_config(identity)?, bind_addr).context("bind QUIC server endpoint")
}

/// Like [`make_server_endpoint`], plus one endpoint for each network interface if bound to the
/// wildcard address. Those answer through the interface a packet came in on. The routing table
/// can disagree with that when a PC is on the same network by cable and by Wi-Fi, and many
/// access points do not pass packets from one Wi-Fi device to another.
#[cfg(not(target_os = "android"))]
pub struct Listeners {
    config: quinn::ServerConfig,
    addr: SocketAddr,
    main: Endpoint,
    /// By name and index: an adapter that was removed and came back needs a new socket.
    /// `None` if that did not work out.
    interfaces: std::collections::HashMap<(String, u32), Option<Endpoint>>,
}

#[cfg(not(target_os = "android"))]
impl Listeners {
    pub fn new(bind_addr: SocketAddr, identity: &Identity) -> Result<Self> {
        let config = make_server_config(identity)?;
        let main = if Self::covers_all(bind_addr) {
            // Sockets that share a port would also share it with a second copy of this program.
            drop(std::net::UdpSocket::bind(bind_addr).context("bind QUIC server endpoint")?);
            Self::open(&config, bind_addr, None).context("bind QUIC server endpoint")?
        } else {
            make_server_endpoint(bind_addr, identity)?
        };
        Ok(Self {
            config,
            addr: main.local_addr()?,
            main,
            interfaces: Default::default(),
        })
    }

    fn covers_all(addr: SocketAddr) -> bool {
        interfaces::NEEDS_SOCKET_PER_INTERFACE && addr.is_ipv4() && addr.ip().is_unspecified()
    }

    fn open(
        config: &quinn::ServerConfig,
        addr: SocketAddr,
        interface: Option<&str>,
    ) -> Result<Endpoint> {
        Ok(Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(config.clone()),
            interfaces::bind_shared_udp(addr, interface)?,
            quinn::default_runtime().context("no async runtime")?,
        )?)
    }

    pub fn main(&self) -> &Endpoint {
        &self.main
    }

    pub fn all(&self) -> impl Iterator<Item = &Endpoint> {
        std::iter::once(&self.main).chain(self.interfaces.values().flatten())
    }

    /// Follows network interfaces that came or went. Returns the endpoints that are new.
    pub fn refresh(&mut self) -> Vec<Endpoint> {
        if !Self::covers_all(self.addr) {
            return Vec::new();
        }
        // One that only lost its address keeps its socket and with it the sessions.
        self.interfaces
            .retain(|(name, index), _| interfaces::interface_index(name) == Some(*index));
        let mut new = Vec::new();
        for (name, _) in list_ipv4_interfaces() {
            // Tailscale's interface comes and goes, and is never ambiguous.
            if name == "lo" || name.starts_with("tailscale") {
                continue;
            }
            let Some(index) = interfaces::interface_index(&name) else {
                continue;
            };
            let (config, addr) = (&self.config, self.addr);
            self.interfaces
                .entry((name, index))
                .or_insert_with_key(|(name, _)| match Self::open(config, addr, Some(name)) {
                    Ok(endpoint) => {
                        new.push(endpoint.clone());
                        Some(endpoint)
                    }
                    Err(err) => {
                        tracing::warn!("Replies on {name} follow the routing table: {err:#}");
                        None
                    }
                });
        }
        new
    }
}

pub fn make_client_config(
    pinned_sha256: [u8; 32],
    identity: &Identity,
) -> Result<quinn::ClientConfig> {
    let provider = crypto_provider();
    let verifier = Arc::new(PinnedCertVerifier {
        expected_sha256: pinned_sha256,
        crypto_provider: provider.clone(),
    });
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(
            vec![identity.cert_der.clone()],
            identity.key_der.clone_key(),
        )?;
    tls.alpn_protocols = vec![ALPN_PANE.to_vec()];

    let mut client_config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls)?,
    ));
    client_config.transport_config(build_transport_config());
    Ok(client_config)
}

pub fn make_client_endpoint(pinned_sha256: [u8; 32], identity: &Identity) -> Result<Endpoint> {
    let client_config = make_client_config(pinned_sha256, identity)?;
    let mut endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
    endpoint.set_default_client_config(client_config);
    Ok(endpoint)
}

pub async fn write_control(stream: &mut SendStream, msg: &ControlMessage) -> Result<()> {
    let bytes = encode_framed(msg, MAX_CONTROL_MSG_BYTES)?;
    stream.write_all(&bytes).await?;
    Ok(())
}

pub async fn read_control(stream: &mut RecvStream) -> Result<ControlMessage> {
    Ok(decode_body(
        &read_body(stream, MAX_CONTROL_MSG_BYTES).await?,
    )?)
}

/// One message as it was sent, of at most `most` bytes.
pub async fn read_body(stream: &mut RecvStream, most: usize) -> Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > most {
        return Err(anyhow!("control message too large: {len} bytes"));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    Ok(body)
}

/// Kept as an alias: the same identity type serves both ends.
pub type HostIdentity = Identity;

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use pane_proto::VideoFrameHeader;
    use pane_proto::{FrameKind, MouseButton};

    #[tokio::test]
    async fn any_device_name_gets_a_key_that_connects() {
        let pc = Identity::generate("Büro-PC").unwrap();
        let server = make_server_endpoint("127.0.0.1:0".parse().unwrap(), &pc).unwrap();
        let addr = server.local_addr().unwrap();
        for name in ["José\u{2019}s Phone", "手机", "Plain Phone"] {
            let phone = Identity::generate(name).unwrap();
            let client = make_client_endpoint(pc.fingerprint_sha256, &phone).unwrap();
            let attempt = client.connect(addr, "pane").unwrap();
            let (arrived, conn) =
                tokio::join!(async { server.accept().await.unwrap().await }, attempt);
            assert!(arrived.is_ok() && conn.is_ok(), "{name}");
        }
    }

    #[tokio::test]
    async fn only_keys_like_ours_are_checked() {
        let pc = Identity::generate("pc").unwrap();
        let server = make_server_endpoint("127.0.0.1:0".parse().unwrap(), &pc).unwrap();
        let addr = server.local_addr().unwrap();
        let ecdsa = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let ecdsa = Identity::from_key_pair("phone", ecdsa).unwrap();
        for (phone, welcome) in [(ecdsa, false), (Identity::generate("phone").unwrap(), true)] {
            let client = make_client_endpoint(pc.fingerprint_sha256, &phone).unwrap();
            let attempt = client.connect(addr, "pane").unwrap();
            let (arrived, _conn) = tokio::join!(
                async { server.accept().await.unwrap().await.is_ok() },
                attempt
            );
            assert_eq!(arrived, welcome);
        }
    }

    #[cfg(unix)]
    #[test]
    fn keys_and_names_are_out_of_sight_of_other_users() {
        use std::os::unix::fs::PermissionsExt;
        let top = std::env::temp_dir().join(format!("pane-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        Identity::load_or_generate(&top.join("pane/identity.der"), "x").unwrap();
        let dir = std::fs::metadata(top.join("pane")).unwrap();
        assert_eq!(dir.permissions().mode() & 0o777, 0o700);
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn host_identity_persists_and_reloads_same_fingerprint() {
        let dir = std::env::temp_dir().join(format!("pane-id-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key_path = dir.join("identity.der");

        let first = Identity::load_or_generate(&key_path, "test-host").unwrap();
        assert!(key_path.exists());
        let second = Identity::load_or_generate(&key_path, "test-host").unwrap();
        assert_eq!(first.fingerprint_sha256, second.fingerprint_sha256);
        assert_eq!(first.fingerprint_hex(), second.fingerprint_hex());
        assert_eq!(first.fingerprint_compact_hex().len(), 64);

        let uri = first.pairing_uri("192.168.1.20", 48990);
        let parsed = PairingUri::parse(&uri.to_uri_string()).unwrap();
        assert_eq!(parsed.fingerprint_sha256, first.fingerprint_sha256);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn quic_loopback_mutual_auth_and_frame() {
        let identity = Identity::generate("localhost").unwrap();
        let fp = identity.fingerprint_sha256;

        let server = make_server_endpoint("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
        let server_addr = server.local_addr().unwrap();

        let phone = Identity::generate("phone").unwrap();
        let phone_fp = phone.fingerprint_sha256;
        let client = make_client_endpoint(fp, &phone).unwrap();

        let server_task = tokio::spawn(async move {
            let incoming = server.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            assert_eq!(peer_fingerprint(&conn), Some(phone_fp));

            let (mut ctrl_tx, mut ctrl_rx) = conn.accept_bi().await.unwrap();
            let msg = read_control(&mut ctrl_rx).await.unwrap();
            assert!(matches!(msg, ControlMessage::PointerButton { .. }));

            let payload = Bytes::from_static(b"fake-hevc-typing-nal");
            let hdr = VideoFrameHeader {
                session_epoch: 1,
                frame_id: 1,
                reference_frame_id: 0,
                kind: FrameKind::Keyframe,
                last_input_seq: 7,
                capture_us: 1000,
                encode_done_us: 2500,
                payload_len: payload.len() as u32,
                damage: vec![],
            };
            let sent = FrameSender::new(conn.clone())
                .send(&hdr, payload, true)
                .await
                .unwrap();
            assert_eq!(sent.repair_packets, 1);

            let ack = read_control(&mut ctrl_rx).await.unwrap();
            assert!(matches!(ack, ControlMessage::FrameAck(a) if a.frame_id == 1));
            write_control(&mut ctrl_tx, &ControlMessage::SessionPause { paused: true })
                .await
                .unwrap();
            conn
        });

        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await.unwrap();

        write_control(
            &mut ctrl_tx,
            &ControlMessage::PointerButton {
                seq: 7,
                norm_x: 32000,
                norm_y: 18000,
                button: MouseButton::Left,
                pressed: true,
            },
        )
        .await
        .unwrap();

        let uni = conn.accept_uni().await.unwrap();
        let received = std::sync::Mutex::new(None);
        repair::receive_stream(uni, &Default::default(), |f| {
            *received.lock().unwrap() = Some(f)
        })
        .await
        .unwrap();
        let ReceivedFrame {
            header: hdr,
            payload: data,
            ..
        } = received.into_inner().unwrap().unwrap();
        assert_eq!(hdr.frame_id, 1);
        assert_eq!(hdr.last_input_seq, 7);
        assert_eq!(&data[..], b"fake-hevc-typing-nal");

        write_control(
            &mut ctrl_tx,
            &ControlMessage::FrameAck(pane_proto::FrameAck {
                session_epoch: 1,
                frame_id: hdr.frame_id,
                decode_us: 1800,
                client_rx_us: 4000,
                transfer_us: 0,
                dropped: false,
            }),
        )
        .await
        .unwrap();

        let pause = read_control(&mut ctrl_rx).await.unwrap();
        assert_eq!(pause, ControlMessage::SessionPause { paused: true });

        let _server_conn = server_task.await.unwrap();
    }

    #[tokio::test]
    async fn interfaces_share_one_port() {
        let identity = Identity::generate("localhost").unwrap();
        let mut servers = Listeners::new("0.0.0.0:0".parse().unwrap(), &identity).unwrap();
        servers.refresh();
        assert!(servers.refresh().is_empty(), "nothing new the second time");
        let taken = servers.main().local_addr().unwrap();
        assert!(Listeners::new(taken, &identity).is_err(), "runs once");
        let port = servers.main().local_addr().unwrap().port();
        assert!(
            servers
                .all()
                .all(|s| s.local_addr().unwrap().port() == port)
        );
        let main = servers.main().clone();
        let accept = tokio::spawn(async move { main.accept().await.unwrap().await.is_ok() });
        let client = make_client_endpoint(identity.fingerprint_sha256, &identity).unwrap();
        client
            .connect(([127, 0, 0, 1], port).into(), "pane")
            .unwrap()
            .await
            .unwrap();
        assert!(accept.await.unwrap());
    }

    /// Changes network interfaces, so it needs a network of its own:
    /// `unshare -Urn cargo test -p pane-transport -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn interfaces_may_come_and_go() {
        let ip = |args: &str| {
            let run = std::process::Command::new("ip")
                .args(args.split(' '))
                .status();
            assert!(run.unwrap().success(), "ip {args}");
        };
        let identity = Identity::generate("localhost").unwrap();
        let mut servers = Listeners::new("0.0.0.0:0".parse().unwrap(), &identity).unwrap();
        assert!(servers.refresh().is_empty());
        for _ in 0..2 {
            ip("tuntap add pane0 mode tap");
            ip("addr add 10.9.8.7/24 dev pane0");
            ip("link set pane0 up");
            assert_eq!(servers.refresh().len(), 1);
            ip("addr flush dev pane0");
            assert!(servers.refresh().is_empty());
            assert_eq!(servers.all().count(), 2, "survives losing its address");
            ip("addr add 10.9.8.6/24 dev pane0");
            assert!(servers.refresh().is_empty());
            ip("link del pane0");
            assert!(servers.refresh().is_empty());
            assert_eq!(servers.all().count(), 1);
        }
    }

    #[tokio::test]
    async fn client_without_certificate_or_with_wrong_pin_is_refused() {
        let identity = Identity::generate("localhost").unwrap();
        let server = make_server_endpoint("127.0.0.1:0".parse().unwrap(), &identity).unwrap();
        let addr = server.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let mut results = Vec::new();
            for _ in 0..2 {
                results.push(server.accept().await.unwrap().await.is_ok());
            }
            results
        });

        // Correct pin, no client certificate.
        let mut tls = rustls::ClientConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedCertVerifier {
                expected_sha256: identity.fingerprint_sha256,
                crypto_provider: crypto_provider(),
            }))
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN_PANE.to_vec()];
        let mut anonymous = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        anonymous.set_default_client_config(quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
        )));
        if let Ok(conn) = anonymous.connect(addr, "localhost").unwrap().await {
            // TLS 1.3 clients finish first; the refusal arrives right after.
            conn.closed().await;
        }

        let phone = Identity::generate("phone").unwrap();
        let wrong_pin = make_client_endpoint([9; 32], &phone).unwrap();
        assert!(wrong_pin.connect(addr, "localhost").unwrap().await.is_err());
        assert_eq!(accept.await.unwrap(), vec![false, false]);
    }
}
