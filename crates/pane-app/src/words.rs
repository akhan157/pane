//! What the window says.

use std::path::Path;

use pane_control::{Session, Showing, State, Transfer};

pub fn seen(last_unix: u64, now_unix: u64) -> String {
    let minutes = now_unix.saturating_sub(last_unix) / 60;
    match minutes {
        0..60 => "Last connected within the hour".into(),
        60..120 => "Last connected an hour ago".into(),
        120..2880 => format!("Last connected {} hours ago", minutes / 60),
        _ => format!("Last connected {} days ago", minutes / 1440),
    }
}

/// A long name may not push everything else out of the window.
pub fn connected(device: &str) -> String {
    const MOST: usize = 32;
    if device.chars().count() <= MOST {
        return format!("{device} is connected");
    }
    let start: String = device.chars().take(MOST - 1).collect();
    format!("{}… is connected", start.trim_end())
}

pub fn session(session: &Session) -> String {
    let what = match session.showing {
        Showing::Monitor => "It shows a monitor of this PC.",
        Showing::ExtraScreen => "It is an extra screen of this PC.",
        Showing::SeparateDesktop => "It has a desktop of its own, so nothing here moves.",
    };
    format!("{what}\n{}", session.route)
}

pub fn addresses(state: &State) -> String {
    match &state.tailscale_address {
        Some(tailscale) if *tailscale != state.address => format!(
            "They reach this PC at {}, or from anywhere at {tailscale} with Tailscale.",
            state.address
        ),
        _ => format!("They reach this PC at {}.", state.address),
    }
}

pub fn file_name(path: &str) -> String {
    let name = Path::new(path).file_name().unwrap_or_default();
    // A name can hold anything, also line breaks.
    name.to_string_lossy().replace(char::is_control, " ")
}

pub fn arrived(unix: u64, now_unix: u64) -> String {
    match now_unix.saturating_sub(unix) / 60 {
        0 => "Just now".into(),
        1 => "A minute ago".into(),
        minutes @ 2..60 => format!("{minutes} minutes ago"),
        60..120 => "An hour ago".into(),
        minutes @ 120..2880 => format!("{} hours ago", minutes / 60),
        minutes => format!("{} days ago", minutes / 1440),
    }
}

pub fn files_to_send(paths: &[String]) -> String {
    match paths {
        [path] => format!("Send “{}”", file_name(path)),
        _ => format!("Send {} files", paths.len()),
    }
}

pub fn transfer(t: &Transfer) -> String {
    let files = |n: usize| match n {
        1 => "1 file".to_string(),
        n => format!("{n} files"),
    };
    match &t.failed {
        Some(why) if t.files > 1 => {
            format!(
                "{} of {} went to {}. {why}",
                t.sent,
                files(t.files),
                t.device
            )
        }
        Some(why) => format!("The file did not get to {}. {why}", t.device),
        None if t.sent == t.files => format!("Sent {} to {}.", files(t.files), t.device),
        None if t.waiting => format!(
            "{} does not take the file yet. On a phone, unlock it and open Tailscale: in its settings, \
             under “Permissions”, “Taildrop directory access” needs a folder.",
            t.device
        ),
        None if t.files > 1 => {
            format!(
                "Sending file {} of {} to {}…",
                t.sent + 1,
                t.files,
                t.device
            )
        }
        None => format!("Sending 1 file to {}…", t.device),
    }
}

pub fn link(expires_unix: u64, now_unix: u64) -> String {
    match expires_unix.saturating_sub(now_unix).div_ceil(60) {
        0 => "This code has expired.".into(),
        1 => "It works for one phone, for another minute.".into(),
        minutes => format!("It works for one phone, for another {minutes} minutes."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_read_naturally() {
        assert_eq!(seen(1000, 900), "Last connected within the hour");
        assert_eq!(seen(0, 7199), "Last connected an hour ago");
        assert_eq!(seen(0, 7200), "Last connected 2 hours ago");
        assert_eq!(seen(0, 2 * 86400), "Last connected 2 days ago");
        assert_eq!(link(100, 100), "This code has expired.");
        assert!(link(100, 99).contains("another minute"));
        assert!(link(3600, 0).contains("60 minutes"));
    }

    #[test]
    fn transfers_read_naturally() {
        let mut t = Transfer {
            id: 1,
            device: "Fold7".into(),
            files: 3,
            sent: 1,
            waiting: false,
            failed: None,
        };
        assert_eq!(transfer(&t), "Sending file 2 of 3 to Fold7…");
        t.waiting = true;
        assert!(transfer(&t).starts_with("Fold7 does not take the file yet."));
        t.failed = Some("No.".into());
        assert_eq!(transfer(&t), "1 of 3 files went to Fold7. No.");
        (t.sent, t.failed) = (3, None);
        assert_eq!(transfer(&t), "Sent 3 files to Fold7.");
        assert_eq!(files_to_send(&["/x/a\nb.txt".into()]), "Send “a b.txt”");
        assert_eq!(arrived(0, 7200), "2 hours ago");
    }

    #[test]
    fn long_names_are_cut_between_characters() {
        assert_eq!(connected("Fold7"), "Fold7 is connected");
        let cut = connected(&"ü".repeat(40));
        assert_eq!(cut, format!("{}… is connected", "ü".repeat(31)));
    }

    #[test]
    fn tailscale_is_only_named_when_it_is_another_way() {
        let mut state = State {
            address: "100.64.0.1".into(),
            tailscale_address: Some("100.64.0.1".into()),
            ..State::default()
        };
        assert!(!addresses(&state).contains("Tailscale"));
        state.address = "192.168.1.2".into();
        assert!(addresses(&state).contains("100.64.0.1"));
    }
}
