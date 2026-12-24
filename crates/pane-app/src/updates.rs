//! Tells when there is a new version. Once a day this asks the project's page on GitHub where its
//! newest release is, which says nothing about this PC, and only while the user wants it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use tokio::process::Command;
use tokio::sync::watch;
use tracing::debug;

pub const WEBSITE: &str = "https://github.com/akhan157/pane";
const DAY: u64 = 24 * 3600;
/// Also how soon it is noticed that a day has passed after the PC was asleep.
const LOOK: Duration = Duration::from_secs(1800);

/// What is remembered: `on`, when it was last asked, and the answer, one per line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Memory {
    on: bool,
    asked: u64,
    latest: String,
}

impl Memory {
    fn read(text: &str) -> Self {
        let mut lines = text.lines();
        Self {
            on: lines.next() != Some("off"),
            asked: lines.next().and_then(|l| l.parse().ok()).unwrap_or(0),
            latest: lines.next().unwrap_or_default().into(),
        }
    }

    fn write(&self, path: &Path) -> Result<()> {
        let on = if self.on { "on" } else { "off" };
        std::fs::create_dir_all(path.parent().context("no directory")?)?;
        std::fs::write(path, format!("{on}\n{}\n{}\n", self.asked, self.latest))
            .with_context(|| format!("write {}", path.display()))
    }
}

pub struct Updates {
    file: PathBuf,
    /// Without one nothing is ever asked: while the app is only being tried out.
    releases: Option<String>,
    wanted: watch::Receiver<bool>,
}

impl Updates {
    /// The sender switches it on and off, and begins with what was chosen last time.
    pub fn new(config_dir: &Path, real: bool) -> (Self, watch::Sender<bool>) {
        let file = config_dir.join("updates");
        let on = Memory::read(&std::fs::read_to_string(&file).unwrap_or_default()).on;
        let (choose, wanted) = watch::channel(on);
        let releases = std::env::var("PANE_RELEASES")
            .ok()
            .or_else(|| real.then(|| format!("{WEBSITE}/releases/latest")));
        let updates = Self {
            file,
            releases,
            wanted,
        };
        (updates, choose)
    }

    /// `tell` gets the number of a newer version, or nothing if there is none.
    pub async fn run(mut self, tell: impl Fn(Option<String>)) {
        let text = std::fs::read_to_string(&self.file).unwrap_or_default();
        let mut memory = Memory::read(&text);
        loop {
            let on = *self.wanted.borrow_and_update();
            let before = memory.clone();
            memory.on = on;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            // Not "less than a day ago", or a wrong clock could stop it for years.
            let due = now.abs_diff(memory.asked) >= DAY;
            if let Some(releases) = self.releases.as_ref().filter(|_| on && due) {
                memory.asked = now;
                match newest(releases).await {
                    Ok(latest) => memory.latest = latest,
                    Err(err) => debug!("No answer about new versions: {err:#}"),
                }
            }
            if memory != before
                && let Err(err) = memory.write(&self.file)
            {
                debug!("{err:#}");
            }
            let new = on && is_newer(&memory.latest, env!("CARGO_PKG_VERSION"));
            tell(new.then(|| memory.latest.clone()));
            tokio::select! {
                _ = tokio::time::sleep(LOOK) => {}
                changed = self.wanted.changed() => if changed.is_err() {
                    return std::future::pending().await;
                }
            }
        }
    }
}

/// GitHub answers with where the newest release is.
async fn newest(releases: &str) -> Result<String> {
    let mut curl = Command::new("curl");
    #[cfg(windows)]
    curl.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let output = curl
        .args(["-q", "-sS", "--max-time", "20", "-o"])
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" })
        .args(["-w", "%{redirect_url}", releases])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("run curl")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    version_in(&String::from_utf8_lossy(&output.stdout)).context("no release yet")
}

fn version_in(address: &str) -> Option<String> {
    let version = address.trim().rsplit_once("/releases/tag/v")?.1;
    numbers(version).map(|_| version.into())
}

fn numbers(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.').map(|part| {
        let digits = part.bytes().all(|b| b.is_ascii_digit());
        part.parse().ok().filter(|_| digits)
    });
    let numbers = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(numbers)
}

fn is_newer(version: &str, than: &str) -> bool {
    matches!((numbers(version), numbers(than)), (Some(new), Some(old)) if new > old)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_numbers_not_letters() {
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.3.0", "0.3.0"));
        assert!(!is_newer("0.2.9", "0.3.0"));
        for nonsense in ["", "1.0", "1.0.0.0", "1.0.0-rc1", "+9.0.0", "9.0.x"] {
            assert!(!is_newer(nonsense, "0.3.0"), "{nonsense}");
        }
    }

    #[test]
    fn only_takes_a_version_from_a_release() {
        let page = "https://github.com/akhan157/pane/releases";
        assert_eq!(version_in(&format!("{page}/tag/v0.4.1")).unwrap(), "0.4.1");
        assert_eq!(version_in(page), None);
        assert_eq!(version_in(&format!("{page}/tag/v1.2.3<b>")), None);
        assert_eq!(version_in(""), None);
    }

    #[test]
    fn remembers_the_choice() {
        let memory = Memory {
            on: false,
            asked: 12,
            latest: "0.4.0".into(),
        };
        let dir = std::env::temp_dir().join(format!("pane-updates-{}", std::process::id()));
        let path = dir.join("updates");
        memory.write(&path).unwrap();
        assert_eq!(
            Memory::read(&std::fs::read_to_string(&path).unwrap()),
            memory
        );
        assert!(Memory::read("").on);
        let _ = std::fs::remove_dir_all(dir);
    }
}
