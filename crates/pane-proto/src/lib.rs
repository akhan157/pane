use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const PROTOCOL_VERSION: u16 = 4;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("message truncated")]
    Truncated,
    #[error("unknown datagram tag: {0}")]
    UnknownTag(u8),
    #[error("serialization failed: {0}")]
    Codec(#[from] postcard::Error),
    #[error("{0} bytes more than the message needs")]
    TrailingBytes(usize),
    #[error("payload exceeds maximum allowed size ({0} bytes)")]
    Oversized(usize),
    #[error("invalid pairing URI or fingerprint: {0}")]
    InvalidUri(String),
}

pub const MAX_CONTROL_MSG_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_VIDEO_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    Hevc,
    H264,
}

/// A video decoder of the client and the largest picture it takes, upright or sideways.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decoder {
    pub codec: VideoCodec,
    pub max_long: u32,
    pub max_short: u32,
}

impl Decoder {
    /// The size to encode a `width` x `height` screen in: even, and never larger than the screen.
    pub fn fit(&self, width: u32, height: u32) -> (u32, u32) {
        let (long, short) = (width.max(height).max(1), width.min(height).max(1));
        let even = |v: f64| ((v / 2.0).floor() as u32 * 2).max(64);
        if long <= self.max_long && short <= self.max_short {
            // Up, so that no row is lost.
            return (
                width.max(64).next_multiple_of(2),
                height.max(64).next_multiple_of(2),
            );
        }
        let scale = f64::min(
            f64::from(self.max_long) / f64::from(long),
            f64::from(self.max_short) / f64::from(short),
        );
        (
            even(f64::from(width) * scale),
            even(f64::from(height) * scale),
        )
    }
}

/// Without a known limit.
impl From<VideoCodec> for Decoder {
    fn from(codec: VideoCodec) -> Self {
        Self {
            codec,
            max_long: 8192,
            max_short: 8192,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayPreference {
    /// 1:1 virtual KWin output matching phone panel pixels & fractional scale (extended alongside main display).
    VirtualMatched {
        width: u32,
        height: u32,
        refresh_mhz: u32,
        scale_percent: u16,
    },
    /// Capture existing physical desktop monitor.
    MirrorPhysical,
    /// True isolated virtual desktop on its own nested `kwin_wayland --virtual` compositor
    /// (separate desktop, separate pointer/keyboard via Wayland fake input — never touches main monitor).
    IsolatedVirtual {
        width: u32,
        height: u32,
        refresh_mhz: u32,
        scale_percent: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol_version: u16,
    pub device_name: String,
    /// Best first.
    pub decoders: Vec<Decoder>,
    pub display: DisplayPreference,
    /// Connector name to mirror (`MirrorPhysical` only); `None` picks the primary output.
    pub mirror_output: Option<String>,
    /// One-time token from a pairing link. Only consulted when this device is not enrolled yet.
    pub pair_token: Option<String>,
    /// Stream desktop audio to the client.
    pub audio: bool,
}

/// A physical monitor the client may choose to mirror.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerHello {
    pub protocol_version: u16,
    pub host_name: String,
    pub selected_codec: VideoCodec,
    pub logical_width: u32,
    pub logical_height: u32,
    pub coded_width: u32,
    pub coded_height: u32,
    /// Epoch stamped on every frame of this stream; bumped on each (re)configuration.
    pub session_epoch: u32,
    pub efficiency_profile_active: bool,
    /// True when an isolated desktop left running by an earlier session was reattached.
    pub desktop_resumed: bool,
    /// Physical outputs available for mirroring.
    pub outputs: Vec<OutputInfo>,
    pub audio: bool,
    /// What the PC's system offers besides its monitors.
    pub offers: Offers,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offers {
    pub extra_screen: bool,
    pub separate_desktop: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DamageRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameKind {
    /// Initial or recovery IDR keyframe.
    Keyframe,
    /// Normal P-frame predicting from `reference_frame_id`.
    Delta,
    /// Post-motion QP-map re-sharpening pass (same scene, finer QP on coarse blocks).
    Resharpen,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFrameHeader {
    pub session_epoch: u32,
    pub frame_id: u64,
    pub reference_frame_id: u64,
    pub kind: FrameKind,
    /// Monotonic input sequence number already applied on host before capture.
    pub last_input_seq: u64,
    /// Host monotonic timestamp at PipeWire capture (microseconds).
    pub capture_us: u64,
    /// Host monotonic timestamp after encode finished (microseconds).
    pub encode_done_us: u64,
    pub payload_len: u32,
    pub damage: Vec<DamageRect>,
}

/// Sent reliably from client to host for *every* frame received, once it is decoded or discarded.
/// Drives the host's bandwidth estimate and in-flight window, so a frame must never go unacknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameAck {
    pub session_epoch: u32,
    pub frame_id: u64,
    pub decode_us: u32,
    /// Client monotonic clock when the frame was fully received.
    pub client_rx_us: u64,
    /// Time between the first and the last packet of the frame.
    pub transfer_us: u32,
    /// The client discarded this frame instead of displaying it.
    pub dropped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputPurpose {
    Normal,
    Url,
    Email,
    Password,
    Number,
    Terminal,
}

/// Reliable control & interaction messages (client <-> host).
///
/// The first two are what different versions use to tell each other so. They have to stay first and
/// keep their form, and so do the version at the start of [`ClientHello`] and the order of
/// [`SessionErrorKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlMessage {
    ClientHello(ClientHello),
    /// Host -> Client: terminal failure with a message suitable for display.
    SessionError {
        kind: SessionErrorKind,
        message: String,
    },
    ServerHello(ServerHello),
    FrameAck(FrameAck),
    /// Click always carries its intended absolute desktop coordinates (0..=65535 normalized)
    /// so a dropped motion datagram can never misplace a click.
    PointerButton {
        seq: u64,
        norm_x: u16,
        norm_y: u16,
        button: MouseButton,
        pressed: bool,
    },
    /// High-resolution continuous scroll delta (1/120th wheel notch units).
    Scroll {
        seq: u64,
        dx_120: i32,
        dy_120: i32,
        gesture_end: bool,
    },
    /// Physical Linux evdev keycode press/release (shortcuts, arrows, modifiers, fallback typing).
    Key {
        seq: u64,
        evdev_code: u16,
        pressed: bool,
    },
    /// Native Android IME UTF-8 text commit (routed via KWin input-method-v1).
    ImeCommit {
        seq: u64,
        focus_generation: u32,
        text: String,
    },
    ImePreedit {
        seq: u64,
        focus_generation: u32,
        text: String,
        cursor_byte_offset: u32,
    },
    ImeDeleteSurrounding {
        seq: u64,
        focus_generation: u32,
        before_bytes: u32,
        after_bytes: u32,
        /// Same span in user-perceived characters, for the Backspace/Delete keystroke fallback.
        before_chars: u32,
        after_chars: u32,
    },
    /// Host -> Client: focused text field changed (drives auto-keyboard popup + layout + auto-pan).
    FocusState {
        focus_generation: u32,
        editable: bool,
        purpose: InputPurpose,
        caret_rect: Option<DamageRect>,
        surrounding_text: Option<String>,
    },
    /// Host -> Client: new cursor bitmap cached by `shape_id`.
    CursorShape {
        shape_id: u32,
        width: u16,
        height: u16,
        hotspot_x: i16,
        hotspot_y: i16,
        is_text_ibeam: bool,
        rgba_zstd: Vec<u8>,
    },
    /// Explicit clipboard sync (UTF-8; password-manager secrets excluded).
    ClipboardText {
        text: String,
    },
    /// An image was copied. Whoever wants it asks for `id` on a stream of its own.
    ClipboardImage {
        id: u32,
        mime: String,
    },
    /// Client screen off / backgrounded — pause host capture & encoder completely.
    SessionPause {
        paused: bool,
    },
    /// Client -> Host: start or stop sending desktop sound.
    SetAudio {
        on: bool,
    },
    /// Request an immediate recovery keyframe (e.g. after decoder reset).
    RequestKeyframe {
        session_epoch: u32,
    },
    /// Host -> Client: this device is not enrolled, so the owner has to compare a code on both
    /// screens. Each side works it out from both certificates and one random number of each side.
    /// The host commits to its number before it learns the client's: someone in between, who has to
    /// use certificates of their own, gets a single guess per attempt.
    AuthCommit {
        commitment: [u8; 32],
    },
    /// Client -> Host: the client's random number, in answer to `AuthCommit`.
    AuthNonce {
        nonce: [u8; 32],
    },
    /// Host -> Client: the number committed to. The owner is being asked now.
    AuthPending {
        nonce: [u8; 32],
    },
    /// Client -> Host: change display mode / resolution without reconnecting (fold, rotate, mode switch).
    Reconfigure {
        display: DisplayPreference,
        mirror_output: Option<String>,
    },
    /// Client -> Host: close the isolated desktop and everything running in it.
    EndDesktop,
    /// Host -> Client: how packets currently reach the client.
    NetworkInfo {
        relayed: bool,
        label: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionErrorKind {
    /// Device not enrolled and approval was denied or timed out.
    NotAuthorized,
    /// Client and host speak different protocol versions.
    VersionMismatch,
    /// Another device took over the host.
    Replaced,
    /// Capture, encoder or desktop failed to start.
    VideoUnavailable,
}

/// Unreliable QUIC datagram payloads (latest-state-wins or tiny-frame race).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Datagram {
    /// Client -> Host: latest absolute pointer position (0..=65535 normalized).
    PointerMove { seq: u64, norm_x: u16, norm_y: u16 },
    /// Host -> Client: authoritative cursor reconciliation (warp / physical mouse / shape change).
    CursorSync {
        seq: u64,
        norm_x: u16,
        norm_y: u16,
        shape_id: u32,
        visible: bool,
    },
    /// Host -> Client: redundancy for the video frame on the unidirectional stream `stream`.
    Repair {
        stream: u64,
        /// Length of the frame.
        len: u32,
        index: u8,
        count: u8,
        payload: Bytes,
    },
    /// Host -> Client: one Opus packet of desktop audio.
    Audio { seq: u32, payload: Bytes },
}

const DGRAM_AUDIO: u8 = 4;
const DGRAM_POINTER_MOVE: u8 = 1;
const DGRAM_CURSOR_SYNC: u8 = 2;
const DGRAM_REPAIR: u8 = 3;

impl Datagram {
    pub fn encode(&self) -> Bytes {
        let cap = match self {
            Datagram::PointerMove { .. } => 13,
            Datagram::CursorSync { .. } => 18,
            Datagram::Repair { payload, .. } => 15 + payload.len(),
            Datagram::Audio { payload, .. } => 5 + payload.len(),
        };
        let mut buf = BytesMut::with_capacity(cap);
        match self {
            Datagram::PointerMove {
                seq,
                norm_x,
                norm_y,
            } => {
                buf.put_u8(DGRAM_POINTER_MOVE);
                buf.put_u64(*seq);
                buf.put_u16(*norm_x);
                buf.put_u16(*norm_y);
            }
            Datagram::CursorSync {
                seq,
                norm_x,
                norm_y,
                shape_id,
                visible,
            } => {
                buf.put_u8(DGRAM_CURSOR_SYNC);
                buf.put_u64(*seq);
                buf.put_u16(*norm_x);
                buf.put_u16(*norm_y);
                buf.put_u32(*shape_id);
                buf.put_u8(u8::from(*visible));
            }
            Datagram::Repair {
                stream,
                len,
                index,
                count,
                payload,
            } => {
                buf.put_u8(DGRAM_REPAIR);
                buf.put_u64(*stream);
                buf.put_u32(*len);
                buf.put_u8(*index);
                buf.put_u8(*count);
                buf.put_slice(payload);
            }
            Datagram::Audio { seq, payload } => {
                buf.put_u8(DGRAM_AUDIO);
                buf.put_u32(*seq);
                buf.put_slice(payload);
            }
        }
        buf.freeze()
    }

    pub fn decode(mut data: Bytes) -> Result<Self, ProtoError> {
        if data.is_empty() {
            return Err(ProtoError::Truncated);
        }
        let tag = data.get_u8();
        match tag {
            DGRAM_POINTER_MOVE => {
                if data.remaining() < 12 {
                    return Err(ProtoError::Truncated);
                }
                Ok(Datagram::PointerMove {
                    seq: data.get_u64(),
                    norm_x: data.get_u16(),
                    norm_y: data.get_u16(),
                })
            }
            DGRAM_CURSOR_SYNC => {
                if data.remaining() < 17 {
                    return Err(ProtoError::Truncated);
                }
                Ok(Datagram::CursorSync {
                    seq: data.get_u64(),
                    norm_x: data.get_u16(),
                    norm_y: data.get_u16(),
                    shape_id: data.get_u32(),
                    visible: data.get_u8() != 0,
                })
            }
            DGRAM_REPAIR => {
                if data.remaining() < 14 {
                    return Err(ProtoError::Truncated);
                }
                Ok(Datagram::Repair {
                    stream: data.get_u64(),
                    len: data.get_u32(),
                    index: data.get_u8(),
                    count: data.get_u8(),
                    payload: data,
                })
            }
            DGRAM_AUDIO => {
                if data.remaining() < 4 {
                    return Err(ProtoError::Truncated);
                }
                Ok(Datagram::Audio {
                    seq: data.get_u32(),
                    payload: data,
                })
            }
            other => Err(ProtoError::UnknownTag(other)),
        }
    }
}

pub fn encode_framed<T: Serialize>(value: &T, max_bytes: usize) -> Result<Vec<u8>, ProtoError> {
    let body = postcard::to_stdvec(value)?;
    if body.len() > max_bytes {
        return Err(ProtoError::Oversized(body.len()));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn decode_body<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, ProtoError> {
    match postcard::take_from_bytes(body)? {
        (value, []) => Ok(value),
        (_, rest) => Err(ProtoError::TrailingBytes(rest.len())),
    }
}

/// The version a hello was written in, also if nothing else about it can be read.
pub fn hello_version(body: &[u8]) -> Option<u16> {
    match postcard::take_from_bytes(body) {
        Ok(((0u8, version), _)) => Some(version),
        _ => None,
    }
}

/// Formats a 32-byte SHA-256 fingerprint as 64 lowercase hex characters (for `pane://` URIs and mDNS TXT).
pub fn format_fingerprint_compact(fp: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in fp {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Formats a 32-byte SHA-256 fingerprint as colon-separated lowercase hex (`aa:bb:...`).
pub fn format_fingerprint_colon(fp: &[u8; 32]) -> String {
    fp.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Parses a SHA-256 hex fingerprint (accepts compact 64-hex or colon/space/dash separated).
pub fn parse_fingerprint_hex(input: &str) -> Result<[u8; 32], ProtoError> {
    let clean: String = input
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-' | '\t' | '\r' | '\n'))
        .collect();
    if clean.len() != 64 {
        return Err(ProtoError::InvalidUri(format!(
            "expected 64 hex chars for SHA-256 fingerprint, got {}",
            clean.len()
        )));
    }
    // `from_str_radix` would also take a sign.
    if let Some(c) = clean.chars().find(|c| !c.is_ascii_hexdigit()) {
        return Err(ProtoError::InvalidUri(format!("invalid hex digit '{c}'")));
    }
    let mut out = [0u8; 32];
    for (i, chunk) in clean.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let hex = std::str::from_utf8(chunk)
            .map_err(|_| ProtoError::InvalidUri("non-UTF-8 hex byte".into()))?;
        out[i] = u8::from_str_radix(hex, 16)
            .map_err(|_| ProtoError::InvalidUri(format!("invalid hex byte '{hex}'")))?;
    }
    Ok(out)
}

/// Pairing URI exchanged via QR code or clipboard: `pane://<ip>:<port>?fp=<sha256>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingUri {
    pub host: String,
    pub port: u16,
    pub fingerprint_sha256: [u8; 32],
    pub host_name: Option<String>,
    pub tailscale_ip: Option<String>,
    /// One-time enrollment token.
    pub token: Option<String>,
}

impl PairingUri {
    pub fn new(host: impl Into<String>, port: u16, fingerprint_sha256: [u8; 32]) -> Self {
        Self {
            host: host.into(),
            port,
            fingerprint_sha256,
            host_name: None,
            tailscale_ip: None,
            token: None,
        }
    }

    /// Formats the canonical pairing URI: `pane://<ip>:<port>?fp=<sha256>` (plus optional `&ts=`/`&name=` if set).
    pub fn to_uri_string(&self) -> String {
        let host_fmt = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let mut uri = format!(
            "pane://{}:{}?fp={}",
            host_fmt,
            self.port,
            format_fingerprint_compact(&self.fingerprint_sha256)
        );
        if let Some(ts) = &self.tailscale_ip {
            uri.push_str("&ts=");
            uri.push_str(ts);
        }
        if let Some(name) = &self.host_name {
            uri.push_str("&name=");
            uri.push_str(name);
        }
        if let Some(token) = &self.token {
            uri.push_str("&token=");
            uri.push_str(token);
        }
        uri
    }

    /// Parses `pane://<host>:<port>?fp=<sha256>[&ts=<ip>][&name=<hostname>]`.
    pub fn parse(uri: &str) -> Result<Self, ProtoError> {
        let rest = uri
            .trim()
            .strip_prefix("pane://")
            .ok_or_else(|| ProtoError::InvalidUri("URI must start with pane://".into()))?;
        let (authority, query) = rest
            .split_once('?')
            .ok_or_else(|| ProtoError::InvalidUri("URI missing '?fp=...' query".into()))?;

        let (host, port_str) = if let Some(after_bracket) = authority.strip_prefix('[') {
            let (h, p) = after_bracket
                .split_once("]:")
                .ok_or_else(|| ProtoError::InvalidUri("invalid IPv6 host:port".into()))?;
            (h.to_string(), p)
        } else {
            let (h, p) = authority
                .rsplit_once(':')
                .ok_or_else(|| ProtoError::InvalidUri("authority missing ':port'".into()))?;
            (h.to_string(), p)
        };
        if host.is_empty() {
            return Err(ProtoError::InvalidUri("empty host".into()));
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| ProtoError::InvalidUri(format!("invalid port '{port_str}'")))?;

        let mut fp: Option<[u8; 32]> = None;
        let mut host_name: Option<String> = None;
        let mut tailscale_ip: Option<String> = None;
        let mut token: Option<String> = None;

        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            if let Some((k, v)) = pair.split_once('=') {
                match k {
                    "fp" => fp = Some(parse_fingerprint_hex(v)?),
                    "name" | "host" if !v.is_empty() => host_name = Some(v.to_string()),
                    "ts" if !v.is_empty() => tailscale_ip = Some(v.to_string()),
                    "token" if !v.is_empty() => token = Some(v.to_string()),
                    _ => {}
                }
            }
        }

        let fingerprint_sha256 =
            fp.ok_or_else(|| ProtoError::InvalidUri("missing required 'fp' parameter".into()))?;

        Ok(Self {
            host,
            port,
            fingerprint_sha256,
            host_name,
            tailscale_ip,
            token,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_uri_roundtrip() {
        let mut fp = [0u8; 32];
        for (i, b) in fp.iter_mut().enumerate() {
            *b = i as u8;
        }
        let mut uri = PairingUri::new("192.168.1.20", 48990, fp);
        uri.token = Some("deadbeef".into());
        let s = uri.to_uri_string();
        assert!(s.starts_with("pane://192.168.1.20:48990?fp="));
        assert_eq!(PairingUri::parse(&s).unwrap(), uri);

        // Also test with colon-separated fingerprint and optional params
        let colon_uri = format!(
            "pane://192.168.1.20:48990?fp={}&ts=100.101.102.103&name=Workshop",
            format_fingerprint_colon(&fp)
        );
        let parsed = PairingUri::parse(&colon_uri).unwrap();
        assert_eq!(parsed.fingerprint_sha256, fp);
        assert_eq!(parsed.tailscale_ip.as_deref(), Some("100.101.102.103"));
        assert_eq!(parsed.host_name.as_deref(), Some("Workshop"));
    }

    #[test]
    fn datagram_roundtrip() {
        let ptr = Datagram::PointerMove {
            seq: 42,
            norm_x: 32768,
            norm_y: 12000,
        };
        assert_eq!(Datagram::decode(ptr.encode()).unwrap(), ptr);

        let sync = Datagram::CursorSync {
            seq: 99,
            norm_x: 100,
            norm_y: 200,
            shape_id: 7,
            visible: true,
        };
        assert_eq!(Datagram::decode(sync.encode()).unwrap(), sync);

        let frag = Datagram::Repair {
            stream: 55,
            len: 7000,
            index: 0,
            count: 2,
            payload: Bytes::from_static(b"hevc-nal"),
        };
        assert_eq!(Datagram::decode(frag.encode()).unwrap(), frag);

        let audio = Datagram::Audio {
            seq: 9,
            payload: Bytes::from_static(b"opus"),
        };
        assert_eq!(Datagram::decode(audio.encode()).unwrap(), audio);
    }

    #[test]
    fn pictures_fit_the_decoder() {
        let small = Decoder {
            codec: VideoCodec::Hevc,
            max_long: 1920,
            max_short: 1088,
        };
        assert_eq!(small.fit(1920, 1080), (1920, 1080));
        assert_eq!(small.fit(1080, 1920), (1080, 1920));
        assert_eq!(small.fit(3840, 2160), (1920, 1080));
        assert_eq!(small.fit(1968, 2184), (1088, 1206));
        assert_eq!(small.fit(3440, 1440), (1920, 802));
        assert_eq!(Decoder::from(VideoCodec::H264).fit(1367, 769), (1368, 770));
    }

    #[test]
    fn control_message_roundtrip() {
        let msg = ControlMessage::PointerButton {
            seq: 101,
            norm_x: 40000,
            norm_y: 20000,
            button: MouseButton::Left,
            pressed: true,
        };
        let framed = encode_framed(&msg, MAX_CONTROL_MSG_BYTES).unwrap();
        let len = u32::from_be_bytes(framed[..4].try_into().unwrap()) as usize;
        assert_eq!(len, framed.len() - 4);
        let decoded: ControlMessage = decode_body(&framed[4..]).unwrap();
        assert_eq!(decoded, msg);

        let isolated = ControlMessage::ClientHello(ClientHello {
            protocol_version: PROTOCOL_VERSION,
            device_name: "Fold7".into(),
            decoders: vec![VideoCodec::Hevc.into(), VideoCodec::H264.into()],
            display: DisplayPreference::IsolatedVirtual {
                width: 1968,
                height: 2184,
                refresh_mhz: 120_000,
                scale_percent: 150,
            },
            mirror_output: None,
            pair_token: Some("abc".into()),
            audio: true,
        });
        let iso_framed = encode_framed(&isolated, MAX_CONTROL_MSG_BYTES).unwrap();
        let iso_decoded: ControlMessage = decode_body(&iso_framed[4..]).unwrap();
        assert_eq!(iso_decoded, isolated);
        assert_eq!(hello_version(&iso_framed[4..]), Some(PROTOCOL_VERSION));
    }

    /// If this fails, a different version can no longer tell the user which side to update.
    #[test]
    fn what_versions_have_in_common_never_changes() {
        let error = ControlMessage::SessionError {
            kind: SessionErrorKind::VersionMismatch,
            message: "Hi".into(),
        };
        let framed = encode_framed(&error, 100).unwrap();
        assert_eq!(framed, [0, 0, 0, 5, 1, 1, 2, b'H', b'i']);
        // Version 300, then something only that version understands.
        assert_eq!(hello_version(&[0, 0xac, 2, 0xff, 0xff]), Some(300));
        assert_eq!(hello_version(&[2, 4]), None);
        assert_eq!(hello_version(&[]), None);
    }

    /// Small and repeatable, so that a failure can be looked at again.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        /// Changes, removes or adds a few bytes.
        fn damage(&mut self, bytes: &mut Vec<u8>) {
            for _ in 0..=self.below(4) {
                let at = self.below(bytes.len() + 1);
                match self.below(4) {
                    0 => bytes.truncate(at),
                    1 => bytes.insert(at, self.next() as u8),
                    2 if at < bytes.len() => bytes[at] = [0, 0x7f, 0x80, 0xff][self.below(4)],
                    _ if at < bytes.len() => bytes[at] = self.next() as u8,
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn damaged_messages_are_refused_or_mean_something() {
        let messages = [
            ControlMessage::ClientHello(ClientHello {
                protocol_version: PROTOCOL_VERSION,
                device_name: "Fold7".into(),
                decoders: vec![VideoCodec::Hevc.into(), VideoCodec::H264.into()],
                display: DisplayPreference::MirrorPhysical,
                mirror_output: Some("DP-1".into()),
                pair_token: Some("abc".into()),
                audio: true,
            }),
            ControlMessage::ImeCommit {
                seq: 9,
                focus_generation: 3,
                text: "Grüße".into(),
            },
            ControlMessage::FocusState {
                focus_generation: 1,
                editable: true,
                purpose: InputPurpose::Terminal,
                caret_rect: Some(DamageRect {
                    x: 1,
                    y: 2,
                    width: 3,
                    height: 4,
                }),
                surrounding_text: Some("ls".into()),
            },
            ControlMessage::CursorShape {
                shape_id: 1,
                width: 16,
                height: 16,
                hotspot_x: -1,
                hotspot_y: 1,
                is_text_ibeam: false,
                rgba_zstd: vec![7; 40],
            },
            ControlMessage::AuthNonce { nonce: [9; 32] },
        ];
        let mut random = Random(0x5eed);
        let (mut read, mut refused) = (0, 0);
        for i in 0..200_000 {
            let mut body = postcard::to_stdvec(&messages[i % messages.len()]).unwrap();
            random.damage(&mut body);
            let _ = hello_version(&body);
            match decode_body::<ControlMessage>(&body) {
                Ok(msg) => {
                    read += 1;
                    let again = encode_framed(&msg, MAX_CONTROL_MSG_BYTES).unwrap();
                    assert_eq!(decode_body::<ControlMessage>(&again[4..]).unwrap(), msg);
                }
                Err(_) => refused += 1,
            }
        }
        assert!(read > 1000 && refused > 1000, "{read} {refused}");
    }

    #[test]
    fn damaged_datagrams_are_refused_or_mean_something() {
        let datagrams = [
            Datagram::PointerMove {
                seq: 1,
                norm_x: 2,
                norm_y: 3,
            },
            Datagram::CursorSync {
                seq: 1,
                norm_x: 2,
                norm_y: 3,
                shape_id: 4,
                visible: true,
            },
            Datagram::Repair {
                stream: 1,
                len: 9,
                index: 0,
                count: 1,
                payload: Bytes::from_static(b"123456789"),
            },
            Datagram::Audio {
                seq: 1,
                payload: Bytes::from_static(b"opus"),
            },
        ];
        let mut random = Random(0xda7a);
        for i in 0..200_000 {
            let whole = &datagrams[i % datagrams.len()];
            assert_eq!(&Datagram::decode(whole.encode()).unwrap(), whole);
            let mut bytes = whole.encode().to_vec();
            random.damage(&mut bytes);
            if let Ok(d) = Datagram::decode(bytes.into()) {
                assert_eq!(Datagram::decode(d.encode()).unwrap(), d);
            }
        }
    }

    #[test]
    fn damaged_links_are_refused_or_mean_something() {
        let mut link = PairingUri::new("192.0.2.7", 9000, [0xab; 32]);
        link.tailscale_ip = Some("100.64.0.7".into());
        link.host_name = Some("Größe".into());
        link.token = Some("0123456789abcdef".into());
        let mut random = Random(0x11);
        for _ in 0..200_000 {
            let mut bytes = link.to_uri_string().into_bytes();
            random.damage(&mut bytes);
            let text = String::from_utf8_lossy(&bytes);
            if let Ok(read) = PairingUri::parse(&text) {
                assert!(!read.host.is_empty());
            }
        }
        let signed = "+a".repeat(32);
        assert!(parse_fingerprint_hex(&signed).is_err());
    }
}
