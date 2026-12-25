//! Client enrollment: which phones may control this PC.
//!
//! Every client presents a self-signed Ed25519 certificate during the TLS handshake, which proves
//! possession of its private key. The host stores the SHA-256 of each approved certificate in
//! `~/.config/pane/clients.json`. A device gets there either with a one-time token from a pairing
//! link (`paned pair`) or by being approved on the PC.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::pairing::fill_random;
use crate::write_private_file;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrolledClient {
    pub name: String,
    pub fingerprint: String,
    pub added_unix: u64,
    pub last_seen_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PairToken {
    /// Only the hash is stored, so reading this file does not reveal a usable token.
    sha256: String,
    expires_unix: u64,
}

/// File-backed so that `paned pair` / `paned clients` work while the daemon is running.
#[derive(Debug, Clone)]
pub struct ClientStore {
    dir: PathBuf,
    /// Held while a file is read, changed and written. Otherwise a device that connects just as it
    /// is removed could be written back.
    writing: Arc<Mutex<()>>,
}

/// Keeps out other threads, and `paned pair` running next to the service.
struct Writing<'a> {
    _file: std::fs::File,
    _guard: MutexGuard<'a, ()>,
}

fn matches(client: &EnrolledClient, name_or_prefix: &str) -> bool {
    let prefix = name_or_prefix.to_ascii_lowercase();
    client.name == name_or_prefix || (prefix.len() >= 6 && client.fingerprint.starts_with(&prefix))
}

impl ClientStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            writing: Arc::default(),
        }
    }

    fn writing(&self) -> Result<Writing<'_>> {
        let guard = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        crate::create_private_dir(&self.dir)?;
        let file = std::fs::File::create(self.dir.join("clients.lock"))?;
        file.lock().context("lock the list of devices")?;
        Ok(Writing {
            _file: file,
            _guard: guard,
        })
    }

    fn clients_path(&self) -> PathBuf {
        self.dir.join("clients.json")
    }

    fn tokens_path(&self) -> PathBuf {
        self.dir.join("pair-tokens.json")
    }

    pub fn list(&self) -> Result<Vec<EnrolledClient>> {
        read_json(&self.clients_path())
    }

    pub fn is_enrolled(&self, fingerprint: &[u8; 32]) -> bool {
        let hex = hex(fingerprint);
        // Fail closed: an unreadable store authorizes nobody.
        self.list()
            .map(|clients| clients.iter().any(|c| c.fingerprint == hex))
            .unwrap_or(false)
    }

    pub fn enroll(&self, fingerprint: &[u8; 32], name: &str) -> Result<()> {
        let _writing = self.writing()?;
        let hex = hex(fingerprint);
        let mut clients = self.list()?;
        clients.retain(|c| c.fingerprint != hex);
        clients.push(EnrolledClient {
            name: sanitize_name(name),
            fingerprint: hex,
            added_unix: now_unix(),
            last_seen_unix: now_unix(),
        });
        self.write_clients(&clients)
    }

    pub fn touch(&self, fingerprint: &[u8; 32]) -> Result<()> {
        let _writing = self.writing()?;
        let hex = hex(fingerprint);
        let mut clients = self.list()?;
        if let Some(c) = clients.iter_mut().find(|c| c.fingerprint == hex) {
            c.last_seen_unix = now_unix();
            self.write_clients(&clients)?;
        }
        Ok(())
    }

    /// Removes clients whose name or fingerprint prefix matches. Returns how many were removed.
    pub fn revoke(&self, name_or_prefix: &str) -> Result<usize> {
        let _writing = self.writing()?;
        let mut clients = self.list()?;
        let before = clients.len();
        clients.retain(|c| !matches(c, name_or_prefix));
        self.write_clients(&clients)?;
        Ok(before - clients.len())
    }

    /// Those that [`revoke`](Self::revoke) would remove.
    pub fn matching(&self, name_or_prefix: &str) -> Result<Vec<EnrolledClient>> {
        let mut clients = self.list()?;
        clients.retain(|c| matches(c, name_or_prefix));
        Ok(clients)
    }

    /// Removes exactly one client, by its whole fingerprint.
    pub fn remove(&self, fingerprint: &str) -> Result<()> {
        let _writing = self.writing()?;
        let mut clients = self.list()?;
        clients.retain(|c| c.fingerprint != fingerprint);
        self.write_clients(&clients)
    }

    /// Creates a single-use 128-bit pairing token.
    pub fn create_token(&self, ttl_secs: u64) -> Result<String> {
        let _writing = self.writing()?;
        let mut raw = [0u8; 16];
        fill_random(&mut raw)?;
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let mut tokens = self.live_tokens()?;
        tokens.push(PairToken {
            sha256: hash_token(&token),
            expires_unix: now_unix() + ttl_secs,
        });
        write_json(&self.dir, &self.tokens_path(), &tokens)?;
        Ok(token)
    }

    /// Consumes a token. True only if it existed and had not expired.
    pub fn redeem_token(&self, token: &str) -> Result<bool> {
        let _writing = self.writing()?;
        let hash = hash_token(token);
        let mut tokens = self.live_tokens()?;
        let before = tokens.len();
        tokens.retain(|t| t.sha256 != hash);
        let found = tokens.len() < before;
        if found {
            write_json(&self.dir, &self.tokens_path(), &tokens)?;
        }
        Ok(found)
    }

    fn live_tokens(&self) -> Result<Vec<PairToken>> {
        let now = now_unix();
        let mut tokens: Vec<PairToken> = read_json(&self.tokens_path())?;
        tokens.retain(|t| t.expires_unix > now);
        Ok(tokens)
    }

    fn write_clients(&self, clients: &[EnrolledClient]) -> Result<()> {
        write_json(&self.dir, &self.clients_path(), clients)
    }
}

/// Device names come from the network and end up in logs, notifications and terminals.
pub fn sanitize_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !is_invisible(*c) && !matches!(c, '<' | '>' | '&'))
        .take(48)
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        "Unnamed device".into()
    } else {
        clean.into()
    }
}

/// Characters that reorder or hide the text around them.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

fn hash_token(token: &str) -> String {
    let digest: [u8; 32] = Sha256::digest(token.trim().as_bytes()).into();
    hex(&digest)
}

fn hex(bytes: &[u8; 32]) -> String {
    pane_proto::format_fingerprint_compact(bytes)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

fn write_json<T: Serialize>(dir: &Path, path: &Path, value: &[T]) -> Result<()> {
    crate::create_private_dir(dir)?;
    write_private_file(path, &serde_json::to_vec_pretty(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> ClientStore {
        let dir = std::env::temp_dir().join(format!("pane-auth-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ClientStore::new(dir)
    }

    #[test]
    fn enroll_revoke_and_permissions() {
        let s = store("enroll");
        let fp = [7u8; 32];
        assert!(!s.is_enrolled(&fp));
        s.enroll(&fp, "Fold7\n<b>").unwrap();
        s.enroll(&fp, "Fold7").unwrap();
        assert!(s.is_enrolled(&fp));
        assert_eq!(s.list().unwrap().len(), 1, "re-enrolling replaces");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = std::fs::metadata(s.clients_path()).unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(s.revoke("Fold7").unwrap(), 1);
        assert!(!s.is_enrolled(&fp));
    }

    #[test]
    fn corrupt_store_authorizes_nobody() {
        let s = store("corrupt");
        s.enroll(&[1; 32], "a").unwrap();
        std::fs::write(s.clients_path(), b"{ nope").unwrap();
        assert!(!s.is_enrolled(&[1; 32]));
        assert!(
            s.enroll(&[2; 32], "b").is_err(),
            "must not silently wipe the list"
        );
    }

    #[test]
    fn tokens_are_single_use_and_expire() {
        let s = store("tokens");
        let t = s.create_token(60).unwrap();
        assert_eq!(t.len(), 32);
        assert!(!s.redeem_token("wrong").unwrap());
        assert!(s.redeem_token(&t).unwrap());
        assert!(!s.redeem_token(&t).unwrap());
        let expired = s.create_token(0).unwrap();
        assert!(!s.redeem_token(&expired).unwrap());
    }

    #[test]
    fn names_cannot_rearrange_the_question() {
        assert_eq!(
            sanitize_name("Fold\u{202e}7\u{200b}\u{2066} \u{feff}"),
            "Fold7"
        );
        assert_eq!(
            sanitize_name("Übergrößen-Händi 折叠 📱"),
            "Übergrößen-Händi 折叠 📱"
        );
        assert_eq!(sanitize_name("\u{202e}"), "Unnamed device");
    }

    #[test]
    fn two_programs_do_not_lose_each_others_changes() {
        let dir = store("two").dir;
        // Each has a lock of its own, like `paned pair` next to the service.
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let store = ClientStore::new(&dir);
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        store.create_token(60).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(ClientStore::new(&dir).live_tokens().unwrap().len(), 80);
    }
}
