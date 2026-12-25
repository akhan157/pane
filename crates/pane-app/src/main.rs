//! `pane-app`: the window and tray icon on the PC. The daemon does the work and keeps running when
//! this is closed.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod backend;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod system;
#[cfg(windows)]
#[path = "windows.rs"]
mod system;
mod updates;
mod words;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use pane_control::{AppRequest, Listener, Request, Settings, State, Target};
use slint::{ComponentHandle, Image, ModelRc, Rgb8Pixel, SharedPixelBuffer, Timer, VecModel};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tracing::warn;

use crate::backend::{Backend, Command, Update};
use crate::updates::Updates;

slint::include_modules!();

const USAGE: &str = "\
pane-app - who is connected to this PC, and who may

  pane-app [--pair | --tray] [--config-dir DIR] [--send FILE...]
      --pair            go straight to pairing a phone
      --send FILE...    ask which device these files should go to
      --tray            only show the tray icon
      --config-dir DIR  try it out with a daemon that uses DIR
";

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

struct App {
    window: AppWindow,
    /// Once there is a panel. Without it, closing the window ends the app.
    tray: RefCell<Option<Tray>>,
    commands: UnboundedSender<Command>,
    state: RefCell<State>,
    link_expires: Cell<u64>,
    /// Files that wait for a device to be chosen.
    outgoing: RefCell<Vec<String>>,
    /// The transfer the user no longer wants to hear about.
    dismissed: Cell<u64>,
    /// An update has put another program in the place of this one.
    updated: Cell<bool>,
    /// Lets the next window come to the front.
    activation: Rc<RefCell<Option<String>>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,pane_app=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let (mut pair, mut only_tray, mut config_dir) = (false, false, None::<PathBuf>);
    let mut send = Vec::<String>::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pair" => pair = true,
            "--tray" => only_tray = true,
            "--config-dir" => {
                config_dir = Some(args.next().context("--config-dir needs a value")?.into());
            }
            // Takes the rest, whatever the files are called.
            "--send" => {
                for file in args.by_ref() {
                    let path = std::path::absolute(&file)?;
                    send.push(path.to_str().context("unreadable file name")?.into());
                }
            }
            #[cfg(windows)]
            "--serve" => return system::serve(),
            #[cfg(windows)]
            "--quit" => return wait_for(system::quit()),
            #[cfg(windows)]
            "--before-uninstall" => return wait_for(system::before_uninstall()),
            #[cfg(windows)]
            "--after-install" => {
                if let Err(err) = wait_for(system::after_install()) {
                    warn!("{err:#}");
                }
            }
            "--help" | "-h" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown option {other}\n\n{USAGE}"),
        }
    }

    let program = std::env::current_exe()?;
    let again_config = config_dir.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let activation_token = std::env::var("XDG_ACTIVATION_TOKEN").ok();
    let path = pane_control::app_path(config_dir.as_deref());
    let first = runtime.block_on(async {
        if let Ok(stream) = pane_control::connect(&path).await {
            if only_tray {
                return Ok(None);
            }
            let (_rx, mut tx) = pane_control::split(stream);
            #[cfg(windows)]
            system::give_way();
            tx.send(&AppRequest {
                pair,
                send: send.clone(),
                activation_token: activation_token.clone(),
                quit: false,
            })
            .await?;
            return Ok::<_, anyhow::Error>(None);
        }
        // Without this, starting it again opens a second window; nothing worse.
        Ok(Some(
            Listener::bind(&path)
                .await
                .inspect_err(|err| warn!("{err:#}"))
                .ok(),
        ))
    })?;
    let Some(listener) = first else {
        return Ok(());
    };

    let settings_dir = config_dir
        .clone()
        .or_else(|| Some(system::config_home()?.join("pane")))
        .context("no home directory")?;
    #[cfg(target_os = "linux")]
    system::announce_icon(&settings_dir);

    let activation = Rc::new(RefCell::new(activation_token));
    let token = Rc::clone(&activation);
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(move |attributes| match token.borrow_mut().take() {
            Some(token) => system::to_front(attributes, token),
            None => attributes,
        })
        .select()?;
    slint::set_xdg_app_id("io.github.akhan157.pane.app")?;

    let (commands, receiver) = unbounded_channel();
    let app = Rc::new(App {
        window: AppWindow::new()?,
        tray: RefCell::new(None),
        commands,
        state: RefCell::default(),
        link_expires: Cell::new(0),
        outgoing: RefCell::default(),
        dismissed: Cell::new(0),
        updated: Cell::new(false),
        activation,
    });
    app.window.set_can_calm(cfg!(target_os = "linux"));
    app.window.set_can_receive(cfg!(target_os = "linux"));
    app.connect_callbacks();
    APP.set(Some(Rc::clone(&app)));

    let (updates, choose) = Updates::new(&settings_dir, config_dir.is_none());
    app.window.set_tell_updates(*choose.borrow());
    app.window.on_set_tell_updates(move |on| {
        choose.send_replace(on);
    });

    let worker_program = program.clone();
    let worker = std::thread::spawn(move || {
        let backend = Backend {
            config_dir,
            program: worker_program,
            commands: receiver,
            update: Box::new(|update| on_app(move |app| app.update(update))),
        };
        runtime.block_on(async {
            tokio::select! {
                () = backend.run() => {}
                () = second_starts(listener) => {}
                () = show_tray() => {}
                () = updates.run(|new| on_app(move |app| {
                    app.window.set_new_version(new.unwrap_or_default().into());
                })) => {}
            }
        });
    });

    if !only_tray {
        app.open(pair, send)?;
    }
    // Keeps "last connected" and the time left on a code right.
    let replaced = program.clone();
    let minute = Timer::default();
    minute.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(20),
        move || {
            APP.with_borrow(|app| {
                let Some(app) = app else { return };
                if system::replaced(&replaced) {
                    app.updated.set(true);
                    let _ = slint::quit_event_loop();
                }
                if app.window.window().is_visible() {
                    app.show_devices();
                    app.show_files();
                    app.show_link_note();
                }
            });
        },
    );
    slint::run_event_loop_until_quit()?;

    // Ends the worker, which then takes its socket away.
    let update = app.updated.get().then(|| app.window.window().is_visible());
    APP.set(None);
    drop(app);
    let _ = worker.join();
    match update {
        Some(visible) => run_again(&program, visible, again_config),
        None => Ok(()),
    }
}

/// For what is done before there is a window, or without one.
#[cfg(windows)]
fn wait_for(work: impl Future<Output = Result<()>>) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(work)
}

/// Starts the program that has taken the place of this one.
fn run_again(program: &Path, visible: bool, config_dir: Option<PathBuf>) -> Result<()> {
    let mut command = std::process::Command::new(program);
    if !visible {
        command.arg("--tray");
    }
    if let Some(dir) = config_dir {
        command.arg("--config-dir").arg(dir);
    }
    system::become_program(command)
}

fn on_app(f: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        APP.with_borrow(|app| {
            if let Some(app) = app {
                f(app);
            }
        });
    });
}

/// The app can start before the panel does, and an icon shown too early never appears.
async fn show_tray() {
    let mut pause = Duration::from_secs(1);
    while !system::tray_ready().await {
        tokio::time::sleep(pause).await;
        // Some desktops have no tray at all.
        pause = (pause * 2).min(Duration::from_secs(300));
    }
    on_app(|app| {
        if let Err(err) = app.add_tray() {
            warn!("No tray icon: {err}");
        }
    });
    std::future::pending().await
}

/// Starting the app again brings this one to the front.
async fn second_starts(listener: Option<Listener>) {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    loop {
        let Ok(stream) = listener.accept().await else {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        let (mut rx, _tx) = pane_control::split(stream);
        let request = tokio::time::timeout(Duration::from_secs(1), rx.next::<AppRequest>()).await;
        if let Ok(Ok(Some(request))) = request {
            if request.quit {
                let _ = slint::quit_event_loop();
                // The connection closes when this program ends.
                return std::future::pending().await;
            }
            on_app(move |app| {
                *app.activation.borrow_mut() = request.activation_token;
                // Only a new window can use the token.
                let _ = app.window.hide();
                if let Err(err) = app.open(request.pair, request.send) {
                    warn!("Open the window: {err}");
                }
            });
        }
    }
}

impl App {
    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    fn ask(&self, request: Request) {
        self.send(Command::Ask(request));
    }

    fn open(&self, pair: bool, send: Vec<String>) -> Result<(), slint::PlatformError> {
        if pair {
            self.pair();
        }
        if !send.is_empty() {
            self.ask_where(send);
        }
        self.show_devices();
        self.window.show()
    }

    /// Shows the devices that `files` can go to.
    fn ask_where(&self, files: Vec<String>) {
        let w = &self.window;
        w.set_sending_what(words::files_to_send(&files).into());
        w.set_sending_note("Looking for devices…".into());
        w.set_targets(ModelRc::default());
        self.outgoing.replace(files);
        w.set_pairing(false);
        w.set_sending(true);
        self.ask(Request::Targets);
    }

    fn choose_files(self: &Rc<Self>) {
        let app = Rc::downgrade(self);
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Files to send")
            .set_parent(&self.window.window().window_handle());
        let _ = slint::spawn_local(async move {
            let files = dialog.pick_files().await.unwrap_or_default();
            let files: Option<Vec<String>> = files
                .iter()
                .map(|file| Some(file.path().to_str()?.to_string()))
                .collect();
            let Some(app) = app.upgrade() else { return };
            match files {
                Some(files) if files.is_empty() => {}
                Some(files) => app.ask_where(files),
                None => app
                    .window
                    .set_message("That file name is unreadable.".into()),
            }
        });
    }

    fn pair(&self) {
        self.link_expires.set(0);
        self.window.set_link_ready(false);
        self.window.set_copied(false);
        self.window.set_link_note("Making a code…".into());
        self.window.set_sending(false);
        self.window.set_pairing(true);
        self.ask(Request::Pair { hours: 1 });
    }

    fn connect_callbacks(self: &Rc<Self>) {
        // Not a strong one: the callbacks belong to what `App` owns.
        macro_rules! on {
            ($on:expr, |$app:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                $on(move |$($arg),*| {
                    if let Some($app) = weak.upgrade() {
                        $body;
                    }
                });
            }};
        }
        let w = &self.window;
        on!(|f| w.on_answer(f), |app, allow| {
            let asking = app.state.borrow().asking.clone();
            if let Some(asking) = asking {
                let code = asking.code;
                app.ask(Request::Answer { code, allow });
            }
        });
        on!(|f| w.on_pair(f), |app| app.pair());
        on!(|f| w.on_disconnect(f), |app| app.ask(Request::Disconnect));
        on!(|f| w.on_remove(f), |app, fingerprint| {
            let fingerprint = slint::SharedString::to_string(&fingerprint);
            app.ask(Request::Remove { fingerprint })
        });
        on!(|f| w.on_set_share_clipboard(f), |app, on| {
            app.change(|s| s.share_clipboard = on)
        });
        on!(|f| w.on_set_calm_desktop(f), |app, on| {
            app.change(|s| s.calm_desktop = on)
        });
        on!(|f| w.on_set_receive_files(f), |app, on| {
            app.change(|s| s.receive_files = on)
        });
        on!(|f| w.on_choose_files(f), |app| app.choose_files());
        on!(|f| w.on_send_to(f), |app, target| {
            app.window.set_sending(false);
            let target: TargetRow = target;
            let target = Target {
                name: target.name.into(),
                address: target.address.into(),
            };
            let paths = app.outgoing.take();
            app.ask(Request::Send { target, paths })
        });
        on!(|f| w.on_stop_sending(f), |app| app
            .ask(Request::StopSending));
        on!(|f| w.on_dismiss_transfer(f), |app| {
            let id = app.transfer_id();
            app.dismissed.set(id);
            app.show_files()
        });
        w.set_version(env!("CARGO_PKG_VERSION").into());
        w.set_website(updates::WEBSITE.into());
        on!(|f| w.on_open_file(f), |app, path| {
            let path = slint::SharedString::to_string(&path);
            app.send(Command::Open(path))
        });
        on!(|f| w.on_set_autostart(f), |app, on| app
            .send(Command::Autostart(on)));
        on!(|f| w.on_set_service(f), |app, on| app
            .send(Command::Service(on)));
        on!(|f| w.on_restart_service(f), |app| app
            .send(Command::Restart));
        on!(|f| w.on_dismiss_message(f), |app| app
            .window
            .set_message("".into()));
        let weak = Rc::downgrade(self);
        w.window().on_close_requested(move || {
            if !weak
                .upgrade()
                .is_some_and(|app| app.tray.borrow().is_some())
            {
                let _ = slint::quit_event_loop();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    fn add_tray(self: &Rc<Self>) -> Result<(), slint::PlatformError> {
        let tray = Tray::new()?;
        let with_app = |f: fn(&App)| {
            let weak = Rc::downgrade(self);
            move || {
                if let Some(app) = weak.upgrade() {
                    f(&app);
                }
            }
        };
        tray.on_open(with_app(|app| drop(app.open(false, vec![]))));
        tray.on_pair(with_app(|app| drop(app.open(true, vec![]))));
        let weak = Rc::downgrade(self);
        tray.on_send(move || {
            if let Some(app) = weak.upgrade() {
                let _ = app.open(false, vec![]);
                app.choose_files();
            }
        });
        tray.on_disconnect(with_app(|app| app.ask(Request::Disconnect)));
        tray.on_quit(|| {
            let _ = slint::quit_event_loop();
        });
        tray.show()?;
        self.tray.replace(Some(tray));
        self.show_tray_status();
        Ok(())
    }

    fn show_tray_status(&self) {
        if let Some(tray) = &*self.tray.borrow() {
            tray.set_lit(self.window.get_lit());
            tray.set_can_pair(self.window.get_service() == Service::On);
            tray.set_can_send(self.window.get_service() == Service::On && self.window.get_files());
            tray.set_status(self.window.get_headline());
        }
    }

    fn change(&self, change: impl FnOnce(&mut Settings)) {
        let mut settings = self.state.borrow().settings;
        change(&mut settings);
        self.ask(Request::Set(settings));
    }

    fn update(&self, update: Update) {
        let w = &self.window;
        match update {
            Update::State(state) => self.show(*state),
            Update::PairLink { uri, expires_unix } => {
                match qr(&uri) {
                    Ok(image) => w.set_qr(image),
                    Err(err) => return w.set_message(format!("{err:#}").into()),
                }
                w.set_link(uri.into());
                self.link_expires.set(expires_unix);
                self.show_link_note();
            }
            Update::Targets { targets, problem } => {
                let note = match (&problem, targets.len()) {
                    (Some(problem), _) => problem.as_str(),
                    (None, 0) => {
                        "No device can take files right now. It has to be switched on and connected \
                         to your Tailscale network."
                    }
                    _ => "Choose where to. Only devices that can be reached right now are listed.",
                };
                w.set_sending_note(note.into());
                let rows: Vec<TargetRow> = targets
                    .into_iter()
                    .map(|t| TargetRow {
                        name: t.name.into(),
                        address: t.address.into(),
                    })
                    .collect();
                show_rows(rows, w.get_targets(), |rows| w.set_targets(rows));
            }
            Update::Gone { running } => {
                self.state.take();
                w.set_pairing(false);
                w.set_sending(false);
                self.show_status(
                    if running {
                        Service::Stuck
                    } else {
                        Service::Off
                    },
                    if running {
                        "Pane is not answering"
                    } else {
                        "Pane is switched off"
                    },
                    if running {
                        "It may be busy starting."
                    } else {
                        "No phone can connect to this PC."
                    },
                );
                w.set_addresses("This PC can then be reached from a paired phone.".into());
            }
            Update::Working => w.set_service(Service::Working),
            Update::Autostart(on) => w.set_autostart(on),
            Update::Failed(message) => w.set_message(message.into()),
        }
    }

    fn show(&self, state: State) {
        let w = &self.window;
        let old = self.state.replace(state);
        let state = self.state.borrow();
        let is_new =
            |d: &pane_control::Device| !old.devices.iter().any(|o| o.fingerprint == d.fingerprint);
        if !old.pc_name.is_empty() && state.devices.iter().any(is_new) {
            w.set_pairing(false);
        }
        let service = if state.version == env!("CARGO_PKG_VERSION") {
            Service::On
        } else {
            Service::Outdated
        };
        let (headline, detail) = match (&state.session, &state.problem) {
            (Some(s), _) => (words::connected(&s.device), words::session(s)),
            (None, Some(problem)) => ("Something is missing".into(), problem.clone()),
            (None, None) => (
                "Nobody is connected".into(),
                format!("Open Pane on a paired phone and pick {}.", state.pc_name),
            ),
        };
        w.set_addresses(words::addresses(&state).into());
        w.set_share_clipboard(state.settings.share_clipboard);
        w.set_calm_desktop(state.settings.calm_desktop);
        w.set_receive_files(state.settings.receive_files);
        if let Some(asking) = &state.asking {
            w.set_asking_device(asking.device.as_str().into());
            w.set_asking_code(asking.code.as_str().into());
        }
        drop(state);
        self.show_status(service, &headline, &detail);
    }

    /// The parts that also change when the daemon goes away.
    fn show_status(&self, service: Service, headline: &str, detail: &str) {
        let w = &self.window;
        let state = self.state.borrow();
        let lit = state.session.is_some();
        w.set_service(service);
        w.set_headline(headline.into());
        w.set_detail(detail.into());
        w.set_lit(lit);
        w.set_asking(state.asking.is_some());
        drop(state);
        self.show_files();
        self.show_tray_status();
        self.show_devices();
    }

    fn transfer_id(&self) -> u64 {
        let state = self.state.borrow();
        let files = state.files.as_ref();
        files.map_or(0, |f| f.transfer.as_ref().map_or(0, |t| t.id))
    }

    fn show_files(&self) {
        /// More are in the folder.
        const SHOWN: usize = 5;
        let w = &self.window;
        let state = self.state.borrow();
        w.set_files(state.files.is_some());
        let Some(files) = &state.files else { return };
        w.set_files_folder(files.folder.as_str().into());
        w.set_files_folder_name(words::file_name(&files.folder).into());
        w.set_files_problem(files.problem.as_deref().unwrap_or_default().into());
        let transfer = files
            .transfer
            .as_ref()
            .filter(|t| t.id != self.dismissed.get());
        let running = transfer.is_some_and(|t| t.failed.is_none() && t.sent < t.files);
        w.set_transfer_running(running);
        w.set_transfer_failed(transfer.is_some_and(|t| t.failed.is_some()));
        w.set_transfer(transfer.map(words::transfer).unwrap_or_default().into());
        let rows: Vec<FileRow> = files
            .received
            .iter()
            .take(SHOWN)
            .map(|file| FileRow {
                name: words::file_name(&file.path).into(),
                detail: words::arrived(file.unix, now()).into(),
                path: file.path.as_str().into(),
            })
            .collect();
        show_rows(rows, w.get_received(), |rows| w.set_received(rows));
    }

    fn show_devices(&self) {
        let state = self.state.borrow();
        let rows: Vec<DeviceRow> = state
            .devices
            .iter()
            .map(|d| {
                let session = state
                    .session
                    .as_ref()
                    .filter(|s| s.fingerprint == d.fingerprint);
                DeviceRow {
                    name: d.name.as_str().into(),
                    detail: match session {
                        Some(_) => "Connected now".into(),
                        None => words::seen(d.last_seen_unix, now()).into(),
                    },
                    fingerprint: d.fingerprint.as_str().into(),
                    connected: session.is_some(),
                }
            })
            .collect();
        let w = &self.window;
        show_rows(rows, w.get_devices(), |rows| w.set_devices(rows));
    }

    fn show_link_note(&self) {
        let expires = self.link_expires.get();
        if expires > 0 {
            self.window.set_link_ready(expires > now());
            self.window
                .set_link_note(words::link(expires, now()).into());
        }
    }
}

/// Replacing rows takes the keyboard focus from their buttons, so only if something is different.
fn show_rows<T: Clone + PartialEq + 'static>(
    rows: Vec<T>,
    old: ModelRc<T>,
    set: impl FnOnce(ModelRc<T>),
) {
    use slint::Model;
    if !old.iter().eq(rows.iter().cloned()) {
        set(ModelRc::new(VecModel::from(rows)));
    }
}

/// One pixel per module; the window enlarges it.
fn qr(text: &str) -> Result<Image> {
    let code = qrcode::QrCode::new(text)
        .map_err(|err| anyhow::anyhow!("The code could not be drawn: {err}"))?;
    let side = code.width() as u32;
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(side, side);
    for (pixel, module) in pixels.make_mut_slice().iter_mut().zip(code.to_colors()) {
        *pixel = match module {
            qrcode::Color::Dark => Rgb8Pixel::new(0x17, 0x22, 0x2e),
            qrcode::Color::Light => Rgb8Pixel::new(255, 255, 255),
        };
    }
    Ok(Image::from_rgb8(pixels))
}
