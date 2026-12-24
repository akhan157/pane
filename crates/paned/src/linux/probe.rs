use std::ffi::CStr;
use std::fs::OpenOptions;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use ash::vk;
use pane_host_video::linux::gpu;
use pane_host_video::linux::vaapi::probe_vaapi_encoder;
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};

struct WaylandProbeState {
    globals: Vec<(String, u32)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandProbeState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            interface, version, ..
        } = event
        {
            state.globals.push((interface, version));
        }
    }
}

pub fn run_live_probe() -> Result<()> {
    println!("=== Pane Day-1 Live Host Hardware & KWin Probe ===\n");
    probe_wayland();
    println!();
    probe_vulkan_video()?;
    println!();
    probe_uinput_and_render_nodes();
    println!();
    probe_pipewire_and_network();
    Ok(())
}

fn probe_wayland() {
    println!("[1/4] KDE Wayland Protocols:");
    match Connection::connect_to_env() {
        Ok(conn) => {
            let display = conn.display();
            let mut event_queue = conn.new_event_queue();
            let qh = event_queue.handle();
            let _registry = display.get_registry(&qh, ());
            let mut state = WaylandProbeState {
                globals: Vec::new(),
            };
            if let Err(err) = event_queue.roundtrip(&mut state) {
                println!("  WARN: Wayland roundtrip failed: {err}");
                return;
            }

            let wanted = [
                "zkde_screencast_unstable_v1",
                "kde_output_management_v2",
                "kde_output_device_registry_v2",
                "ext_data_control_manager_v1",
                "zwp_text_input_manager_v3",
                "zwp_text_input_manager_v2",
                "wp_fractional_scale_manager_v1",
                "wp_cursor_shape_manager_v1",
                "zwp_linux_dmabuf_v1",
                "wp_linux_drm_syncobj_manager_v1",
            ];
            for name in wanted {
                if let Some((_, ver)) = state.globals.iter().find(|(iface, _)| iface == name) {
                    println!("  OK   {name} (v{ver})");
                } else {
                    println!("  MISS {name}");
                }
            }
            println!(
                "  (Total Wayland globals advertised: {})",
                state.globals.len()
            );
        }
        Err(err) => {
            println!("  WARN: Could not connect to WAYLAND_DISPLAY: {err}");
        }
    }
}

fn probe_vulkan_video() -> Result<()> {
    println!("[2/4] Vulkan Video Hardware Encode Capabilities:");
    let entry = unsafe { ash::Entry::load().context("load libvulkan.so.1")? };
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"paned-probe")
        .api_version(vk::make_api_version(0, 1, 3, 0));
    let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    let instance = unsafe { entry.create_instance(&create_info, None)? };

    let devices = unsafe { instance.enumerate_physical_devices()? };
    for pdev in devices {
        let props = unsafe { instance.get_physical_device_properties(pdev) };
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let exts = unsafe { instance.enumerate_device_extension_properties(pdev)? };
        let has_ext = |target: &str| {
            exts.iter().any(|e| {
                unsafe { CStr::from_ptr(e.extension_name.as_ptr()) }.to_string_lossy() == target
            })
        };

        let has_encode_queue = has_ext("VK_KHR_video_encode_queue");
        let has_hevc = has_ext("VK_KHR_video_encode_h265");
        let has_h264 = has_ext("VK_KHR_video_encode_h264");
        let has_qmap = has_ext("VK_KHR_video_encode_quantization_map");
        let has_valve_rgb = has_ext("VK_VALVE_video_encode_rgb_conversion");
        let has_dmabuf = has_ext("VK_EXT_external_memory_dma_buf");
        let has_syncfd = has_ext("VK_KHR_external_semaphore_fd");
        let has_intra = has_ext("VK_KHR_video_encode_intra_refresh");

        println!("  GPU: {name}");
        println!(
            "    encode_queue={has_encode_queue} hevc={has_hevc} h264={has_h264} qmap={has_qmap} valve_rgb={has_valve_rgb} intra_refresh={has_intra} dmabuf={has_dmabuf} syncfd={has_syncfd}"
        );

        if has_encode_queue {
            let qfamilies = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
            for (idx, qf) in qfamilies.iter().enumerate() {
                if qf.queue_flags.contains(vk::QueueFlags::VIDEO_ENCODE_KHR) {
                    println!(
                        "    Video Encode Queue Family #{idx}: count={} flags={:?}",
                        qf.queue_count, qf.queue_flags
                    );
                }
            }
        }
    }

    unsafe { instance.destroy_instance(None) };
    Ok(())
}

fn probe_uinput_and_render_nodes() {
    println!("[3/4] /dev/uinput & DRM Render Nodes:");
    match OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
    {
        Ok(_) => println!("  OK   /dev/uinput opened read+write without root"),
        Err(err) => println!("  MISS /dev/uinput open failed: {err}"),
    }
    for node in ["/dev/dri/renderD128", "/dev/dri/renderD129"] {
        let status = if Path::new(node).exists() {
            match OpenOptions::new().read(true).write(true).open(node) {
                Ok(_) => "OK (rw)",
                Err(_) => "EXISTS (no rw)",
            }
        } else {
            "missing"
        };
        println!("  {node}: {status}");
    }
    println!("  Encoder: {}", gpu::describe());
    match probe_vaapi_encoder(&gpu::default_render_node()) {
        Ok(va) => {
            println!(
                "  OK   VA-API ({}, {}): hevc_vaapi={} (roi={}) h264_vaapi={} vpp={}",
                va.render_node.display(),
                va.driver_vendor,
                va.hevc_enc,
                va.hevc_max_roi_regions,
                va.h264_enc,
                va.vpp_supported
            );
        }
        Err(err) => {
            println!("  WARN VA-API probe failed: {err:#}");
        }
    }
}

fn probe_pipewire_and_network() {
    println!("[4/4] PipeWire & Network:");
    let pw = Command::new("pw-cli").arg("info").arg("0").output();
    match pw {
        Ok(out) if out.status.success() => println!("  OK   PipeWire daemon reachable"),
        _ => println!("  MISS PipeWire daemon check failed"),
    }
    for iface in ["enp6s0", "wlan0", "tailscale0"] {
        let mtu_path = format!("/sys/class/net/{iface}/mtu");
        let state_path = format!("/sys/class/net/{iface}/operstate");
        if let (Ok(mtu), Ok(state)) = (
            std::fs::read_to_string(&mtu_path),
            std::fs::read_to_string(&state_path),
        ) {
            let ip_str = pane_transport::detect_iface_ipv4(iface)
                .map(|ip| format!(" ip={ip}"))
                .unwrap_or_default();
            println!(
                "  {iface}: state={} mtu={}{ip_str}",
                state.trim(),
                mtu.trim()
            );
        }
    }
    let (pref_if, pref_ip) =
        pane_transport::detect_preferred_ipv4(pane_transport::DEFAULT_PREFERRED_IFACE);
    println!("  Preferred mDNS/pairing endpoint: {pref_if} ({pref_ip})");
    if let Ok(id_path) = pane_transport::HostIdentity::default_identity_path() {
        let state = if id_path.exists() {
            "persisted"
        } else {
            "will auto-generate on first --serve"
        };
        println!("  Host identity key: {} ({state})", id_path.display());
    }
}
