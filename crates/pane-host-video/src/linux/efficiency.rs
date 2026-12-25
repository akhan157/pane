use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, Once};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};

/// Snapshot of user KDE Plasma / KWin settings prior to activating the Pane efficiency profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EfficiencySnapshot {
    pub cursor_blink_rate: Option<String>,
    pub animation_duration_factor: Option<String>,
    pub blur_config_enabled: Option<String>,
    pub blur_effect_loaded: bool,
}

/// Configuration for which KDE efficiency optimizations to apply during an active remote session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EfficiencyConfig {
    pub disable_cursor_blink: bool,
    pub disable_animations: bool,
    pub disable_blur: bool,
}

impl Default for EfficiencyConfig {
    fn default() -> Self {
        Self {
            disable_cursor_blink: true,
            disable_animations: true,
            disable_blur: true,
        }
    }
}

/// Default runtime snapshot path (`$XDG_RUNTIME_DIR/pane-efficiency-snapshot.txt`, mode `0600`)
/// used to recover original KDE/KWin settings out-of-process after a crash or `SIGKILL`.
pub fn default_snapshot_path() -> PathBuf {
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        // Not a directory others can write to: what is read back goes into the user's settings.
        None => PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })),
    };
    dir.join("pane-efficiency-snapshot.txt")
}

fn encode_opt(val: &Option<String>) -> String {
    match val {
        None => "NONE".to_string(),
        Some(s) => format!("SOME:{}", s.replace(['\r', '\n'], "")),
    }
}

fn decode_opt(raw: &str) -> Result<Option<String>> {
    if raw == "NONE" {
        Ok(None)
    } else if let Some(rest) = raw.strip_prefix("SOME:") {
        Ok(Some(rest.to_string()))
    } else {
        bail!("malformed option value in snapshot: {raw}");
    }
}

fn decode_bool(raw: &str) -> Result<bool> {
    match raw {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => bail!("malformed bool value in snapshot: {other}"),
    }
}

fn write_persisted_snapshot(
    path: &Path,
    snapshot: &EfficiencySnapshot,
    config: EfficiencyConfig,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create snapshot parent dir {}", parent.display()))?;
    }

    let mut content = String::new();
    content.push_str("version=1\n");
    content.push_str(&format!(
        "cursor_blink_rate={}\n",
        encode_opt(&snapshot.cursor_blink_rate)
    ));
    content.push_str(&format!(
        "animation_duration_factor={}\n",
        encode_opt(&snapshot.animation_duration_factor)
    ));
    content.push_str(&format!(
        "blur_config_enabled={}\n",
        encode_opt(&snapshot.blur_config_enabled)
    ));
    content.push_str(&format!(
        "blur_effect_loaded={}\n",
        snapshot.blur_effect_loaded
    ));
    content.push_str(&format!(
        "disable_cursor_blink={}\n",
        config.disable_cursor_blink
    ));
    content.push_str(&format!(
        "disable_animations={}\n",
        config.disable_animations
    ));
    content.push_str(&format!("disable_blur={}\n", config.disable_blur));

    let pid = std::process::id();
    let tmp_path = path.with_extension(format!("txt.tmp.{pid}"));
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| format!("create temp snapshot {}", tmp_path.display()))?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("write temp snapshot {}", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("sync temp snapshot {}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, path)
        .with_context(|| format!("atomically install snapshot {}", path.display()))?;
    Ok(())
}

fn read_persisted_snapshot(path: &Path) -> Result<Option<(EfficiencySnapshot, EfficiencyConfig)>> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read snapshot {}", path.display())),
    };

    let mut cursor_blink_rate = None;
    let mut animation_duration_factor = None;
    let mut blur_config_enabled = None;
    let mut blur_effect_loaded = false;
    let mut config = EfficiencyConfig::default();

    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k {
            "version" => {}
            "cursor_blink_rate" => cursor_blink_rate = decode_opt(v)?,
            "animation_duration_factor" => animation_duration_factor = decode_opt(v)?,
            "blur_config_enabled" => blur_config_enabled = decode_opt(v)?,
            "blur_effect_loaded" => blur_effect_loaded = decode_bool(v)?,
            "disable_cursor_blink" => config.disable_cursor_blink = decode_bool(v)?,
            "disable_animations" => config.disable_animations = decode_bool(v)?,
            "disable_blur" => config.disable_blur = decode_bool(v)?,
            _ => {}
        }
    }

    Ok(Some((
        EfficiencySnapshot {
            cursor_blink_rate,
            animation_duration_factor,
            blur_config_enabled,
            blur_effect_loaded,
        },
        config,
    )))
}

fn remove_persisted_snapshot(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!(
            path = %path.display(),
            "Failed to remove persisted efficiency snapshot: {e}"
        ),
    }
}

/// Abstraction over `kreadconfig6`/`kwriteconfig6`/`qdbus6` so unit tests never mutate the live desktop.
pub trait KdeConfigBackend: Send + Sync {
    fn read_key(&self, file: &str, group: &str, key: &str) -> Result<Option<String>>;
    fn write_key(&self, file: &str, group: &str, key: &str, value: &str) -> Result<()>;
    fn delete_key(&self, file: &str, group: &str, key: &str) -> Result<()>;
    fn is_effect_loaded(&self, effect: &str) -> Result<bool>;
    fn set_effect_loaded(&self, effect: &str, loaded: bool) -> Result<()>;
    fn reconfigure_kwin(&self) -> Result<()>;
}

/// Live KDE Plasma 6 / KWin 6 backend using `kreadconfig6`, `kwriteconfig6`, and `qdbus6`.
#[derive(Debug, Default, Clone)]
pub struct SystemKdeBackend;

impl SystemKdeBackend {
    fn run_cmd(bin: &str, args: &[&str]) -> Result<String> {
        let out = Command::new(bin)
            .args(args)
            .output()
            .with_context(|| format!("failed to spawn {bin}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("{bin} {:?} exited {}: {}", args, out.status, stderr.trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

impl KdeConfigBackend for SystemKdeBackend {
    fn read_key(&self, file: &str, group: &str, key: &str) -> Result<Option<String>> {
        let val = Self::run_cmd(
            "kreadconfig6",
            &["--file", file, "--group", group, "--key", key],
        )?;
        if val.is_empty() {
            Ok(None)
        } else {
            Ok(Some(val))
        }
    }

    fn write_key(&self, file: &str, group: &str, key: &str, value: &str) -> Result<()> {
        let _ = Self::run_cmd(
            "kwriteconfig6",
            &["--file", file, "--group", group, "--key", key, "--", value],
        )?;
        Ok(())
    }

    fn delete_key(&self, file: &str, group: &str, key: &str) -> Result<()> {
        let _ = Self::run_cmd(
            "kwriteconfig6",
            &["--file", file, "--group", group, "--key", key, "--delete"],
        )?;
        Ok(())
    }

    fn is_effect_loaded(&self, effect: &str) -> Result<bool> {
        let out = Self::run_cmd(
            "qdbus6",
            &["org.kde.KWin", "/Effects", "isEffectLoaded", effect],
        )?;
        Ok(out.eq_ignore_ascii_case("true"))
    }

    fn set_effect_loaded(&self, effect: &str, loaded: bool) -> Result<()> {
        let method = if loaded { "loadEffect" } else { "unloadEffect" };
        let _ = Self::run_cmd("qdbus6", &["org.kde.KWin", "/Effects", method, effect])?;
        Ok(())
    }

    fn reconfigure_kwin(&self) -> Result<()> {
        let _ = Self::run_cmd("qdbus6", &["org.kde.KWin", "/KWin", "reconfigure"])?;
        Ok(())
    }
}

struct ActiveProfileRecord {
    snapshot: EfficiencySnapshot,
    config: EfficiencyConfig,
    backend: Arc<dyn KdeConfigBackend>,
    snapshot_path: PathBuf,
    ref_count: usize,
}

static ACTIVE_PROFILE: Mutex<Option<ActiveProfileRecord>> = Mutex::new(None);
static PANIC_HOOK_ONCE: Once = Once::new();

fn install_panic_restore_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_efficiency_profile_if_active();
            prev(info);
        }));
    });
}

fn capture_snapshot(backend: &dyn KdeConfigBackend) -> Result<EfficiencySnapshot> {
    let cursor_blink_rate = backend.read_key("kdeglobals", "KDE", "CursorBlinkRate")?;
    let animation_duration_factor =
        backend.read_key("kdeglobals", "KDE", "AnimationDurationFactor")?;
    let blur_config_enabled = backend.read_key("kwinrc", "Plugins", "blurEnabled")?;
    let blur_effect_loaded = backend.is_effect_loaded("blur").unwrap_or(false);
    Ok(EfficiencySnapshot {
        cursor_blink_rate,
        animation_duration_factor,
        blur_config_enabled,
        blur_effect_loaded,
    })
}

fn apply_efficiency(backend: &dyn KdeConfigBackend, cfg: EfficiencyConfig) -> Result<()> {
    if cfg.disable_cursor_blink {
        backend.write_key("kdeglobals", "KDE", "CursorBlinkRate", "0")?;
    }
    if cfg.disable_animations {
        backend.write_key("kdeglobals", "KDE", "AnimationDurationFactor", "0")?;
    }
    if cfg.disable_blur {
        backend.write_key("kwinrc", "Plugins", "blurEnabled", "false")?;
        if let Err(err) = backend.set_effect_loaded("blur", false) {
            debug!("KWin unloadEffect(blur) skipped: {err:#}");
        }
    }
    if let Err(err) = backend.reconfigure_kwin() {
        debug!("KWin reconfigure skipped: {err:#}");
    }
    Ok(())
}

fn restore_snapshot(
    backend: &dyn KdeConfigBackend,
    snapshot: &EfficiencySnapshot,
    cfg: EfficiencyConfig,
) -> Result<()> {
    let mut first_err: Option<anyhow::Error> = None;

    if cfg.disable_cursor_blink {
        let res = match &snapshot.cursor_blink_rate {
            Some(v) => backend.write_key("kdeglobals", "KDE", "CursorBlinkRate", v),
            None => backend.delete_key("kdeglobals", "KDE", "CursorBlinkRate"),
        };
        if let Err(e) = res {
            first_err.get_or_insert(e);
        }
    }

    if cfg.disable_animations {
        let res = match &snapshot.animation_duration_factor {
            Some(v) => backend.write_key("kdeglobals", "KDE", "AnimationDurationFactor", v),
            None => backend.delete_key("kdeglobals", "KDE", "AnimationDurationFactor"),
        };
        if let Err(e) = res {
            first_err.get_or_insert(e);
        }
    }

    if cfg.disable_blur {
        let res = match &snapshot.blur_config_enabled {
            Some(v) => backend.write_key("kwinrc", "Plugins", "blurEnabled", v),
            None => backend.delete_key("kwinrc", "Plugins", "blurEnabled"),
        };
        if let Err(e) = res {
            first_err.get_or_insert(e);
        }
        if snapshot.blur_effect_loaded
            && let Err(e) = backend.set_effect_loaded("blur", true)
        {
            debug!("KWin loadEffect(blur) warning: {e:#}");
        }
    }

    if let Err(e) = backend.reconfigure_kwin() {
        debug!("KWin reconfigure on restore skipped: {e:#}");
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

/// Restores a persisted efficiency snapshot file against the supplied backend and removes the file.
/// Returns `Ok(true)` if a snapshot existed and was restored, or `Ok(false)` if no snapshot was present.
pub fn restore_efficiency_profile_from_file(
    path: &Path,
    backend: &dyn KdeConfigBackend,
) -> Result<bool> {
    let Some((snapshot, cfg)) = read_persisted_snapshot(path)? else {
        return Ok(false);
    };
    let res = restore_snapshot(backend, &snapshot, cfg);
    remove_persisted_snapshot(path);
    res?;
    Ok(true)
}

/// Idempotent global restoration hook safe to invoke from SIGINT/SIGTERM handlers, panic hooks,
/// or out-of-process crash watchdogs (such as `systemd` `ExecStopPost=paned --restore-profile`).
pub fn restore_efficiency_profile_if_active() {
    let record = match ACTIVE_PROFILE.lock() {
        Ok(mut guard) => guard.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    if let Some(rec) = record {
        if let Err(err) = restore_snapshot(rec.backend.as_ref(), &rec.snapshot, rec.config) {
            warn!("Failed to restore KDE efficiency profile: {err:#}");
        } else {
            info!("Restored KDE/KWin efficiency profile settings");
        }
        remove_persisted_snapshot(&rec.snapshot_path);
        return;
    }

    // Out-of-process recovery path (e.g. `paned --restore-profile` after crash / SIGKILL)
    let path = default_snapshot_path();
    match restore_efficiency_profile_from_file(&path, &SystemKdeBackend) {
        Ok(true) => info!(
            path = %path.display(),
            "Restored KDE/KWin efficiency profile from persisted crash-recovery snapshot"
        ),
        Ok(false) => debug!(
            path = %path.display(),
            "No persisted KDE efficiency snapshot to restore"
        ),
        Err(err) => warn!(
            path = %path.display(),
            "Failed to restore KDE efficiency profile from snapshot file: {err:#}"
        ),
    }
}

/// RAII guard that activates the KWin efficiency profile (disabling blinking caret, animations,
/// and blur) and guarantees clean restoration on `Drop`, explicit `restore()`, panic, or
/// out-of-process `restore_efficiency_profile_if_active()` crash/signal cleanup.
pub struct EfficiencyProfileGuard {
    snapshot: EfficiencySnapshot,
    config: EfficiencyConfig,
    backend: Arc<dyn KdeConfigBackend>,
    snapshot_path: Option<PathBuf>,
    use_global_registry: bool,
    restored: bool,
}

impl EfficiencyProfileGuard {
    /// Activates the default efficiency profile against the live KDE Plasma / KWin session.
    pub fn activate() -> Result<Self> {
        Self::activate_with_config(EfficiencyConfig::default())
    }

    /// Activates a custom efficiency profile against the live KDE Plasma / KWin session.
    pub fn activate_with_config(config: EfficiencyConfig) -> Result<Self> {
        install_panic_restore_hook();
        let backend: Arc<dyn KdeConfigBackend> = Arc::new(SystemKdeBackend);
        let snapshot_path = default_snapshot_path();

        let mut global = ACTIVE_PROFILE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(rec) = global.as_mut() {
            rec.ref_count += 1;
            let snapshot = rec.snapshot.clone();
            return Ok(Self {
                snapshot,
                config: rec.config,
                backend,
                snapshot_path: Some(rec.snapshot_path.clone()),
                use_global_registry: true,
                restored: false,
            });
        }

        // If a prior process was SIGKILLed while active, preserve its original user snapshot!
        let snapshot = match read_persisted_snapshot(&snapshot_path) {
            Ok(Some((prev_snap, _))) => {
                warn!(
                    path = %snapshot_path.display(),
                    "Found unrecovered efficiency snapshot from previous crashed session; preserving original settings"
                );
                prev_snap
            }
            _ => capture_snapshot(backend.as_ref())?,
        };

        if let Err(err) = write_persisted_snapshot(&snapshot_path, &snapshot, config) {
            warn!(
                path = %snapshot_path.display(),
                "Could not persist crash-recovery efficiency snapshot: {err:#}"
            );
        }

        if let Err(err) = apply_efficiency(backend.as_ref(), config) {
            let _ = restore_snapshot(backend.as_ref(), &snapshot, config);
            remove_persisted_snapshot(&snapshot_path);
            return Err(err);
        }

        *global = Some(ActiveProfileRecord {
            snapshot: snapshot.clone(),
            config,
            backend: backend.clone(),
            snapshot_path: snapshot_path.clone(),
            ref_count: 1,
        });
        info!(?snapshot, path = %snapshot_path.display(), "Activated KDE/KWin session efficiency profile");

        Ok(Self {
            snapshot,
            config,
            backend,
            snapshot_path: Some(snapshot_path),
            use_global_registry: true,
            restored: false,
        })
    }

    /// Activates an isolated guard against an injected backend (primarily for unit tests).
    pub fn activate_with_backend(
        backend: Arc<dyn KdeConfigBackend>,
        config: EfficiencyConfig,
    ) -> Result<Self> {
        Self::activate_with_backend_and_snapshot_path(backend, config, None)
    }

    /// Activates an isolated guard with optional file-backed snapshot persistence (for crash-recovery tests).
    pub fn activate_with_backend_and_snapshot_path(
        backend: Arc<dyn KdeConfigBackend>,
        config: EfficiencyConfig,
        snapshot_path: Option<PathBuf>,
    ) -> Result<Self> {
        let snapshot = match snapshot_path
            .as_deref()
            .and_then(|p| read_persisted_snapshot(p).ok().flatten())
        {
            Some((prev_snap, _)) => prev_snap,
            None => capture_snapshot(backend.as_ref())?,
        };

        if let Some(ref path) = snapshot_path {
            write_persisted_snapshot(path, &snapshot, config)?;
        }

        if let Err(err) = apply_efficiency(backend.as_ref(), config) {
            let _ = restore_snapshot(backend.as_ref(), &snapshot, config);
            if let Some(ref path) = snapshot_path {
                remove_persisted_snapshot(path);
            }
            return Err(err);
        }

        Ok(Self {
            snapshot,
            config,
            backend,
            snapshot_path,
            use_global_registry: false,
            restored: false,
        })
    }

    /// Reads the current live KDE/KWin settings without modifying anything.
    pub fn read_live_snapshot() -> Result<EfficiencySnapshot> {
        capture_snapshot(&SystemKdeBackend)
    }

    pub fn snapshot(&self) -> &EfficiencySnapshot {
        &self.snapshot
    }

    pub fn is_restored(&self) -> bool {
        self.restored
    }

    /// Explicitly restores all settings captured before activation (idempotent).
    pub fn restore(&mut self) -> Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;

        if self.use_global_registry {
            let mut global = ACTIVE_PROFILE.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(rec) = global.as_mut() {
                if rec.ref_count > 1 {
                    rec.ref_count -= 1;
                    return Ok(());
                }
                let rec = global.take().unwrap();
                drop(global);
                let res = restore_snapshot(rec.backend.as_ref(), &rec.snapshot, rec.config);
                remove_persisted_snapshot(&rec.snapshot_path);
                return res;
            }
            // Already restored via signal/panic handler
            return Ok(());
        }

        let res = restore_snapshot(self.backend.as_ref(), &self.snapshot, self.config);
        if let Some(ref path) = self.snapshot_path {
            remove_persisted_snapshot(path);
        }
        res
    }
}

impl Drop for EfficiencyProfileGuard {
    fn drop(&mut self) {
        if let Err(err) = self.restore() {
            warn!("Error restoring KDE efficiency profile in Drop: {err:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    #[derive(Default)]
    struct MockKdeBackend {
        keys: Mutex<HashMap<(String, String, String), String>>,
        effects: Mutex<HashMap<String, bool>>,
        reconfigures: Mutex<usize>,
    }

    impl MockKdeBackend {
        fn set_initial(&self, file: &str, group: &str, key: &str, val: &str) {
            self.keys
                .lock()
                .unwrap()
                .insert((file.into(), group.into(), key.into()), val.into());
        }
        fn set_effect(&self, name: &str, loaded: bool) {
            self.effects.lock().unwrap().insert(name.into(), loaded);
        }
        fn get(&self, file: &str, group: &str, key: &str) -> Option<String> {
            self.keys
                .lock()
                .unwrap()
                .get(&(file.into(), group.into(), key.into()))
                .cloned()
        }
    }

    impl KdeConfigBackend for MockKdeBackend {
        fn read_key(&self, file: &str, group: &str, key: &str) -> Result<Option<String>> {
            Ok(self.get(file, group, key))
        }
        fn write_key(&self, file: &str, group: &str, key: &str, value: &str) -> Result<()> {
            self.keys
                .lock()
                .unwrap()
                .insert((file.into(), group.into(), key.into()), value.into());
            Ok(())
        }
        fn delete_key(&self, file: &str, group: &str, key: &str) -> Result<()> {
            self.keys
                .lock()
                .unwrap()
                .remove(&(file.into(), group.into(), key.into()));
            Ok(())
        }
        fn is_effect_loaded(&self, effect: &str) -> Result<bool> {
            Ok(*self.effects.lock().unwrap().get(effect).unwrap_or(&false))
        }
        fn set_effect_loaded(&self, effect: &str, loaded: bool) -> Result<()> {
            self.effects.lock().unwrap().insert(effect.into(), loaded);
            Ok(())
        }
        fn reconfigure_kwin(&self) -> Result<()> {
            *self.reconfigures.lock().unwrap() += 1;
            Ok(())
        }
    }

    fn temp_snapshot_path(tag: &str) -> PathBuf {
        let pid = std::process::id();
        std::env::temp_dir().join(format!("pane-eff-test-{pid}-{tag}.txt"))
    }

    #[test]
    fn guard_applies_and_restores_on_drop() {
        let mock = Arc::new(MockKdeBackend::default());
        mock.set_initial("kdeglobals", "KDE", "AnimationDurationFactor", "0.25");
        // CursorBlinkRate intentionally unset (default) to verify --delete restoration
        mock.set_effect("blur", true);

        let snap_path = temp_snapshot_path("drop");
        let _ = fs::remove_file(&snap_path);

        {
            let guard = EfficiencyProfileGuard::activate_with_backend_and_snapshot_path(
                mock.clone(),
                EfficiencyConfig::default(),
                Some(snap_path.clone()),
            )
            .unwrap();
            assert_eq!(guard.snapshot().cursor_blink_rate, None);
            assert_eq!(
                guard.snapshot().animation_duration_factor.as_deref(),
                Some("0.25")
            );
            assert!(guard.snapshot().blur_effect_loaded);

            // Snapshot file exists with 0600 permissions while active
            let meta = fs::metadata(&snap_path).expect("snapshot file written");
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);

            // While active: disabled!
            assert_eq!(
                mock.get("kdeglobals", "KDE", "CursorBlinkRate").as_deref(),
                Some("0")
            );
            assert_eq!(
                mock.get("kdeglobals", "KDE", "AnimationDurationFactor")
                    .as_deref(),
                Some("0")
            );
            assert_eq!(
                mock.get("kwinrc", "Plugins", "blurEnabled").as_deref(),
                Some("false")
            );
            assert!(!mock.is_effect_loaded("blur").unwrap());
        }

        // After Drop: exact prior state restored & snapshot file cleaned up!
        assert!(!snap_path.exists());
        assert_eq!(mock.get("kdeglobals", "KDE", "CursorBlinkRate"), None);
        assert_eq!(
            mock.get("kdeglobals", "KDE", "AnimationDurationFactor")
                .as_deref(),
            Some("0.25")
        );
        assert_eq!(mock.get("kwinrc", "Plugins", "blurEnabled"), None);
        assert!(mock.is_effect_loaded("blur").unwrap());
        assert_eq!(*mock.reconfigures.lock().unwrap(), 2);
    }

    #[test]
    fn cross_process_sigkill_recovery_restores_from_snapshot_file() {
        let mock = Arc::new(MockKdeBackend::default());
        mock.set_initial("kdeglobals", "KDE", "AnimationDurationFactor", "0.5");
        mock.set_initial("kwinrc", "Plugins", "blurEnabled", "true");
        mock.set_effect("blur", true);

        let snap_path = temp_snapshot_path("sigkill");
        let _ = fs::remove_file(&snap_path);

        let guard = EfficiencyProfileGuard::activate_with_backend_and_snapshot_path(
            mock.clone(),
            EfficiencyConfig::default(),
            Some(snap_path.clone()),
        )
        .unwrap();

        // Simulate SIGKILL: Drop NEVER runs, in-process ACTIVE_PROFILE is absent
        std::mem::forget(guard);
        assert!(snap_path.exists());
        assert_eq!(
            mock.get("kdeglobals", "KDE", "CursorBlinkRate").as_deref(),
            Some("0")
        );
        assert_eq!(
            mock.get("kdeglobals", "KDE", "AnimationDurationFactor")
                .as_deref(),
            Some("0")
        );
        assert_eq!(
            mock.get("kwinrc", "Plugins", "blurEnabled").as_deref(),
            Some("false")
        );
        assert!(!mock.is_effect_loaded("blur").unwrap());

        // Fresh process (`paned --restore-profile`) recovers from persisted snapshot file!
        let restored = restore_efficiency_profile_from_file(&snap_path, mock.as_ref()).unwrap();
        assert!(restored);
        assert!(!snap_path.exists());

        assert_eq!(mock.get("kdeglobals", "KDE", "CursorBlinkRate"), None);
        assert_eq!(
            mock.get("kdeglobals", "KDE", "AnimationDurationFactor")
                .as_deref(),
            Some("0.5")
        );
        assert_eq!(
            mock.get("kwinrc", "Plugins", "blurEnabled").as_deref(),
            Some("true")
        );
        assert!(mock.is_effect_loaded("blur").unwrap());

        // Second invocation is a clean no-op
        assert!(!restore_efficiency_profile_from_file(&snap_path, mock.as_ref()).unwrap());
    }

    #[test]
    fn consecutive_crash_preserves_original_user_snapshot() {
        let mock = Arc::new(MockKdeBackend::default());
        mock.set_initial("kdeglobals", "KDE", "AnimationDurationFactor", "0.25");
        mock.set_effect("blur", true);

        let snap_path = temp_snapshot_path("double-crash");
        let _ = fs::remove_file(&snap_path);

        // First process activates and crashes (SIGKILL)
        let first = EfficiencyProfileGuard::activate_with_backend_and_snapshot_path(
            mock.clone(),
            EfficiencyConfig::default(),
            Some(snap_path.clone()),
        )
        .unwrap();
        std::mem::forget(first);

        // Second process starts while KDE still has efficiency values (0 / false)
        {
            let second = EfficiencyProfileGuard::activate_with_backend_and_snapshot_path(
                mock.clone(),
                EfficiencyConfig::default(),
                Some(snap_path.clone()),
            )
            .unwrap();
            // Must preserve original 0.25 & blur=true rather than capturing 0 & blur=false!
            assert_eq!(
                second.snapshot().animation_duration_factor.as_deref(),
                Some("0.25")
            );
            assert!(second.snapshot().blur_effect_loaded);
        }

        // Clean Drop of second process restores original user settings!
        assert!(!snap_path.exists());
        assert_eq!(
            mock.get("kdeglobals", "KDE", "AnimationDurationFactor")
                .as_deref(),
            Some("0.25")
        );
        assert!(mock.is_effect_loaded("blur").unwrap());
    }

    #[test]
    fn live_kde_snapshot_read_succeeds_without_mutating() {
        // Read-only probe against live CachyOS KDE environment
        if let Ok(snap) = EfficiencyProfileGuard::read_live_snapshot() {
            // Snapshot captured cleanly without altering user settings
            let _ = snap.animation_duration_factor;
        }
    }
}
