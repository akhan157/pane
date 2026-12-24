//! Lightweight DBus / AT-SPI2 focus fallback listener.
//!
//! Emits [`ControlMessage::FocusState`] when editable widgets gain or lose
//! focus in applications that do not speak Wayland `text-input-v3` (e.g.,
//! XWayland, Electron/Chromium configs, or legacy toolkits).

use std::collections::HashMap;

use futures_util::StreamExt;
use pane_proto::{ControlMessage, DamageRect, InputPurpose};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use zbus::Proxy;

// AT-SPI2 role constants (exact values from `/usr/include/at-spi-2.0/atspi/atspi-constants.h`,
// verified against `gi.repository.Atspi` 2.0).
pub const ATSPI_ROLE_COMBO_BOX: u32 = 11;
pub const ATSPI_ROLE_FRAME: u32 = 23;
pub const ATSPI_ROLE_LABEL: u32 = 29;
pub const ATSPI_ROLE_PANEL: u32 = 39;
pub const ATSPI_ROLE_PASSWORD_TEXT: u32 = 40;
pub const ATSPI_ROLE_PUSH_BUTTON: u32 = 43;
pub const ATSPI_ROLE_SPIN_BUTTON: u32 = 52;
pub const ATSPI_ROLE_TERMINAL: u32 = 60;
pub const ATSPI_ROLE_TEXT: u32 = 61;
pub const ATSPI_ROLE_TOOL_TIP: u32 = 64;
pub const ATSPI_ROLE_PARAGRAPH: u32 = 73;
pub const ATSPI_ROLE_AUTOCOMPLETE: u32 = 76;
pub const ATSPI_ROLE_ENTRY: u32 = 79;
pub const ATSPI_ROLE_DOCUMENT_TEXT: u32 = 94;
pub const ATSPI_ROLE_DOCUMENT_WEB: u32 = 95;

// AT-SPI2 state bit indices in GetState() bitset (word = bit / 32, mask = 1 << (bit % 32))
pub const ATSPI_STATE_EDITABLE: u32 = 7;
pub const ATSPI_STATE_ENABLED: u32 = 8;
pub const ATSPI_STATE_READ_ONLY: u32 = 43;

fn has_atspi_state(states: &[u32], state_bit: u32) -> bool {
    let word_idx = (state_bit / 32) as usize;
    let bit_idx = state_bit % 32;
    states
        .get(word_idx)
        .is_some_and(|word| (word & (1u32 << bit_idx)) != 0)
}

/// Classify an AT-SPI2 accessible object into `(editable, InputPurpose)`.
pub fn classify_atspi_focus(
    role: u32,
    states: &[u32],
    attributes: &HashMap<String, String>,
) -> (bool, InputPurpose) {
    if has_atspi_state(states, ATSPI_STATE_READ_ONLY) {
        return (false, InputPurpose::Normal);
    }

    let state_editable = has_atspi_state(states, ATSPI_STATE_EDITABLE);

    if role == ATSPI_ROLE_PASSWORD_TEXT {
        return (true, InputPurpose::Password);
    }
    if role == ATSPI_ROLE_TERMINAL {
        return (true, InputPurpose::Terminal);
    }

    if matches!(role, ATSPI_ROLE_ENTRY | ATSPI_ROLE_SPIN_BUTTON) {
        let purpose = infer_purpose_from_attributes(role, attributes);
        return (true, purpose);
    }

    let role_is_text_like = matches!(
        role,
        ATSPI_ROLE_TEXT
            | ATSPI_ROLE_PARAGRAPH
            | ATSPI_ROLE_DOCUMENT_TEXT
            | ATSPI_ROLE_DOCUMENT_WEB
            | ATSPI_ROLE_COMBO_BOX
            | ATSPI_ROLE_AUTOCOMPLETE
    );

    if !role_is_text_like || !state_editable {
        return (false, InputPurpose::Normal);
    }

    let purpose = infer_purpose_from_attributes(role, attributes);
    (true, purpose)
}

fn infer_purpose_from_attributes(role: u32, attributes: &HashMap<String, String>) -> InputPurpose {
    if role == ATSPI_ROLE_SPIN_BUTTON {
        return InputPurpose::Number;
    }
    for key in ["text-input-type", "input-type", "xml-roles", "type"] {
        if let Some(val) = attributes.get(key) {
            let lower = val.to_ascii_lowercase();
            if lower.contains("password") {
                return InputPurpose::Password;
            }
            if lower.contains("email") {
                return InputPurpose::Email;
            }
            if lower.contains("url") || lower.contains("uri") {
                return InputPurpose::Url;
            }
            if lower.contains("number") || lower.contains("tel") || lower.contains("digit") {
                return InputPurpose::Number;
            }
            if lower.contains("terminal") {
                return InputPurpose::Terminal;
            }
        }
    }
    InputPurpose::Normal
}

/// Handle to the background AT-SPI2 focus monitor task.
pub struct AtSpiMonitor {
    task: JoinHandle<()>,
}

impl AtSpiMonitor {
    /// Spawns the background AT-SPI2 DBus listener. If the accessibility bus is
    /// unavailable, logs a warning and exits cleanly without failing startup.
    pub fn spawn() -> (Self, mpsc::Receiver<ControlMessage>) {
        let (tx, rx) = mpsc::channel::<ControlMessage>(32);
        let task = tokio::spawn(async move {
            if let Err(err) = run_atspi_listener(tx).await {
                warn!("AT-SPI2 focus fallback inactive: {err}");
            }
        });
        (Self { task }, rx)
    }

    pub fn shutdown(&self) {
        self.task.abort();
    }
}

impl Drop for AtSpiMonitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Parses an AT-SPI2 `org.a11y.atspi.Event.Object::StateChanged` signal body,
/// supporting BOTH AT-SPI2 wire signatures emitted by Linux toolkits:
/// - `siiv(so)` (standard Qt6 / KDE / GTK / Chromium)
/// - `siiva{sv}` (extended properties dict variant)
pub fn parse_state_changed_body(body: &zbus::message::Body) -> Option<(String, i32)> {
    if let Ok((detail, detail1, _detail2, _any, _app_ref)) = body.deserialize::<(
        String,
        i32,
        i32,
        zbus::zvariant::OwnedValue,
        (String, zbus::zvariant::OwnedObjectPath),
    )>() {
        return Some((detail, detail1));
    }
    if let Ok((detail, detail1, _detail2, _any, _props)) = body.deserialize::<(
        String,
        i32,
        i32,
        zbus::zvariant::OwnedValue,
        HashMap<String, zbus::zvariant::OwnedValue>,
    )>() {
        return Some((detail, detail1));
    }
    None
}

async fn run_atspi_listener(tx: mpsc::Sender<ControlMessage>) -> anyhow::Result<()> {
    let session = zbus::Connection::session().await?;
    let bus_proxy = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus").await?;
    let a11y_addr: String = bus_proxy.call("GetAddress", &()).await?;
    if a11y_addr.is_empty() {
        anyhow::bail!("org.a11y.Bus returned empty accessibility bus address");
    }

    let a11y_conn = zbus::connection::Builder::address(a11y_addr.as_str())?
        .build()
        .await?;

    // Register with AT-SPI2 registry so toolkits emit state-changed:focused signals.
    let registry_proxy = Proxy::new(
        &a11y_conn,
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/registry",
        "org.a11y.atspi.Registry",
    )
    .await?;
    if let Err(err) = registry_proxy
        .call::<_, _, ()>("RegisterEvent", &("object:state-changed:focused",))
        .await
    {
        debug!("AT-SPI2 RegisterEvent returned error (continuing with match rule): {err}");
    }

    let dbus_proxy = Proxy::new(
        &a11y_conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await?;
    dbus_proxy
        .call::<_, _, ()>(
            "AddMatch",
            &("type='signal',interface='org.a11y.atspi.Event.Object',member='StateChanged',arg0='focused'",),
        )
        .await?;

    info!("AT-SPI2 focus fallback listener active on {a11y_addr}");

    let mut stream = zbus::MessageStream::from(&a11y_conn);
    let mut focus_generation: u32 = 1;
    let mut active_editable: Option<(String, String)> = None;

    while let Some(msg_res) = stream.next().await {
        let Ok(msg) = msg_res else {
            continue;
        };
        let header = msg.header();
        if header.interface().map(|i| i.as_str()) != Some("org.a11y.atspi.Event.Object")
            || header.member().map(|m| m.as_str()) != Some("StateChanged")
        {
            continue;
        }
        let Some(sender) = header.sender().map(|s| s.to_string()) else {
            continue;
        };
        let Some(path) = header.path().map(|p| p.to_string()) else {
            continue;
        };

        // AT-SPI2 Event.Object::StateChanged supports both `siiv(so)` and `siiva{sv}`.
        let Some((detail, detail1)) = parse_state_changed_body(&msg.body()) else {
            continue;
        };

        if detail != "focused" {
            continue;
        }

        if detail1 == 1 {
            let (editable, purpose, caret_rect, surrounding_text) =
                inspect_accessible(&a11y_conn, &sender, &path).await;

            if editable {
                focus_generation = focus_generation.wrapping_add(1).max(1);
                active_editable = Some((sender, path));
                let event = ControlMessage::FocusState {
                    focus_generation,
                    editable: true,
                    purpose,
                    caret_rect,
                    surrounding_text,
                };
                if tx.send(event).await.is_err() {
                    break;
                }
            } else if active_editable.take().is_some() {
                focus_generation = focus_generation.wrapping_add(1).max(1);
                let event = ControlMessage::FocusState {
                    focus_generation,
                    editable: false,
                    purpose: InputPurpose::Normal,
                    caret_rect: None,
                    surrounding_text: None,
                };
                if tx.send(event).await.is_err() {
                    break;
                }
            }
        } else if detail1 == 0
            && active_editable
                .as_ref()
                .is_some_and(|(s, p)| s == &sender && p == &path)
        {
            active_editable = None;
            focus_generation = focus_generation.wrapping_add(1).max(1);
            let event = ControlMessage::FocusState {
                focus_generation,
                editable: false,
                purpose: InputPurpose::Normal,
                caret_rect: None,
                surrounding_text: None,
            };
            if tx.send(event).await.is_err() {
                break;
            }
        }
    }

    Ok(())
}

async fn inspect_accessible(
    conn: &zbus::Connection,
    sender: &str,
    path: &str,
) -> (bool, InputPurpose, Option<DamageRect>, Option<String>) {
    let Ok(acc) = Proxy::new(conn, sender, path, "org.a11y.atspi.Accessible").await else {
        return (false, InputPurpose::Normal, None, None);
    };

    let role: u32 = acc.call("GetRole", &()).await.unwrap_or(0);
    let states: Vec<u32> = acc.call("GetState", &()).await.unwrap_or_default();
    let attrs: HashMap<String, String> = acc.call("GetAttributes", &()).await.unwrap_or_default();

    let (editable, purpose) = classify_atspi_focus(role, &states, &attrs);
    if !editable {
        return (false, InputPurpose::Normal, None, None);
    }

    let (caret_rect, surrounding_text) = query_text_details(conn, sender, path, purpose).await;
    (true, purpose, caret_rect, surrounding_text)
}

async fn query_text_details(
    conn: &zbus::Connection,
    sender: &str,
    path: &str,
    purpose: InputPurpose,
) -> (Option<DamageRect>, Option<String>) {
    let Ok(text_proxy) = Proxy::new(conn, sender, path, "org.a11y.atspi.Text").await else {
        return (None, None);
    };

    let caret_offset: i32 = text_proxy.get_property("CaretOffset").await.unwrap_or(-1);

    let caret_rect = if caret_offset >= 0 {
        text_proxy
            .call::<_, _, (i32, i32, i32, i32)>("GetCharacterExtents", &(caret_offset, 0u32))
            .await
            .ok()
            .and_then(|(x, y, w, h)| {
                if w > 0 || h > 0 {
                    Some(DamageRect {
                        x: x.clamp(0, u16::MAX as i32) as u16,
                        y: y.clamp(0, u16::MAX as i32) as u16,
                        width: w.clamp(1, u16::MAX as i32) as u16,
                        height: h.clamp(1, u16::MAX as i32) as u16,
                    })
                } else {
                    None
                }
            })
    } else {
        None
    };

    // Never leak surrounding text from password fields.
    let surrounding_text = if purpose == InputPurpose::Password {
        None
    } else if caret_offset >= 0 {
        let start = (caret_offset - 128).max(0);
        let end = caret_offset + 128;
        text_proxy
            .call::<_, _, String>("GetText", &(start, end))
            .await
            .ok()
    } else {
        None
    };

    (caret_rect, surrounding_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_password_terminal_and_typed_entries() {
        let editable_state = [1u32 << ATSPI_STATE_EDITABLE];
        let enabled_only_state = [1u32 << ATSPI_STATE_ENABLED];
        let readonly_state = [
            1u32 << ATSPI_STATE_EDITABLE,
            1u32 << (ATSPI_STATE_READ_ONLY - 32),
        ];
        let no_attrs = HashMap::new();

        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_PASSWORD_TEXT, &[], &no_attrs),
            (true, InputPurpose::Password)
        );
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_TERMINAL, &[], &no_attrs),
            (true, InputPurpose::Terminal)
        );

        let mut url_attrs = HashMap::new();
        url_attrs.insert("text-input-type".into(), "url".into());
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_ENTRY, &editable_state, &url_attrs),
            (true, InputPurpose::Url)
        );

        let mut email_attrs = HashMap::new();
        email_attrs.insert("input-type".into(), "email".into());
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_TEXT, &editable_state, &email_attrs),
            (true, InputPurpose::Email)
        );

        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_SPIN_BUTTON, &editable_state, &no_attrs),
            (true, InputPurpose::Number)
        );

        // Regression test: KDE taskbar/panel (ROLE_PANEL=39) and enabled buttons/labels/tooltips
        // (STATE_ENABLED=8) must NEVER be misclassified as editable or password inputs!
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_PANEL, &enabled_only_state, &no_attrs),
            (false, InputPurpose::Normal)
        );
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_PUSH_BUTTON, &enabled_only_state, &no_attrs),
            (false, InputPurpose::Normal)
        );
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_LABEL, &enabled_only_state, &no_attrs),
            (false, InputPurpose::Normal)
        );
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_TOOL_TIP, &enabled_only_state, &no_attrs),
            (false, InputPurpose::Normal)
        );
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_FRAME, &enabled_only_state, &no_attrs),
            (false, InputPurpose::Normal)
        );
        // Non-editable text/paragraph (only STATE_ENABLED, not STATE_EDITABLE) must not open keyboard.
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_TEXT, &enabled_only_state, &no_attrs),
            (false, InputPurpose::Normal)
        );
        // Read-only entries must not open keyboard.
        assert_eq!(
            classify_atspi_focus(ATSPI_ROLE_ENTRY, &readonly_state, &no_attrs),
            (false, InputPurpose::Normal)
        );
    }

    #[tokio::test]
    async fn monitor_spawns_and_shuts_down_cleanly() {
        let (monitor, _rx) = AtSpiMonitor::spawn();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        monitor.shutdown();
        drop(monitor);
    }

    #[test]
    fn parses_both_atspi_state_changed_wire_signatures() {
        use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

        // 1. Standard Qt6/KDE/GTK/Chromium `siiv(so)` signature
        let app_path = OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root").unwrap();
        let any_val = OwnedValue::try_from(Value::from(0i32)).unwrap();
        let msg_so = zbus::Message::signal(
            "/org/a11y/atspi/accessible/1",
            "org.a11y.atspi.Event.Object",
            "StateChanged",
        )
        .unwrap()
        .build(&("focused", 1i32, 0i32, any_val, (":1.42", app_path)))
        .unwrap();
        assert_eq!(
            parse_state_changed_body(&msg_so.body()),
            Some(("focused".to_string(), 1))
        );

        // 2. Extended `siiva{sv}` dictionary signature
        let any_val2 = OwnedValue::try_from(Value::from(0i32)).unwrap();
        let props: HashMap<String, OwnedValue> = HashMap::new();
        let msg_dict = zbus::Message::signal(
            "/org/a11y/atspi/accessible/2",
            "org.a11y.atspi.Event.Object",
            "StateChanged",
        )
        .unwrap()
        .build(&("focused", 0i32, 0i32, any_val2, props))
        .unwrap();
        assert_eq!(
            parse_state_changed_body(&msg_dict.body()),
            Some(("focused".to_string(), 0))
        );
    }
}
