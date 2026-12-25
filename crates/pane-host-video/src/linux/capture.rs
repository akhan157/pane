use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, AsRawFd};
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use pane_proto::DamageRect;
use tracing::{debug, info, warn};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};

/// Generated Wayland client bindings for `zkde_screencast_unstable_v1` (v6).
pub mod zkde_screencast_protocol {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("../../protocols/zkde-screencast-unstable-v1.xml");
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../../protocols/zkde-screencast-unstable-v1.xml");
}

/// Generated Wayland client bindings for `xdg_output_unstable_v1` (v3).
pub mod xdg_output_protocol {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("../../protocols/xdg-output-unstable-v1.xml");
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../../protocols/xdg-output-unstable-v1.xml");
}

/// Generated Wayland client bindings for `kde_output_order_v1`.
pub mod output_order_protocol {
    use wayland_client;

    pub mod __interfaces {
        wayland_scanner::generate_interfaces!("../../protocols/kde-output-order-v1.xml");
    }

    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../../protocols/kde-output-order-v1.xml");
}

use super::isolated::{IsolatedKwinConfig, run_kscreen_doctor};
use crate::frame::{
    CapturedCursor, CapturedCursorBitmap, CapturedFrame, CapturedPixels, OutputLayout, PixelFormat,
    ScreenInfo, align_even,
};
use output_order_protocol::kde_output_order_v1;
use xdg_output_protocol::{zxdg_output_manager_v1, zxdg_output_v1};
use zkde_screencast_protocol::{
    zkde_screencast_stream_unstable_v1 as pw_stream_proto,
    zkde_screencast_unstable_v1 as screencast_proto,
};

pub const PW_MAX_PLANES: usize = 4;
pub const PW_MAX_DAMAGE: usize = 64;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawBufferKind {
    None = 0,
    DmaBuf = 1,
    CpuPtr = 2,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct PanePwRect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct PanePwPlane {
    fd: c_int,
    offset: u32,
    stride: u32,
    size: u32,
    cpu_data: *const u8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct PanePwCursorInfo {
    valid: bool,
    id: u32,
    x: i32,
    y: i32,
    hotspot_x: i32,
    hotspot_y: i32,
    has_bitmap: bool,
    visible: bool,
    bitmap_format: PixelFormat,
    bitmap_width: u32,
    bitmap_height: u32,
    bitmap_stride: i32,
    bitmap_data: *const u8,
    bitmap_data_size: u32,
}

#[repr(C)]
struct PanePwFrame {
    capture_us: u64,
    pts_ns: u64,
    seq: u64,
    width: u32,
    height: u32,
    format: PixelFormat,
    drm_modifier: u64,
    buffer_kind: RawBufferKind,
    has_video_data: bool,
    num_planes: u32,
    planes: [PanePwPlane; PW_MAX_PLANES],
    has_damage_meta: bool,
    num_damage: u32,
    damage: [PanePwRect; PW_MAX_DAMAGE],
    cursor: PanePwCursorInfo,
}

enum PanePwStreamOpaque {}

type PanePwFrameCallback = extern "C" fn(user_data: *mut c_void, frame: *const PanePwFrame);
type PanePwStateCallback =
    extern "C" fn(user_data: *mut c_void, state_code: c_int, error_msg: *const c_char);

unsafe extern "C" {
    fn pane_pw_stream_start(
        target_object: *const c_char,
        target_width: u32,
        target_height: u32,
        lock_size: bool,
        max_fps: u32,
        modifiers: *const u64,
        num_modifiers: u32,
        on_frame: PanePwFrameCallback,
        on_state: PanePwStateCallback,
        user_data: *mut c_void,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut PanePwStreamOpaque;

    fn pane_pw_stream_stop(stream: *mut PanePwStreamOpaque);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    pub global_name: u32,
    pub name: String,
    pub description: String,
    /// Size of its picture, after rotation.
    pub width: u32,
    pub height: u32,
    /// Turned by 90 or 270 degrees.
    pub turned: bool,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub refresh_mhz: u32,
    pub scale: i32,
}

impl OutputInfo {
    /// Returns the best-known logical width/height (preferring `zxdg_output_v1` over `wl_output`).
    pub fn effective_logical_size(&self) -> (u32, u32) {
        if self.logical_width > 0 && self.logical_height > 0 {
            (self.logical_width, self.logical_height)
        } else {
            let s = self.scale.max(1) as u32;
            ((self.width / s).max(1), (self.height / s).max(1))
        }
    }

    /// The compositor reports modes as the monitor has them, before rotation.
    fn set_mode(&mut self, width: u32, height: u32) {
        (self.width, self.height) = if self.turned {
            (height, width)
        } else {
            (width, height)
        };
    }

    fn set_turned(&mut self, turned: bool) {
        if self.turned != turned {
            self.turned = turned;
            std::mem::swap(&mut self.width, &mut self.height);
        }
    }

    fn matches_name(&self, target: &str) -> bool {
        self.name == target || self.name == format!("Virtual-{target}")
    }
}

/// Computes the captured output's logical rect and combined multi-monitor desktop bounding box
/// from Wayland `zxdg_output_v1` / `wl_output` metadata.
pub fn compute_output_layout(
    outputs: &[OutputInfo],
    target_name: &str,
    fallback_w: u32,
    fallback_h: u32,
) -> OutputLayout {
    let valid: Vec<(&OutputInfo, u32, u32)> = outputs
        .iter()
        .filter_map(|o| {
            let (lw, lh) = o.effective_logical_size();
            if o.width == 0 && o.logical_width == 0 {
                None
            } else {
                Some((o, lw, lh))
            }
        })
        .collect();

    if valid.is_empty() {
        return OutputLayout::single(fallback_w, fallback_h);
    }

    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;

    for (o, lw, lh) in &valid {
        let x0 = o.logical_x as i64;
        let y0 = o.logical_y as i64;
        let x1 = x0 + (*lw as i64);
        let y1 = y0 + (*lh as i64);
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    }

    let target = valid
        .iter()
        .find(|(o, _, _)| o.matches_name(target_name))
        .copied();

    match target {
        Some((o, lw, lh)) => OutputLayout {
            output_x: o.logical_x,
            output_y: o.logical_y,
            output_w: lw.max(1),
            output_h: lh.max(1),
            desktop_min_x: min_x as i32,
            desktop_min_y: min_y as i32,
            desktop_w: (max_x - min_x).max(1) as u32,
            desktop_h: (max_y - min_y).max(1) as u32,
        },
        None => {
            if valid.len() == 1 {
                let (o, lw, lh) = valid[0];
                OutputLayout {
                    output_x: o.logical_x,
                    output_y: o.logical_y,
                    output_w: lw.max(1),
                    output_h: lh.max(1),
                    desktop_min_x: o.logical_x,
                    desktop_min_y: o.logical_y,
                    desktop_w: lw.max(1),
                    desktop_h: lh.max(1),
                }
            } else {
                OutputLayout::single(fallback_w, fallback_h)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct WaylandScreencastProbe {
    pub screencast_version: u32,
    pub outputs: Vec<OutputInfo>,
}

/// Capture target for KDE Wayland `zkde_screencast_unstable_v1`.
#[derive(Debug, Clone)]
pub enum ScreencastSource {
    /// Creates a dedicated 1:1 virtual KWin output with `pointer=metadata`.
    VirtualOutput {
        name: String,
        description: String,
        size: IsolatedKwinConfig,
    },
    /// Mirrors an existing physical `wl_output` (e.g. `HDMI-A-3`) with `pointer=metadata`.
    MirrorOutput { output_name: Option<String> },
}

/// A frame in GPU memory, as PipeWire hands it over.
#[derive(Debug, Clone, Copy)]
pub struct GpuImage<'a> {
    pub drm_modifier: u64,
    pub planes: &'a [DmaBufPlaneRef],
}

/// Borrowed plane descriptor valid for the duration of the PipeWire `process` callback.
#[derive(Debug, Clone, Copy)]
pub struct DmaBufPlaneRef {
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
    pub size: u32,
}

fn connect_wayland(wayland_socket: Option<&str>) -> Result<Connection> {
    if let Some(sock) = wayland_socket {
        let path = if sock.starts_with('/') {
            PathBuf::from(sock)
        } else {
            let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    let uid = unsafe { libc::geteuid() };
                    PathBuf::from(format!("/run/user/{uid}"))
                });
            runtime_dir.join(sock)
        };
        let stream = UnixStream::connect(&path)
            .with_context(|| format!("connect to Wayland socket {}", path.display()))?;
        Connection::from_socket(stream)
            .with_context(|| format!("initialize Wayland connection on {}", path.display()))
    } else {
        Connection::connect_to_env().context("connect to WAYLAND_DISPLAY")
    }
}

/// Probes the live Wayland compositor for `zkde_screencast_unstable_v1` and `wl_output`s
/// (including logical geometry via `zxdg_output_manager_v1`).
pub fn probe_wayland_screencast() -> Result<WaylandScreencastProbe> {
    probe_wayland_screencast_on_socket(None)
}

/// Probes a specific Wayland socket (or `WAYLAND_DISPLAY` when `None`) for screencast & outputs.
pub fn probe_wayland_screencast_on_socket(
    wayland_socket: Option<&str>,
) -> Result<WaylandScreencastProbe> {
    let conn = connect_wayland(wayland_socket)?;
    let mut eq = conn.new_event_queue();
    let qh = eq.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = DiscoveryState::default();
    eq.roundtrip(&mut state)
        .context("Wayland registry roundtrip")?;
    state.ensure_xdg_outputs(&qh);
    // Second roundtrip receives wl_output + zxdg_output_v1 metadata events
    eq.roundtrip(&mut state)
        .context("Wayland wl_output + zxdg_output metadata roundtrip")?;
    state.sort_outputs();

    let screencast_version = state
        .screencast_global
        .map(|(_, v)| v)
        .ok_or_else(|| anyhow!("zkde_screencast_unstable_v1 not advertised by compositor"))?;

    let outputs = state
        .outputs
        .into_iter()
        .map(|o| o.info)
        .collect::<Vec<_>>();

    Ok(WaylandScreencastProbe {
        screencast_version,
        outputs,
    })
}

struct BoundOutput {
    proxy: wl_output::WlOutput,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    info: OutputInfo,
}

#[derive(Default)]
struct DiscoveryState {
    screencast_global: Option<(u32, u32)>,
    xdg_output_manager: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<BoundOutput>,
    /// Names of the outputs, the main one first.
    output_order: Vec<String>,
    pipewire_serial: Option<u64>,
    pipewire_node_id: Option<u32>,
    stream_failed: Option<String>,
    stream_closed: bool,
}

impl DiscoveryState {
    fn ensure_xdg_outputs(&mut self, qh: &QueueHandle<Self>) {
        let Some(mgr) = self.xdg_output_manager.as_ref() else {
            return;
        };
        for out in &mut self.outputs {
            if out.xdg.is_none() {
                let xdg = mgr.get_xdg_output(&out.proxy, qh, out.info.global_name);
                out.xdg = Some(xdg);
            }
        }
    }

    fn output_name(&self, target: &str) -> Option<String> {
        self.outputs
            .iter()
            .find(|o| o.info.matches_name(target))
            .map(|o| o.info.name.clone())
    }

    /// Puts the main output first.
    fn sort_outputs(&mut self) {
        let order = &self.output_order;
        self.outputs.sort_by_key(|o| {
            order
                .iter()
                .position(|name| *name == o.info.name)
                .unwrap_or(usize::MAX)
        });
    }

    fn output_mut_by_global(&mut self, global_name: u32) -> Option<&mut BoundOutput> {
        self.outputs
            .iter_mut()
            .find(|o| o.info.global_name == global_name)
    }

    fn output_infos(&self) -> Vec<OutputInfo> {
        self.outputs.iter().map(|o| o.info.clone()).collect()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for DiscoveryState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == "zkde_screencast_unstable_v1" {
                    state.screencast_global = Some((name, version));
                } else if interface == "zxdg_output_manager_v1" {
                    let bind_ver = version.min(3);
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                        name,
                        bind_ver,
                        qh,
                        (),
                    );
                    state.xdg_output_manager = Some(mgr);
                    state.ensure_xdg_outputs(qh);
                } else if interface == "kde_output_order_v1" {
                    registry.bind::<kde_output_order_v1::KdeOutputOrderV1, _, _>(name, 1, qh, ());
                } else if interface == "wl_output" {
                    let bind_ver = version.min(4);
                    let proxy =
                        registry.bind::<wl_output::WlOutput, _, _>(name, bind_ver, qh, name);
                    let xdg = state
                        .xdg_output_manager
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&proxy, qh, name));
                    state.outputs.push(BoundOutput {
                        proxy,
                        xdg,
                        info: OutputInfo {
                            global_name: name,
                            name: format!("output-{name}"),
                            description: String::new(),
                            width: 0,
                            height: 0,
                            turned: false,
                            logical_x: 0,
                            logical_y: 0,
                            logical_width: 0,
                            logical_height: 0,
                            refresh_mhz: 60_000,
                            scale: 1,
                        },
                    });
                }
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.retain(|o| o.info.global_name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<kde_output_order_v1::KdeOutputOrderV1, ()> for DiscoveryState {
    fn event(
        state: &mut Self,
        _: &kde_output_order_v1::KdeOutputOrderV1,
        event: kde_output_order_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let kde_output_order_v1::Event::Output { output_name } = event {
            state.output_order.push(output_name);
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for DiscoveryState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.output_mut_by_global(*global_name) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                use wl_output::Transform as T;
                entry.info.set_turned(matches!(
                    transform,
                    WEnum::Value(T::_90 | T::_270 | T::Flipped90 | T::Flipped270)
                ));
                if entry.info.logical_width == 0 {
                    entry.info.logical_x = x;
                    entry.info.logical_y = y;
                }
            }
            wl_output::Event::Name { name } => entry.info.name = name,
            wl_output::Event::Description { description } => entry.info.description = description,
            wl_output::Event::Scale { factor } => entry.info.scale = factor,
            wl_output::Event::Mode {
                flags,
                width,
                height,
                refresh,
            } => {
                let is_current = matches!(
                    flags,
                    WEnum::Value(f) if f.contains(wl_output::Mode::Current)
                );
                if is_current || entry.info.width == 0 {
                    entry
                        .info
                        .set_mode(width.max(0) as u32, height.max(0) as u32);
                    if refresh > 0 {
                        entry.info.refresh_mhz = refresh as u32;
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for DiscoveryState {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for DiscoveryState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global_name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.output_mut_by_global(*global_name) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                entry.info.logical_x = x;
                entry.info.logical_y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                entry.info.logical_width = width.max(0) as u32;
                entry.info.logical_height = height.max(0) as u32;
            }
            zxdg_output_v1::Event::Name { name } => {
                if entry.info.name.starts_with("output-") || entry.info.name.is_empty() {
                    entry.info.name = name;
                }
            }
            zxdg_output_v1::Event::Description { description } => {
                if entry.info.description.is_empty() {
                    entry.info.description = description;
                }
            }
            zxdg_output_v1::Event::Done => {}
        }
    }
}

impl Dispatch<screencast_proto::ZkdeScreencastUnstableV1, ()> for DiscoveryState {
    fn event(
        _: &mut Self,
        _: &screencast_proto::ZkdeScreencastUnstableV1,
        _: screencast_proto::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<pw_stream_proto::ZkdeScreencastStreamUnstableV1, ()> for DiscoveryState {
    fn event(
        state: &mut Self,
        _: &pw_stream_proto::ZkdeScreencastStreamUnstableV1,
        event: pw_stream_proto::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            pw_stream_proto::Event::Serial {
                object_serial_hi,
                object_serial_low,
            } => {
                let serial = ((object_serial_hi as u64) << 32) | (object_serial_low as u64);
                debug!(serial, "zkde_screencast_stream serial received");
                state.pipewire_serial = Some(serial);
            }
            pw_stream_proto::Event::Created { node } => {
                debug!(node, "zkde_screencast_stream created received");
                state.pipewire_node_id = Some(node);
            }
            pw_stream_proto::Event::Failed { error } => {
                warn!(%error, "zkde_screencast_stream failed");
                state.stream_failed = Some(error);
            }
            pw_stream_proto::Event::Closed => {
                info!("zkde_screencast_stream closed by compositor");
                state.stream_closed = true;
            }
        }
    }
}

struct CallbackBox {
    on_frame: Box<dyn FnMut(&CapturedFrame<'_>) + Send>,
}

extern "C" fn pw_frame_trampoline(user_data: *mut c_void, raw_ptr: *const PanePwFrame) {
    if user_data.is_null() || raw_ptr.is_null() {
        return;
    }
    let cb = unsafe { &mut *(user_data as *mut CallbackBox) };
    let raw = unsafe { &*raw_ptr };

    let mut dmabuf_planes = [DmaBufPlaneRef {
        fd: -1,
        offset: 0,
        stride: 0,
        size: 0,
    }; PW_MAX_PLANES];

    let pixels = if !raw.has_video_data || raw.num_planes == 0 {
        CapturedPixels::None
    } else {
        match raw.buffer_kind {
            RawBufferKind::DmaBuf => {
                let n = (raw.num_planes as usize).min(PW_MAX_PLANES);
                for (i, dst) in dmabuf_planes.iter_mut().take(n).enumerate() {
                    *dst = DmaBufPlaneRef {
                        fd: raw.planes[i].fd,
                        offset: raw.planes[i].offset,
                        stride: raw.planes[i].stride,
                        size: raw.planes[i].size,
                    };
                }
                CapturedPixels::Gpu(GpuImage {
                    drm_modifier: raw.drm_modifier,
                    planes: &dmabuf_planes[..n],
                })
            }
            RawBufferKind::CpuPtr => {
                let p0 = raw.planes[0];
                if p0.cpu_data.is_null() || p0.size == 0 {
                    CapturedPixels::None
                } else {
                    let slice =
                        unsafe { std::slice::from_raw_parts(p0.cpu_data, p0.size as usize) };
                    CapturedPixels::Cpu {
                        data: slice,
                        stride: p0.stride,
                    }
                }
            }
            RawBufferKind::None => CapturedPixels::None,
        }
    };

    let n_dmg = (raw.num_damage as usize).min(PW_MAX_DAMAGE);
    let mut damage = Vec::with_capacity(n_dmg);
    for rect in raw.damage.iter().take(n_dmg) {
        if rect.width == 0 || rect.height == 0 {
            continue;
        }
        let x = rect.x.max(0).min(u16::MAX as i32) as u16;
        let y = rect.y.max(0).min(u16::MAX as i32) as u16;
        let width = rect.width.min(u16::MAX as u32) as u16;
        let height = rect.height.min(u16::MAX as u32) as u16;
        damage.push(DamageRect {
            x,
            y,
            width,
            height,
        });
    }

    let cursor = if raw.cursor.valid {
        let bitmap = if raw.cursor.has_bitmap
            && !raw.cursor.bitmap_data.is_null()
            && raw.cursor.bitmap_data_size > 0
            && raw.cursor.bitmap_width > 0
            && raw.cursor.bitmap_height > 0
            && raw.cursor.bitmap_stride > 0
        {
            let slice = unsafe {
                std::slice::from_raw_parts(
                    raw.cursor.bitmap_data,
                    raw.cursor.bitmap_data_size as usize,
                )
            };
            Some(CapturedCursorBitmap {
                format: raw.cursor.bitmap_format,
                width: raw.cursor.bitmap_width.min(u16::MAX as u32) as u16,
                height: raw.cursor.bitmap_height.min(u16::MAX as u32) as u16,
                stride: raw.cursor.bitmap_stride as usize,
                pixels: slice,
            })
        } else {
            None
        };

        Some(CapturedCursor {
            id: raw.cursor.id,
            x: raw.cursor.x,
            y: raw.cursor.y,
            hotspot_x: raw.cursor.hotspot_x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            hotspot_y: raw.cursor.hotspot_y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            visible: raw.cursor.visible,
            bitmap,
        })
    } else {
        None
    };

    let frame = CapturedFrame {
        capture_us: raw.capture_us,
        pts_ns: raw.pts_ns,
        seq: raw.seq,
        width: raw.width,
        height: raw.height,
        format: raw.format,
        pixels,
        has_damage_meta: raw.has_damage_meta,
        damage,
        cursor,
    };

    // Unwinding into C would take the whole daemon down, and separate desktops with it.
    let call = std::panic::AssertUnwindSafe(|| (cb.on_frame)(&frame));
    if std::panic::catch_unwind(call).is_err() {
        warn!("A captured frame was lost to an internal error");
    }
}

extern "C" fn pw_state_trampoline(
    _user_data: *mut c_void,
    state_code: c_int,
    error_msg: *const c_char,
) {
    if !error_msg.is_null() {
        let msg = unsafe { CStr::from_ptr(error_msg) }.to_string_lossy();
        warn!(state_code, %msg, "PipeWire capture stream state error");
    } else {
        debug!(state_code, "PipeWire capture stream state changed");
    }
}

/// Live KDE Wayland screencast + PipeWire 1.6 capture session.
///
/// Dropping this struct cleanly disconnects the PipeWire stream AND closes the Wayland
/// `zkde_screencast_stream_unstable_v1` handle so KWin immediately tears down any virtual output.
pub struct ScreencastCapture {
    info: ScreenInfo,
    pw_stream: *mut PanePwStreamOpaque,
    cb_box: *mut CallbackBox,
    stop_tx: Option<UnixStream>,
    wl_thread: Option<JoinHandle<()>>,
}

unsafe impl Send for ScreencastCapture {}

/// Whether the desktop offers its screen to this program.
pub fn is_offered() -> Result<bool> {
    let conn = connect_wayland(None)?;
    let mut eq = conn.new_event_queue::<DiscoveryState>();
    conn.display().get_registry(&eq.handle(), ());
    let mut state = DiscoveryState::default();
    eq.roundtrip(&mut state)?;
    Ok(state.screencast_global.is_some())
}

impl ScreencastCapture {
    /// `on_ended` runs once if the compositor ends the stream; not when `stop` is called.
    pub fn start_on_socket<F, E>(
        wayland_socket: Option<&str>,
        source: ScreencastSource,
        on_frame: F,
        on_ended: E,
    ) -> Result<Self>
    where
        F: FnMut(&CapturedFrame<'_>) + Send + 'static,
        E: FnOnce() + Send + 'static,
    {
        let conn = connect_wayland(wayland_socket)?;
        let mut eq = conn.new_event_queue::<DiscoveryState>();
        let qh = eq.handle();
        let registry = conn.display().get_registry(&qh, ());

        let mut state = DiscoveryState::default();
        eq.roundtrip(&mut state)
            .context("Wayland initial registry roundtrip")?;
        state.ensure_xdg_outputs(&qh);
        eq.roundtrip(&mut state)
            .context("Wayland wl_output + zxdg_output discovery roundtrip")?;
        state.sort_outputs();

        let (sc_name, sc_ver) = state
            .screencast_global
            .ok_or_else(|| anyhow!("compositor does not expose zkde_screencast_unstable_v1"))?;
        let bind_ver = sc_ver.min(6);
        let screencast = registry.bind::<screencast_proto::ZkdeScreencastUnstableV1, _, _>(
            sc_name,
            bind_ver,
            &qh,
            (),
        );

        let pointer_mode = screencast_proto::Pointer::Metadata as u32;
        let is_virtual = matches!(source, ScreencastSource::VirtualOutput { .. });

        let mut wanted_size = None;
        let (
            stream_proxy,
            mut logical_w,
            mut logical_h,
            mut phys_w,
            mut phys_h,
            mut refresh_mhz,
            out_name,
        ) = match source {
            ScreencastSource::VirtualOutput {
                name,
                description,
                size,
            } => {
                if bind_ver < 2 {
                    bail!("zkde_screencast_unstable_v1 v{bind_ver} lacks stream_virtual_output");
                }
                let scale = size.scale();
                let lw = ((size.width as f64) / scale).round().max(320.0) as u32;
                let lh = ((size.height as f64) / scale).round().max(320.0) as u32;
                let pw = align_even(((lw as f64) * scale).round() as u32).max(64);
                let ph = align_even(((lh as f64) * scale).round() as u32).max(64);
                wanted_size = Some(size);

                let stream = if bind_ver >= 4 {
                    screencast.stream_virtual_output_with_description(
                        name.clone(),
                        description,
                        lw as i32,
                        lh as i32,
                        scale,
                        pointer_mode,
                        &qh,
                        (),
                    )
                } else {
                    screencast.stream_virtual_output(
                        name.clone(),
                        lw as i32,
                        lh as i32,
                        scale,
                        pointer_mode,
                        &qh,
                        (),
                    )
                };
                (stream, lw, lh, pw, ph, 60_000, name)
            }
            ScreencastSource::MirrorOutput { output_name } => {
                // The wanted monitor may have been unplugged since.
                let chosen = output_name
                    .and_then(|name| state.outputs.iter().find(|o| o.info.matches_name(&name)))
                    .or(state.outputs.first())
                    .ok_or_else(|| anyhow!("no wl_output available to mirror"))?;

                let stream = screencast.stream_output(&chosen.proxy, pointer_mode, &qh, ());
                let pw = align_even(chosen.info.width.max(64));
                let ph = align_even(chosen.info.height.max(64));
                let (lw, lh) = chosen.info.effective_logical_size();
                (
                    stream,
                    lw.max(64),
                    lh.max(64),
                    pw,
                    ph,
                    chosen.info.refresh_mhz,
                    chosen.info.name.clone(),
                )
            }
        };

        conn.flush().context("flush Wayland screencast request")?;

        // Wait up to 3 seconds for KWin to respond with PipeWire serial/node or failure
        let deadline = Instant::now() + Duration::from_secs(3);
        while state.pipewire_serial.is_none()
            && state.pipewire_node_id.is_none()
            && state.stream_failed.is_none()
            && !state.stream_closed
        {
            if Instant::now() >= deadline {
                stream_proxy.close();
                screencast.destroy();
                let _ = conn.flush();
                bail!(
                    "timed out waiting for KWin zkde_screencast_stream_unstable_v1 node/serial \
                     (ensure io.github.akhan157.pane.host.desktop grants X-KDE-Wayland-Interfaces=zkde_screencast_unstable_v1)"
                );
            }
            eq.roundtrip(&mut state)
                .context("Wayland screencast negotiation roundtrip")?;
            if state.pipewire_serial.is_none()
                && state.pipewire_node_id.is_none()
                && state.stream_failed.is_none()
            {
                thread::sleep(Duration::from_millis(10));
            }
        }

        if let Some(err) = state.stream_failed {
            stream_proxy.close();
            screencast.destroy();
            let _ = conn.flush();
            bail!("KWin rejected screencast request: {err}");
        }
        if state.stream_closed {
            stream_proxy.close();
            screencast.destroy();
            let _ = conn.flush();
            bail!("KWin closed screencast stream immediately");
        }

        // Refresh Wayland xdg_output layout so newly created VirtualOutput coordinates & total
        // multi-monitor desktop bounding box are captured accurately for /dev/uinput remapping.
        if is_virtual {
            let layout_deadline = Instant::now() + Duration::from_millis(200);
            loop {
                state.ensure_xdg_outputs(&qh);
                let _ = eq.roundtrip(&mut state);
                let found_ready = state.outputs.iter().any(|o| {
                    o.info.matches_name(&out_name) && (o.info.logical_width > 0 || o.info.width > 0)
                });
                if found_ready || Instant::now() >= layout_deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        } else {
            state.ensure_xdg_outputs(&qh);
            let _ = eq.roundtrip(&mut state);
        }
        if let Some(size) = wanted_size {
            // KWin creates the output with one mode at 60 Hz and does not apply the scale.
            let applied = state.output_name(&out_name).is_some_and(|name| {
                let run = |args: Vec<String>| run_kscreen_doctor(&args, wayland_socket);
                size.output_commands(&name)
                    .into_iter()
                    .try_for_each(run)
                    .is_ok()
            });
            let expected = size.mode().0 as f64 / size.scale();
            let deadline = Instant::now() + Duration::from_secs(1);
            while applied && Instant::now() < deadline {
                let _ = eq.roundtrip(&mut state);
                let done = state.outputs.iter().any(|o| {
                    o.info.matches_name(&out_name)
                        && (o.info.logical_width as f64 - expected).abs() < 3.0
                });
                if done {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            if let Some(o) = state
                .outputs
                .iter()
                .find(|o| o.info.matches_name(&out_name))
            {
                (logical_w, logical_h) = o.info.effective_logical_size();
                (phys_w, phys_h) = (
                    align_even(o.info.width.max(64)),
                    align_even(o.info.height.max(64)),
                );
                refresh_mhz = o.info.refresh_mhz;
            }
        }

        let layout = compute_output_layout(&state.output_infos(), &out_name, logical_w, logical_h);

        let target_object = if let Some(serial) = state.pipewire_serial {
            serial.to_string()
        } else if let Some(node_id) = state.pipewire_node_id {
            node_id.to_string()
        } else {
            bail!("KWin did not report PipeWire object serial or node id");
        };

        info!(
            output = %out_name,
            %target_object,
            logical = %format!("{logical_w}x{logical_h}"),
            physical = %format!("{phys_w}x{phys_h}"),
            lock_size = is_virtual,
            output_rect = %format!("{},{} {}x{}", layout.output_x, layout.output_y, layout.output_w, layout.output_h),
            desktop_bounds = %format!("{},{} {}x{}", layout.desktop_min_x, layout.desktop_min_y, layout.desktop_w, layout.desktop_h),
            "KDE Wayland screencast stream negotiated"
        );

        let target_c = CString::new(target_object.as_str())?;
        let cb_box = Box::into_raw(Box::new(CallbackBox {
            on_frame: Box::new(on_frame),
        }));
        let mut err_buf = [0 as c_char; 256];
        let max_fps = (refresh_mhz / 1000).clamp(30, 240);

        // VirtualOutput locks SPA_FORMAT_VIDEO_size to exact physical_w x physical_h so KWin
        // (followsStreamSize=true) never resizes the stream to 1920x1080; MirrorOutput uses
        // the monitor's native resolution as its preferred default size.
        let modifiers = super::gpu::buffer_modifiers();
        let pw_stream = unsafe {
            pane_pw_stream_start(
                target_c.as_ptr(),
                phys_w,
                phys_h,
                is_virtual,
                max_fps,
                modifiers.as_ptr(),
                modifiers.len() as u32,
                pw_frame_trampoline,
                pw_state_trampoline,
                cb_box as *mut c_void,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if pw_stream.is_null() {
            unsafe {
                drop(Box::from_raw(cb_box));
            }
            stream_proxy.close();
            screencast.destroy();
            let _ = conn.flush();
            let msg = unsafe { CStr::from_ptr(err_buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            bail!("failed to start PipeWire capture stream: {msg}");
        }

        // Keep the Wayland connection and screencast object alive until stop/Drop. The thread
        // sleeps until the compositor says something or `stop_tx` is closed.
        let (stop_tx, stop_rx) = UnixStream::pair()?;
        let wl_thread = thread::Builder::new()
            .name("pane-wl-screencast".into())
            .spawn(move || {
                let mut stopped = false;
                while !stopped && !state.stream_closed {
                    if eq.dispatch_pending(&mut state).is_err() || conn.flush().is_err() {
                        break;
                    }
                    let Some(guard) = eq.prepare_read() else {
                        continue;
                    };
                    let mut fds = [
                        libc::pollfd {
                            fd: conn.as_fd().as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: stop_rx.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                    stopped = fds[1].revents != 0;
                    if fds[0].revents != 0 && guard.read().is_err() {
                        break;
                    }
                }
                if !stopped {
                    on_ended();
                }
                // Tear down virtual output / screencast stream cleanly
                if stream_proxy.is_alive() {
                    stream_proxy.close();
                }
                if screencast.is_alive() {
                    screencast.destroy();
                }
                for out in &state.outputs {
                    if let Some(ref xdg) = out.xdg
                        && xdg.is_alive()
                    {
                        xdg.destroy();
                    }
                }
                if let Some(ref mgr) = state.xdg_output_manager
                    && mgr.is_alive()
                {
                    mgr.destroy();
                }
                let _ = conn.flush();
            })
            .context("spawn Wayland screencast keepalive thread")?;

        Ok(Self {
            info: ScreenInfo {
                logical_width: logical_w,
                logical_height: logical_h,
                physical_width: phys_w,
                physical_height: phys_h,
                layout,
                refresh_mhz,
            },
            pw_stream,
            cb_box,
            stop_tx: Some(stop_tx),
            wl_thread: Some(wl_thread),
        })
    }

    pub fn info(&self) -> &ScreenInfo {
        &self.info
    }

    pub fn stop(&mut self) {
        if !self.pw_stream.is_null() {
            unsafe {
                pane_pw_stream_stop(self.pw_stream);
            }
            self.pw_stream = std::ptr::null_mut();
        }
        if !self.cb_box.is_null() {
            unsafe {
                drop(Box::from_raw(self.cb_box));
            }
            self.cb_box = std::ptr::null_mut();
        }
        self.stop_tx = None;
        if let Some(handle) = self.wl_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ScreencastCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn probe_live_kwin_wayland_screencast() {
        // On the live CachyOS KDE Plasma 6.8.4 Wayland desktop, verify zkde_screencast_unstable_v1,
        // wl_output discovery, and zxdg_output_manager_v1 logical geometry succeed cleanly.
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return;
        }
        let probe = probe_wayland_screencast().expect("probe_wayland_screencast");
        assert!(
            probe.screencast_version >= 2,
            "expected zkde_screencast_unstable_v1 >= v2, got v{}",
            probe.screencast_version
        );
        assert!(
            !probe.outputs.is_empty(),
            "expected at least one wl_output on live desktop"
        );
        let first = &probe.outputs[0];
        let (lw, lh) = first.effective_logical_size();
        assert!(
            lw >= 320 && lh >= 240,
            "expected valid logical size, got {lw}x{lh}"
        );
    }

    #[repr(C)]
    struct TestBuffer {
        has_picture: bool,
        id: u32,
        cursor_bitmap: u32,
    }

    unsafe extern "C" {
        fn pane_pw_test_process(
            buffers: *const TestBuffer,
            count: u32,
            on_frame: PanePwFrameCallback,
            user_data: *mut c_void,
        ) -> u32;
    }

    #[derive(Debug, Default, PartialEq)]
    struct Seen {
        /// The buffer whose pixels are shown, and those whose damage came with it.
        picture: Option<(u8, Vec<u16>)>,
        cursor_x: Option<i32>,
        bitmap: Option<u16>,
    }

    /// What arrives when these `(id, has_picture, cursor_bitmap)` buffers are queued at once.
    fn process(buffers: &[(u32, bool, u32)]) -> Seen {
        let raw: Vec<TestBuffer> = buffers
            .iter()
            .map(|&(id, has_picture, cursor_bitmap)| TestBuffer {
                has_picture,
                id,
                cursor_bitmap,
            })
            .collect();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let out = seen.clone();
        let mut cb = CallbackBox {
            on_frame: Box::new(move |f| {
                let mut seen = out.lock().unwrap();
                if let CapturedPixels::Cpu { data, .. } = f.pixels {
                    assert!(seen.picture.is_none(), "one picture per round");
                    let mut damage: Vec<u16> = f.damage.iter().map(|d| d.x).collect();
                    damage.sort();
                    seen.picture = Some((data[0], damage));
                }
                if let Some(c) = f.cursor {
                    seen.cursor_x = Some(c.x);
                    seen.bitmap = c.bitmap.map(|b| b.width).or(seen.bitmap);
                }
            }),
        };
        let returned = unsafe {
            pane_pw_test_process(
                raw.as_ptr(),
                raw.len() as u32,
                pw_frame_trampoline,
                &mut cb as *mut CallbackBox as *mut c_void,
            )
        };
        assert_eq!(returned as usize, buffers.len(), "every buffer goes back");
        drop(cb);
        Arc::try_unwrap(seen).unwrap().into_inner().unwrap()
    }

    #[test]
    fn a_pointer_update_does_not_hide_the_picture_before_it() {
        // (queued buffers, picture and its damage, pointer position, pointer shape)
        type Case<'a> = (
            &'a [(u32, bool, u32)],
            Option<(u8, Vec<u16>)>,
            i32,
            Option<u16>,
        );
        let cases: [Case; 6] = [
            (&[(1, true, 0)], Some((1, vec![1])), 1, None),
            (&[(1, false, 3)], None, 1, Some(3)),
            (&[(1, true, 0), (2, false, 0)], Some((1, vec![1])), 2, None),
            (
                &[(1, true, 3), (2, false, 0)],
                Some((1, vec![1])),
                2,
                Some(3),
            ),
            (
                &[(1, true, 3), (2, false, 4), (3, false, 0)],
                Some((1, vec![1])),
                3,
                Some(4),
            ),
            (
                &[(1, true, 3), (2, false, 0), (3, true, 0), (4, false, 0)],
                Some((3, vec![1, 3])),
                4,
                Some(3),
            ),
        ];
        for (buffers, picture, x, bitmap) in cases {
            let want = Seen {
                picture,
                cursor_x: Some(x),
                bitmap,
            };
            assert_eq!(process(buffers), want, "{buffers:?}");
        }
    }

    #[test]
    fn compute_output_layout_multi_monitor_and_virtual_prefix() {
        let outputs = vec![
            OutputInfo {
                global_name: 1,
                name: "HDMI-A-3".into(),
                description: "HKC".into(),
                width: 1920,
                height: 1080,
                turned: false,
                logical_x: 1080,
                logical_y: 380,
                logical_width: 1920,
                logical_height: 1080,
                refresh_mhz: 144_042,
                scale: 1,
            },
            OutputInfo {
                global_name: 2,
                name: "Virtual-Pane-Virtual".into(),
                description: "Pane Phone".into(),
                width: 1968,
                height: 2184,
                turned: false,
                logical_x: 3000,
                logical_y: 380,
                logical_width: 1312,
                logical_height: 1456,
                refresh_mhz: 120_000,
                scale: 2,
            },
        ];

        // Virtual output matches with or without KWin's "Virtual-" prefix
        let virt = compute_output_layout(&outputs, "Pane-Virtual", 1312, 1456);
        assert_eq!(virt.output_x, 3000);
        assert_eq!(virt.output_y, 380);
        assert_eq!(virt.output_w, 1312);
        assert_eq!(virt.output_h, 1456);
        assert_eq!(virt.desktop_min_x, 1080);
        assert_eq!(virt.desktop_min_y, 380);
        assert_eq!(virt.desktop_w, 3232); // 1920 + 1312
        assert_eq!(virt.desktop_h, 1456); // max(1080, 1456)

        // Physical monitor mirror picks HDMI-A-3 within combined bounding box
        let phys = compute_output_layout(&outputs, "HDMI-A-3", 1920, 1080);
        assert_eq!(phys.output_x, 1080);
        assert_eq!(phys.output_y, 380);
        assert_eq!(phys.output_w, 1920);
        assert_eq!(phys.output_h, 1080);
        assert_eq!(phys.desktop_w, 3232);

        // Single-output fallback preserves identity bounds
        let single = compute_output_layout(&outputs[..1], "HDMI-A-3", 1920, 1080);
        assert_eq!(single.output_x, single.desktop_min_x);
        assert_eq!(single.output_y, single.desktop_min_y);
        assert_eq!(single.output_w, single.desktop_w);
        assert_eq!(single.output_h, single.desktop_h);

        // Empty outputs fallback defaults to (0, 0, logical_w, logical_h)
        let empty = compute_output_layout(&[], "Pane-Virtual", 1312, 1456);
        assert_eq!(empty, OutputLayout::single(1312, 1456));
    }

    /// Turns the monitor of a real nested desktop and compares the announced size with the stream.
    #[test]
    fn live_turned_monitor_is_announced_as_it_is_streamed() {
        if std::env::var_os("XDG_RUNTIME_DIR").is_none()
            || !crate::linux::gpu::default_render_node().exists()
        {
            return;
        }
        let mut desktop = crate::linux::IsolatedKwinSession::start(IsolatedKwinConfig {
            width: 1280,
            height: 720,
            scale_percent: 100,
            launch_desktop_shell: false,
            ..IsolatedKwinConfig::default()
        })
        .unwrap();
        let socket = desktop.name().to_owned();
        for (rotation, size) in [("left", (720, 1280)), ("inverted", (1280, 720))] {
            let arg = format!("output.Virtual-0.rotation.{rotation}");
            run_kscreen_doctor(&[arg], Some(&socket)).unwrap();

            let (tx, rx) = std::sync::mpsc::channel();
            let capture = ScreencastCapture::start_on_socket(
                Some(&socket),
                ScreencastSource::MirrorOutput { output_name: None },
                move |f| {
                    let _ = tx.send((f.width, f.height));
                },
                || {},
            )
            .unwrap();
            let streamed = rx.recv_timeout(Duration::from_secs(5)).expect("a frame");
            assert_eq!(streamed, size, "{rotation}: streamed");
            let info = capture.info();
            let announced = (info.physical_width, info.physical_height);
            assert_eq!(announced, size, "{rotation}: announced");
            let listed = &probe_wayland_screencast_on_socket(Some(&socket))
                .unwrap()
                .outputs[0];
            assert_eq!((listed.width, listed.height), size, "{rotation}: listed");
        }
        desktop.stop();
    }
}
