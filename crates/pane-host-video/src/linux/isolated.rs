use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};

use super::capture::probe_wayland_screencast_on_socket;
use crate::frame::align_even;
use pane_host_input::linux::im_bridge::separate_socket_path;

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration for an isolated nested `kwin_wayland --virtual` desktop session.
#[derive(Debug, Clone)]
pub struct IsolatedKwinConfig {
    /// Target physical panel width in pixels (e.g. Fold7 `1968`).
    pub width: u32,
    /// Target physical panel height in pixels (e.g. Fold7 `2184`).
    pub height: u32,
    pub refresh_mhz: u32,
    /// Fractional display scale percentage (e.g. `150` -> `1.5x`).
    pub scale_percent: u16,
    /// Launch a full isolated desktop shell (`plasmashell` with `konsole` fallback).
    pub launch_desktop_shell: bool,
    /// `pane-im` binary to run as this desktop's input method. It reports text-field focus and
    /// types composed text, over the socket returned by [`separate_socket_path`].
    pub input_method: Option<PathBuf>,
}

impl Default for IsolatedKwinConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            refresh_mhz: 60_000,
            scale_percent: 150,
            launch_desktop_shell: true,
            input_method: None,
        }
    }
}

impl IsolatedKwinConfig {
    pub(crate) fn scale(&self) -> f64 {
        self.scale_percent.clamp(50, 400) as f64 / 100.0
    }

    /// Mode requested from KWin. The height is even, as the video encoder requires. The width is a
    /// multiple of 8, because KWin rounds that of its custom modes down to one and the mode asked
    /// for would not exist.
    pub(crate) fn mode(&self) -> (u32, u32, u32) {
        (
            self.width.clamp(320, 7680) & !7,
            align_even(self.height.clamp(320, 4320)),
            self.refresh_mhz.clamp(30_000, 240_000),
        )
    }

    /// Two `kscreen-doctor` calls that give an output this size, refresh rate and scale.
    /// They must be separate: a mode can only be selected once it exists, and one unknown mode
    /// makes `kscreen-doctor` ignore everything else on its command line.
    pub(crate) fn output_commands(&self, output: &str) -> [Vec<String>; 2] {
        let (w, h, mhz) = self.mode();
        [
            vec![format!("output.{output}.addCustomMode.{w}.{h}.{mhz}.full")],
            vec![
                format!("output.{output}.mode.{w}x{h}@{}", (mhz + 500) / 1000),
                format!("output.{output}.scale.{}", format_scale(self.scale())),
            ],
        ]
    }
}

/// Config directory for the isolated desktop: a persistent directory in which every entry of the
/// real `~/.config` appears as a symlink, except those that must not be shared.
///
/// Sharing the shell's files would let the phone-sized desktop rearrange the panels of the main one.
/// Sharing a browser profile would make a browser started here open its window on the main monitor,
/// because browsers allow only one instance per profile.
fn prepare_config_home() -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let env_dir = |var: &str, default: &str| {
        std::env::var_os(var)
            .filter(|v| !v.is_empty())
            .map_or_else(|| home.join(default), PathBuf::from)
    };
    let real = env_dir("XDG_CONFIG_HOME", ".config");
    let isolated = env_dir("XDG_DATA_HOME", ".local/share").join("pane/desktop-config");
    link_config(&real, &isolated)?;
    Ok(isolated)
}

/// Settings the isolated desktop cannot override, as a value for `XDG_CONFIG_DIRS`.
///
/// "Shut down" in there would turn off the whole PC, and with it the connection.
fn prepare_policy(isolated: &Path) -> Result<std::ffi::OsString> {
    let dir = isolated.with_file_name("desktop-policy");
    fs::create_dir_all(&dir)?;
    let rules = "[KDE Action Restrictions][$i]\naction/logout=false\naction/lock_screen=false\naction/switch_user=false\naction/start_new_session=false\n";
    fs::write(dir.join("kdeglobals"), rules)?;
    let mut value = dir.into_os_string();
    value.push(":");
    value.push(
        std::env::var_os("XDG_CONFIG_DIRS")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/etc/xdg".into()),
    );
    Ok(value)
}

fn is_private_config(name: &str) -> bool {
    const PREFIXES: [&str; 6] = [
        "plasma",
        "kwin",
        "kscreen",
        "kglobalshortcuts",
        "ksmserver",
        "kactivitymanager",
    ];
    const BROWSERS: [&str; 8] = [
        "google-chrome",
        "chromium",
        "BraveSoftware",
        "microsoft-edge",
        "vivaldi",
        "opera",
        "mozilla",
        "zen",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p)) || BROWSERS.contains(&name) || name == "pane"
}

fn link_config(real: &Path, isolated: &Path) -> Result<()> {
    fs::create_dir_all(isolated).with_context(|| format!("create {}", isolated.display()))?;
    for entry in fs::read_dir(isolated)?.flatten() {
        // Drop links to things that are gone. Real files belong to the isolated desktop.
        let path = entry.path();
        if path.is_symlink() && !path.exists() {
            let _ = fs::remove_file(&path);
        }
    }
    let Ok(entries) = fs::read_dir(real) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str().is_none_or(is_private_config) {
            continue;
        }
        let link = isolated.join(&name);
        if !link.is_symlink() && !link.exists() {
            std::os::unix::fs::symlink(entry.path(), &link)
                .with_context(|| format!("link {}", link.display()))?;
        }
    }
    Ok(())
}

/// Manages an isolated nested `kwin_wayland --virtual --no-lockscreen --xwayland` compositor inside its own
/// D-Bus session (`dbus-run-session`) and process group.
///
/// The session never extends `HDMI-A-3`, never touches the host's KWin efficiency profile,
/// never updates host `systemd --user` activation env, and never shares pointer/keyboard state
/// with the host's primary display. On `stop()`/`Drop`, the entire isolated process group
/// (`dbus-daemon`, `kwin_wayland`, `Xwayland`, isolated `plasmashell`, and any child apps) is
/// terminated cleanly and its runtime files are removed.
pub struct IsolatedKwinSession {
    socket_name: String,
    runtime_dir: PathBuf,
    logical_width: u32,
    logical_height: u32,
    physical_width: u32,
    physical_height: u32,
    child: Option<Child>,
    pgid: libc::pid_t,
}

impl IsolatedKwinSession {
    pub fn start(config: IsolatedKwinConfig) -> Result<Self> {
        let runtime_dir = resolve_runtime_dir();
        fs::create_dir_all(&runtime_dir)
            .with_context(|| format!("ensure XDG_RUNTIME_DIR {} exists", runtime_dir.display()))?;

        let scale = config.scale();
        let (physical_w, physical_h, _) = config.mode();
        let logical_w = (physical_w as f64 / scale).round() as u32;
        let logical_h = (physical_h as f64 / scale).round() as u32;
        let scale_str = format_scale(scale);
        let [add_mode, set_mode] = config
            .output_commands("Virtual-0")
            .map(|args| args.join(" "));
        let config_home = prepare_config_home()?;

        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let socket_name = format!("pane-isolated-{}-{seq}", std::process::id());
        let socket_path = runtime_dir.join(&socket_name);
        cleanup_runtime_files(&runtime_dir, &socket_name);

        // Inner session script executed by `kwin_wayland --exit-with-session <script>`.
        // KWin automatically exports BOTH `WAYLAND_DISPLAY=<sock>` AND XWayland's `DISPLAY` +
        // `XAUTHORITY` into this script once the Wayland/XWayland sockets are ready.
        let session_script_path = runtime_dir.join(format!("{socket_name}.sh"));
        let shell_block = if config.launch_desktop_shell {
            r#"
if command -v plasmashell >/dev/null 2>&1; then
    plasmashell --no-respawn >/dev/null 2>&1 &
    SHELL_PID=$!
    sleep 0.5
    if ! kill -0 "$SHELL_PID" 2>/dev/null; then
        if command -v konsole >/dev/null 2>&1; then
            konsole >/dev/null 2>&1 &
            SHELL_PID=$!
        fi
    fi
    wait "$SHELL_PID" || true
elif command -v konsole >/dev/null 2>&1; then
    exec konsole >/dev/null 2>&1
else
    exec sleep infinity
fi
"#
        } else {
            "exec sleep infinity\n"
        };

        let inner_script = format!(
            r#"#!/bin/sh
# Update ONLY the isolated dbus-daemon activation env (NEVER pass --systemd!)
if command -v dbus-update-activation-environment >/dev/null 2>&1; then
    dbus-update-activation-environment \
        WAYLAND_DISPLAY DISPLAY XAUTHORITY \
        QT_QPA_PLATFORM XDG_CURRENT_DESKTOP XDG_CONFIG_HOME KDE_SESSION_VERSION \
        GDK_BACKEND MOZ_ENABLE_WAYLAND KDE_APPLICATIONS_AS_SCOPE >/dev/null 2>&1 || true
fi
kscreen-doctor {add_mode} >/dev/null 2>&1 || true
kscreen-doctor {set_mode} >/dev/null 2>&1 || true
{shell_block}"#
        );

        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o700)
                .open(&session_script_path)
                .with_context(|| {
                    format!(
                        "create isolated session launcher script {}",
                        session_script_path.display()
                    )
                })?;
            f.write_all(inner_script.as_bytes())?;
            f.sync_all()?;
        }

        // Outer wrapper executed inside `dbus-run-session`:
        // 1. Pre-seed `WAYLAND_DISPLAY=<sock>` into the isolated `dbus-daemon` BEFORE launching
        //    `kwin_wayland` so D-Bus-activated services (`xdg-desktop-portal-kde`, `ksecretd`,
        //    `org.kde.ActivityManager`) spawned during KWin startup connect straight to our
        //    isolated Wayland socket instead of failing with `Failed to create wl_display`!
        // 2. Unset WAYLAND_DISPLAY/DISPLAY/XAUTHORITY only for `kwin_wayland` itself so it runs
        //    purely on `--virtual` and starts its own XWayland cleanly.
        let session_script_str = session_script_path.to_string_lossy();
        let input_method_arg = config
            .input_method
            .as_ref()
            .map_or_else(String::new, |bin| {
                format!(
                    r#"--inputmethod "'{}' --socket '{}'""#,
                    bin.display(),
                    separate_socket_path(&socket_name).display()
                )
            });
        let outer_script = format!(
            r#"
set -e
if command -v dbus-update-activation-environment >/dev/null 2>&1; then
    WAYLAND_DISPLAY="{socket_name}" dbus-update-activation-environment \
        WAYLAND_DISPLAY QT_QPA_PLATFORM XDG_CURRENT_DESKTOP XDG_CONFIG_HOME KDE_SESSION_VERSION \
        GDK_BACKEND MOZ_ENABLE_WAYLAND KDE_APPLICATIONS_AS_SCOPE >/dev/null 2>&1 || true
fi
exec env -u WAYLAND_DISPLAY -u DISPLAY -u XAUTHORITY \
    kwin_wayland --virtual --no-lockscreen --xwayland \
        --width {logical_w} --height {logical_h} --scale {scale_str} \
        --socket "{socket_name}" {input_method_arg} \
        --exit-with-session "{session_script_str}"
"#
        );

        let mut cmd = Command::new("dbus-run-session");
        cmd.arg("--")
            .arg("sh")
            .arg("-c")
            .arg(&outer_script)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_CONFIG_DIRS", prepare_policy(&config_home)?)
            .env("KWIN_WAYLAND_NO_PERMISSION_CHECKS", "1")
            .env("KDE_APPLICATIONS_AS_SCOPE", "0")
            .env("KDE_SESSION_VERSION", "6")
            .env("XDG_CURRENT_DESKTOP", "KDE")
            .env("QT_QPA_PLATFORM", "wayland")
            .env("GDK_BACKEND", "wayland,x11")
            .env("MOZ_ENABLE_WAYLAND", "1")
            // Strip host session & systemd unit vars so apps launched inside isolated
            // plasmashell never escape into host `systemd --user` scopes on HDMI-A-3.
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("XAUTHORITY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("SYSTEMD_EXEC_PID")
            .env_remove("INVOCATION_ID")
            .env_remove("MANAGERPID")
            .env_remove("JOURNAL_STREAM")
            .env_remove("NOTIFY_SOCKET")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        // Start in its own session / process group so teardown kills every nested descendant cleanly.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = cmd
            .spawn()
            .context("spawn isolated dbus-run-session + kwin_wayland --virtual")?;
        let pgid = child.id() as libc::pid_t;

        // Wait up to 5 seconds for the isolated Wayland socket to appear
        let socket_deadline = Instant::now() + Duration::from_secs(5);
        while !socket_path.exists() {
            if let Some(status) = child.try_wait()? {
                cleanup_runtime_files(&runtime_dir, &socket_name);
                bail!("isolated kwin_wayland exited prematurely ({status})");
            }
            if Instant::now() >= socket_deadline {
                terminate_process_group(pgid, &mut child);
                cleanup_runtime_files(&runtime_dir, &socket_name);
                bail!(
                    "timed out waiting for isolated kwin_wayland socket {}",
                    socket_path.display()
                );
            }
            thread::sleep(Duration::from_millis(25));
        }

        let mut session = Self {
            socket_name,
            runtime_dir,
            logical_width: logical_w,
            logical_height: logical_h,
            physical_width: physical_w,
            physical_height: physical_h,
            child: Some(child),
            pgid,
        };
        session.wait_for_output(&config, Duration::from_millis(2500));
        info!(
            socket = %session.socket_name,
            pgid,
            logical = %format!("{}x{}", session.logical_width, session.logical_height),
            physical = %format!("{}x{}", session.physical_width, session.physical_height),
            scale = %scale_str,
            shell = config.launch_desktop_shell,
            "Isolated kwin_wayland --virtual desktop session started"
        );

        Ok(session)
    }

    /// Records the size KWin actually applied, waiting up to `timeout` for the requested one.
    fn wait_for_output(&mut self, config: &IsolatedKwinConfig, timeout: Duration) -> bool {
        let (w, h, _) = config.mode();
        let logical_w = (w as f64 / config.scale()).round() as u32;
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(probe) = probe_wayland_screencast_on_socket(Some(&self.socket_name))
                && let Some(out) = probe.outputs.iter().find(|o| o.name == "Virtual-0")
                && out.width >= 64
                && out.height >= 64
            {
                (self.logical_width, self.logical_height) = out.effective_logical_size();
                self.physical_width = align_even(out.width);
                self.physical_height = align_even(out.height);
                if (self.physical_width, self.physical_height) == (w, h)
                    && self.logical_width.abs_diff(logical_w) <= 4
                {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                warn!(
                    wanted = %format!("{w}x{h}"),
                    got = %format!("{}x{}", self.physical_width, self.physical_height),
                    "Isolated desktop did not reach the requested size"
                );
                return false;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    pub fn is_alive(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Changes resolution, refresh rate and scale while everything keeps running.
    pub fn resize(&mut self, config: &IsolatedKwinConfig) -> Result<()> {
        for args in config.output_commands("Virtual-0") {
            run_kscreen_doctor(&args, Some(&self.socket_name))?;
        }
        let applied = self.wait_for_output(config, Duration::from_secs(2));
        if !applied {
            bail!("KWin did not apply the new size");
        }
        Ok(())
    }

    /// Name of its Wayland socket.
    pub fn name(&self) -> &str {
        &self.socket_name
    }

    pub fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join(&self.socket_name)
    }

    pub fn logical_width(&self) -> u32 {
        self.logical_width
    }

    pub fn logical_height(&self) -> u32 {
        self.logical_height
    }

    pub fn physical_width(&self) -> u32 {
        self.physical_width
    }

    pub fn physical_height(&self) -> u32 {
        self.physical_height
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            debug!(
                socket = %self.socket_name,
                pgid = self.pgid,
                "Stopping isolated kwin_wayland session"
            );
            terminate_process_group(self.pgid, &mut child);
            cleanup_runtime_files(&self.runtime_dir, &self.socket_name);
        }
    }
}

impl Drop for IsolatedKwinSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Runs `kscreen-doctor` against the given desktop, or the main one.
pub(crate) fn run_kscreen_doctor(args: &[String], socket: Option<&str>) -> Result<()> {
    let mut command = Command::new("kscreen-doctor");
    command
        .args(args)
        .env("QT_QPA_PLATFORM", "wayland")
        .env("KSCREEN_BACKEND_INPROCESS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(socket) = socket {
        command
            .env("WAYLAND_DISPLAY", socket)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("DISPLAY");
    }
    let mut doctor = command.spawn().context("run kscreen-doctor")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while doctor.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = doctor.kill();
            let _ = doctor.wait();
            bail!("kscreen-doctor timed out");
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn format_scale(scale: f64) -> String {
    let s = format!("{scale:.2}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "1".to_string()
    } else {
        trimmed.to_string()
    }
}

fn resolve_runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/run/user/{uid}"))
}

fn terminate_process_group(pgid: libc::pid_t, child: &mut Child) {
    if pgid > 0 {
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(_) => break,
        }
    }
    if pgid > 0 {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn cleanup_runtime_files(runtime_dir: &Path, socket_name: &str) {
    let sock = runtime_dir.join(socket_name);
    let lock = runtime_dir.join(format!("{socket_name}.lock"));
    let script = runtime_dir.join(format!("{socket_name}.sh"));
    for p in [sock, lock, script] {
        if let Err(err) = fs::remove_file(&p)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            warn!(path = %p.display(), "Failed removing isolated runtime file: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::parse_hevc_sps_max_num_reorder_pics;
    use crate::pipeline::{VideoEvent, VideoPipeline, VideoPipelineConfig};
    use pane_proto::{DisplayPreference, FrameKind};

    #[test]
    fn format_scale_strips_trailing_zeros() {
        assert_eq!(format_scale(1.0), "1");
        assert_eq!(format_scale(1.5), "1.5");
        assert_eq!(format_scale(1.75), "1.75");
    }

    #[test]
    fn output_args_are_ones_kwin_accepts() {
        let [add, set] = IsolatedKwinConfig {
            width: 1967,
            height: 2101,
            refresh_mhz: 120_000,
            scale_percent: 175,
            ..IsolatedKwinConfig::default()
        }
        .output_commands("Virtual-0");
        assert_eq!(
            add[0],
            "output.Virtual-0.addCustomMode.1960.2102.120000.full"
        );
        assert_eq!(set[0], "output.Virtual-0.mode.1960x2102@120");
        assert_eq!(set[1], "output.Virtual-0.scale.1.75");
    }

    #[test]
    fn config_links_share_apps_but_not_shell_or_browsers() {
        let base = std::env::temp_dir().join(format!("pane-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (real, iso) = (base.join("real"), base.join("iso"));
        fs::create_dir_all(real.join("google-chrome")).unwrap();
        fs::create_dir_all(real.join("Code")).unwrap();
        fs::write(real.join("plasmarc"), "x").unwrap();
        fs::write(real.join("kdeglobals"), "x").unwrap();
        link_config(&real, &iso).unwrap();
        assert!(iso.join("Code").is_symlink() && iso.join("kdeglobals").is_symlink());
        assert!(!iso.join("google-chrome").exists() && !iso.join("plasmarc").exists());
        fs::remove_dir_all(real.join("Code")).unwrap();
        link_config(&real, &iso).unwrap();
        assert!(
            !iso.join("Code").is_symlink(),
            "dangling links are cleaned up"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    fn display(width: u32, height: u32) -> VideoPipelineConfig {
        VideoPipelineConfig {
            display: DisplayPreference::IsolatedVirtual {
                width,
                height,
                refresh_mhz: 120_000,
                scale_percent: 150,
            },
            ..VideoPipelineConfig::default()
        }
    }

    /// Starts a real nested desktop, streams it, detaches, then reattaches at another size.
    #[test]
    fn live_desktop_survives_reattach_and_resize() {
        if std::env::var_os("XDG_RUNTIME_DIR").is_none()
            || !crate::linux::gpu::default_render_node().exists()
        {
            return;
        }
        let first_key = |rx: &mut tokio::sync::mpsc::UnboundedReceiver<VideoEvent>| {
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                if let Ok(VideoEvent::EncodedFrame { header, bitstream }) = rx.try_recv() {
                    assert_eq!(header.kind, FrameKind::Keyframe);
                    return bitstream;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("no frame from the isolated desktop");
        };

        let (pipeline, mut rx) = VideoPipeline::start(display(960, 1080), None).unwrap();
        let geom = pipeline.geometry();
        assert_eq!((geom.coded_width, geom.coded_height), (960, 1080));
        assert_eq!((geom.logical_width, geom.logical_height), (640, 720));
        assert!(!geom.desktop_resumed);
        let key = first_key(&mut rx);
        assert_eq!(parse_hevc_sps_max_num_reorder_pics(&key).unwrap(), 0);

        let mut kept = pipeline.stop_keep_desktop().expect("desktop is kept");
        let pgid = kept.pgid;
        assert!(kept.is_alive());

        let (pipeline, mut rx) = VideoPipeline::start(display(1200, 900), Some(kept)).unwrap();
        let geom = pipeline.geometry();
        assert!(geom.desktop_resumed);
        assert_eq!((geom.coded_width, geom.coded_height), (1200, 900));
        first_key(&mut rx);

        let mut kept = pipeline.stop_keep_desktop().unwrap();
        assert_eq!(kept.pgid, pgid, "same desktop throughout");
        let socket = kept.socket_path();
        kept.stop();
        assert!(!socket.exists());
        assert!(!kept.is_alive());
    }
}
