//! Fullscreen Wayland window showing the scene.

use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use wayland_client::protocol::*;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

use crate::scene::{CODE_H, Kind, Scene, now_us};

#[derive(Default)]
struct App {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    mode: (i32, i32),
    size: (i32, i32),
    configured: bool,
    frame_ready: bool,
    busy: [bool; 4],
}

pub fn run(kind: Kind) -> anyhow::Result<()> {
    let conn = Connection::connect_to_env()?;
    let mut eq = conn.new_event_queue::<App>();
    let qh = eq.handle();
    conn.display().get_registry(&qh, ());
    let mut app = App::default();
    eq.roundtrip(&mut app)?;
    eq.roundtrip(&mut app)?;
    let surface = app.compositor.as_ref().unwrap().create_surface(&qh, ());
    let xs = app.wm.as_ref().unwrap().get_xdg_surface(&surface, &qh, ());
    let top = xs.get_toplevel(&qh, ());
    top.set_fullscreen(None);
    surface.commit();
    while !app.configured {
        eq.blocking_dispatch(&mut app)?;
    }
    // Physical pixels, whatever the scale.
    let (w, h) = (app.mode.0 as usize, app.mode.1 as usize);
    let viewport = app.viewporter.as_ref().unwrap().get_viewport(&surface, &qh, ());
    viewport.set_destination(app.size.0, app.size.1);
    eprintln!("bench app: {w}x{h}, logical {:?}", app.size);

    let bytes = w * h * 4;
    let fd = unsafe { OwnedFd::from_raw_fd(libc::memfd_create(c"bench".as_ptr(), 0)) };
    let file = std::fs::File::from(fd);
    file.set_len(bytes as u64 * 4)?;
    let mut map = unsafe { memmap2::MmapMut::map_mut(&file)? };
    let pool = app.shm.as_ref().unwrap().create_pool(file.as_fd(), bytes as i32 * 4, &qh, ());
    let bufs: Vec<_> = (0..4usize)
        .map(|i| {
            let off = (i * bytes) as i32;
            pool.create_buffer(off, w as i32, h as i32, w as i32 * 4, wl_shm::Format::Xrgb8888, &qh, i)
        })
        .collect();

    let scene = Scene::new(w, h, kind);
    let mut n = 0u32;
    app.frame_ready = true;
    loop {
        while !app.frame_ready {
            eq.blocking_dispatch(&mut app)?;
        }
        if let Some(ms) = kind.pause_before(n) {
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until {
                eq.roundtrip(&mut app)?;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let i = loop {
            match app.busy.iter().position(|b| !b) {
                Some(i) => break i,
                None => drop(eq.blocking_dispatch(&mut app)?),
            }
        };
        let px = unsafe {
            std::slice::from_raw_parts_mut(map.as_mut_ptr().add(i * bytes).cast::<u32>(), w * h)
        };
        // Stamp last, so drawing time does not count.
        scene.draw(n, 0, px);
        let (y, dh) = scene.draw(n, now_us(), px);
        app.busy[i] = true;
        app.frame_ready = false;
        surface.attach(Some(&bufs[i]), 0, 0);
        surface.damage_buffer(0, y as i32, w as i32, dh as i32);
        surface.damage_buffer(0, 0, 512, CODE_H as i32);
        surface.frame(&qh, ());
        surface.commit();
        conn.flush()?;
        n = (n + 1) & 0xffff;
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for App {
    fn event(s: &mut Self, r: &wl_registry::WlRegistry, e: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, .. } = e {
            match interface.as_str() {
                "wl_compositor" => s.compositor = Some(r.bind(name, 4, qh, ())),
                "wl_shm" => s.shm = Some(r.bind(name, 1, qh, ())),
                "xdg_wm_base" => s.wm = Some(r.bind(name, 1, qh, ())),
                "wp_viewporter" => s.viewporter = Some(r.bind(name, 1, qh, ())),
                "wl_output" => drop(r.bind::<wl_output::WlOutput, _, _>(name, 2, qh, ())),
                _ => {}
            }
        }
    }
}
impl Dispatch<wl_output::WlOutput, ()> for App {
    fn event(s: &mut Self, _: &wl_output::WlOutput, e: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Mode { width, height, .. } = e {
            s.mode = (width, height);
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(s: &mut Self, x: &xdg_surface::XdgSurface, e: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = e {
            x.ack_configure(serial);
            s.configured = s.size.0 > 0;
        }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(s: &mut Self, _: &xdg_toplevel::XdgToplevel, e: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = e {
            s.size = (width, height);
        }
    }
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
    fn event(_: &mut Self, wm: &xdg_wm_base::XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = e {
            wm.pong(serial);
        }
    }
}
impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(s: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        s.frame_ready = true;
    }
}
impl Dispatch<wl_buffer::WlBuffer, usize> for App {
    fn event(s: &mut Self, _: &wl_buffer::WlBuffer, _: wl_buffer::Event, i: &usize, _: &Connection, _: &QueueHandle<Self>) {
        s.busy[*i] = false;
    }
}
delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wp_viewporter::WpViewporter);
delegate_noop!(App: ignore wp_viewport::WpViewport);
