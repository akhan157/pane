//! Files to and from other devices, carried by Tailscale's Taildrop through its command line.

use std::ffi::OsStr;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use pane_control::{Files as State, Received, Target, Transfer};
use pane_transport::{is_tailscale_ip, write_private_file};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::AbortHandle;
use tracing::{info, warn};

use crate::system;

/// How many received files are remembered.
const REMEMBERED: usize = 20;
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
/// Tailscale being off is not worth asking about often.
const MOST_PAUSE: Duration = Duration::from_secs(60);
/// `TaildropTargetAvailable` in Tailscale's status.
const AVAILABLE: u64 = 1;

const NOT_ALLOWED: &str = "Tailscale does not let Pane handle files yet. \
     Run this once in a terminal: sudo tailscale set --operator=$USER";

/// Only the real daemon touches the real one: another one would take
/// files out of the inbox that are not meant for it.
pub fn taildrop(real: bool) -> Option<Taildrop> {
    let program = std::env::var_os("PANE_TAILSCALE")
        .map(PathBuf::from)
        .or_else(|| real.then(|| "tailscale".into()))?;
    let folder = system::downloads().filter(|dir| dir.is_absolute())?;
    Some(Taildrop { program, folder })
}

pub struct Taildrop {
    pub program: PathBuf,
    /// Where files that arrive are saved.
    pub folder: PathBuf,
}

pub struct Files {
    tailscale: Option<PathBuf>,
    folder: PathBuf,
    /// Tailscale writes here, so that only whole files ever show up in `folder`.
    arriving: PathBuf,
    /// What Tailscale said about the files in `arriving`.
    log: PathBuf,
    list: PathBuf,
    state: Mutex<Option<State>>,
    changed: watch::Sender<()>,
    receiving: watch::Sender<bool>,
    sending: Mutex<Option<AbortHandle>>,
    next_transfer: AtomicU64,
}

impl Files {
    pub fn new(
        taildrop: Option<Taildrop>,
        config_dir: &Path,
        changed: watch::Sender<()>,
        receiving: bool,
    ) -> Arc<Self> {
        let (tailscale, folder) = match taildrop {
            Some(taildrop) => (Some(taildrop.program), taildrop.folder),
            None => Default::default(),
        };
        Arc::new(Self {
            tailscale,
            arriving: folder.join(".pane-arriving"),
            folder,
            log: config_dir.join("arriving.log"),
            list: config_dir.join("received.json"),
            state: Mutex::new(None),
            changed,
            receiving: watch::channel(receiving).0,
            sending: Mutex::new(None),
            next_transfer: AtomicU64::new(1),
        })
    }

    /// Without the files that are gone by now.
    pub fn state(&self) -> Option<State> {
        let mut state = self.state.lock().unwrap().clone()?;
        state.received.retain(|r| Path::new(&r.path).exists());
        Some(state)
    }

    fn change(&self, change: impl FnOnce(&mut State)) {
        if let Some(state) = self.state.lock().unwrap().as_mut() {
            change(state);
        }
        self.changed.send_replace(());
    }

    pub fn set_receiving(&self, on: bool) {
        self.receiving.send_if_modified(|old| {
            let differs = *old != on;
            *old = on;
            differs
        });
    }

    fn command<S: AsRef<OsStr>>(&self, args: impl IntoIterator<Item = S>) -> Result<Command> {
        let program = self.tailscale.as_ref().context("Tailscale is missing")?;
        let mut command = Command::new(program);
        command.args(args).stdin(Stdio::null()).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        Ok(command)
    }

    /// Saves files as they arrive, for as long as the daemon runs.
    pub async fn receive(self: Arc<Self>) {
        // The rest of this only makes sense where Tailscale is installed. It may be later.
        loop {
            let Ok(mut version) = self.command(["version"]) else {
                return;
            };
            match version.stdout(Stdio::null()).status().await {
                Ok(_) => break,
                Err(_) => tokio::time::sleep(MOST_PAUSE).await,
            }
        }
        let received = std::fs::read(&self.list).unwrap_or_default();
        *self.state.lock().unwrap() = Some(State {
            folder: self.folder.to_string_lossy().into_owned(),
            received: serde_json::from_slice(&received).unwrap_or_default(),
            ..State::default()
        });
        self.changed.send_replace(());
        // There, Tailscale's own app puts them into the same folder.
        if cfg!(windows) {
            return;
        }

        let mut wanted = self.receiving.subscribe();
        let mut pause = Duration::from_secs(1);
        loop {
            // Also what a crash has left behind.
            self.take_in();
            if !*wanted.borrow_and_update() {
                self.change(|state| state.problem = None);
                if wanted.changed().await.is_err() {
                    return;
                }
                continue;
            }
            let problem = self
                .receive_batch(&mut wanted)
                .await
                .err()
                .map(|err| format!("{err:#}"));
            let failed = problem.is_some();
            let is_new = self.state().is_some_and(|state| state.problem != problem);
            if is_new {
                if let Some(problem) = &problem {
                    warn!("Files cannot be received: {problem}");
                }
                self.change(|state| state.problem = problem);
            }
            if failed {
                self.take_in();
                tokio::select! {
                    _ = tokio::time::sleep(pause) => {}
                    _ = wanted.changed() => {}
                }
                pause = (pause * 2).min(MOST_PAUSE);
            } else {
                pause = Duration::from_secs(1);
            }
        }
    }

    /// Waits until something has arrived, or whether that is wanted changes.
    async fn receive_batch(&self, wanted: &mut watch::Receiver<bool>) -> Result<()> {
        std::fs::create_dir_all(&self.arriving)
            .with_context(|| format!("{} cannot be written to", self.folder.display()))?;
        // Names what others who use this PC need not know.
        pane_transport::write_private_file(&self.log, b"")?;
        let log = std::fs::OpenOptions::new().append(true).open(&self.log)?;
        let mut args: Vec<&OsStr> = ["file", "get", "--wait", "--verbose", "--conflict=rename"]
            .map(OsStr::new)
            .into();
        args.push(self.arriving.as_os_str());
        let mut command = self.command(args)?;
        let mut child = command.stdout(log).stderr(Stdio::piped()).spawn()?;
        let mut stderr = child.stderr.take().context("no stderr")?;
        let mut said = Vec::new();
        // A problem is known at once. Waiting is what it looks like when all is well.
        let settled = tokio::time::sleep(Duration::from_secs(3));
        tokio::pin!(settled);
        let mut waiting = false;
        loop {
            tokio::select! {
                result = stderr.read_to_end(&mut said) => {
                    result?;
                    let status = child.wait().await?;
                    ensure!(status.success(), explain(&said));
                    return Ok(());
                }
                _ = &mut settled, if !waiting => {
                    waiting = true;
                    if self.state().is_some_and(|state| state.problem.is_some()) {
                        self.change(|state| state.problem = None);
                    }
                }
                _ = wanted.changed() => {
                    // Until it has ended, it could still finish a file.
                    child.kill().await?;
                    return Ok(());
                }
            }
        }
    }

    /// Moves what has arrived whole to where the user finds it.
    fn take_in(&self) {
        let Ok(entries) = std::fs::read_dir(&self.arriving) else {
            return;
        };
        let log = std::fs::read(&self.log).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        let mut arrived = Vec::new();
        for path in entries.flatten().map(|entry| entry.path()) {
            let size = path.symlink_metadata().map_or(0, |about| about.len());
            // Tailscale says so before it lets go of its own copy. Any other file is a part of one
            // that it will deliver again.
            let whole = log.contains(&format!(" as {} ({size} bytes)\n", path.display()));
            let result = if whole {
                move_into(&path, &self.folder).map(|to| arrived.push(to))
            } else {
                std::fs::remove_file(&path).map_err(Into::into)
            };
            if let Err(err) = result {
                warn!("A received file stays in {}: {err:#}", path.display());
            }
        }
        // Unless something had to stay.
        let _ = std::fs::remove_dir(&self.arriving);
        if arrived.is_empty() {
            return;
        }
        info!(files = arrived.len(), "Received");
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.change(|state| {
            let new = arrived.iter().map(|path| Received {
                path: path.to_string_lossy().into_owned(),
                unix,
            });
            state.received.splice(0..0, new);
            state.received.truncate(REMEMBERED);
            let list = serde_json::to_vec_pretty(&state.received).unwrap_or_default();
            if let Err(err) = write_private_file(&self.list, &list) {
                warn!("Remember received files: {err:#}");
            }
        });
        // Tests must not tell whoever sits at this PC.
        if cfg!(test) {
            return;
        }
        tokio::spawn(async move {
            if let Err(err) = system::files_arrived(&arrived).await {
                warn!("No notification for received files: {err:#}");
            }
        });
    }

    /// The devices that can take a file now.
    pub async fn targets(&self) -> Result<Vec<Target>> {
        let output = self.command(["status", "--json"])?.output();
        let output = tokio::time::timeout(STATUS_TIMEOUT, output)
            .await
            .context("Tailscale does not answer")?
            .context("Tailscale is missing")?;
        let status: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        targets(&status)
    }

    pub fn send(self: &Arc<Self>, target: Target, paths: Vec<String>) -> Result<()> {
        let address: IpAddr = target.address.parse().context("That is not a device")?;
        ensure!(is_tailscale_ip(address), "That is not a device");
        ensure!(!paths.is_empty(), "There is nothing to send");
        for path in &paths {
            let path = Path::new(path);
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            ensure!(path.is_absolute(), "“{name}” cannot be found");
            let about = std::fs::metadata(path).with_context(|| format!("“{name}”"))?;
            ensure!(
                !about.is_dir(),
                "“{name}” is a folder. Only files can be sent; pack it first."
            );
        }
        let mut sending = self.sending.lock().unwrap();
        ensure!(
            sending.as_ref().is_none_or(|task| task.is_finished()),
            "Something else is still being sent"
        );
        let id = self.next_transfer.fetch_add(1, Ordering::Relaxed);
        self.change(|state| {
            state.transfer = Some(Transfer {
                id,
                device: target.name,
                files: paths.len(),
                sent: 0,
                waiting: false,
                failed: None,
            });
        });
        let files = Arc::clone(self);
        let task = tokio::spawn(async move {
            for path in paths {
                let result = files.send_one(address, &path).await;
                files.change(|state| {
                    if let Some(transfer) = &mut state.transfer {
                        transfer.waiting = false;
                        match &result {
                            Ok(()) => transfer.sent += 1,
                            Err(err) => transfer.failed = Some(format!("{err:#}")),
                        }
                    }
                });
                if let Err(err) = result {
                    return warn!("Sending failed: {err:#}");
                }
            }
        });
        *sending = Some(task.abort_handle());
        Ok(())
    }

    async fn send_one(&self, to: IpAddr, path: &str) -> Result<()> {
        let to = match to {
            IpAddr::V4(ip) => format!("{ip}:"),
            IpAddr::V6(ip) => format!("[{ip}]:"),
        };
        let mut command = self.command(["file", "cp", path, &to])?;
        let mut child = command
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stderr = child.stderr.take().context("no stderr")?;
        let (mut said, mut waiting) = (Vec::new(), false);
        while stderr.read_buf(&mut said).await? > 0 {
            // It keeps trying after that.
            if !waiting && String::from_utf8_lossy(&said).contains("is not replying") {
                waiting = true;
                self.change(|state| {
                    if let Some(transfer) = &mut state.transfer {
                        transfer.waiting = true;
                    }
                });
            }
        }
        ensure!(child.wait().await?.success(), explain(&said));
        Ok(())
    }

    pub fn stop_sending(&self) {
        let task = self.sending.lock().unwrap().take();
        // Ends `tailscale` with it.
        if let Some(task) = task.filter(|task| !task.is_finished()) {
            task.abort();
            self.change(|state| state.transfer = None);
        }
    }
}

fn targets(status: &Value) -> Result<Vec<Target>> {
    if status["BackendState"] != "Running" {
        bail!("Tailscale is not connected on this PC.");
    }
    let mut targets: Vec<Target> = status["Peer"]
        .as_object()
        .into_iter()
        .flat_map(|peers| peers.values())
        .filter(|peer| peer["Online"] == true && peer["TaildropTarget"] == AVAILABLE)
        .filter_map(|peer| {
            let name = peer["DNSName"].as_str()?.split('.').next()?;
            Some(Target {
                name: name.into(),
                address: peer["TailscaleIPs"][0].as_str()?.into(),
            })
        })
        .collect();
    targets.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(targets)
}

/// What went wrong, from what `tailscale` wrote about it.
fn explain(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    if text.contains("--operator") || text.to_lowercase().contains("access denied") {
        return NOT_ALLOWED.into();
    }
    let line = text
        .lines()
        .map(|line| line.trim_start_matches("\r\u{1b}[K").trim())
        .rfind(|line| !line.is_empty() && !line.starts_with('#'));
    match line {
        Some(line) => format!("Tailscale says: {line}"),
        None => "Tailscale gave no reason.".into(),
    }
}

/// Never replaces a file: "a.txt" becomes "a (1).txt" if there is one already.
fn move_into(file: &Path, folder: &Path) -> Result<PathBuf> {
    let part = |part: Option<&OsStr>| part.unwrap_or_default().to_string_lossy().into_owned();
    let (stem, extension) = (part(file.file_stem()), part(file.extension()));
    for number in 0..1000 {
        let mut name = stem.clone();
        if number > 0 {
            name += &format!(" ({number})");
        }
        if !extension.is_empty() {
            name += &format!(".{extension}");
        }
        let to = folder.join(name);
        // Takes the name first, since moving would replace.
        match std::fs::File::create_new(&to) {
            Ok(_) => {
                if let Err(err) = std::fs::rename(file, &to) {
                    let _ = std::fs::remove_file(&to);
                    return Err(err).context("move it");
                }
                return Ok(to);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).context("save it"),
        }
    }
    bail!("too many files with this name")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_devices_that_can_take_a_file_are_offered() {
        let peer = |name: &str, online: bool, can: u64| {
            serde_json::json!({"DNSName": format!("{name}.net.ts.net."), "Online": online,
                "TaildropTarget": can, "TailscaleIPs": ["100.64.0.9", "fd7a::9"]})
        };
        let mut status = serde_json::json!({"BackendState": "Running", "Peer": {
            "a": peer("tablet", true, 1), "b": peer("phone", true, 1),
            "c": peer("old", false, 5), "d": peer("not-mine", true, 9)}});
        let names: Vec<_> = targets(&status)
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["phone", "tablet"]);
        status["BackendState"] = "Stopped".into();
        assert!(targets(&status).is_err());
    }

    #[test]
    fn reasons_are_readable() {
        let denied = b"Access denied: file access denied\n\nUse 'sudo tailscale file get'.\n";
        assert!(explain(denied).contains("sudo tailscale set --operator=$USER"));
        let text = "\r\x1b[K# warning: phone is not replying; trying anyway\nno route\n";
        assert_eq!(explain(text.as_bytes()), "Tailscale says: no route");
        assert_eq!(explain(b""), "Tailscale gave no reason.");
    }
}
