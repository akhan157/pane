//! `paned`: streams this desktop to paired phones and applies their input.

mod control;
mod desktop;
mod files;
mod host;
mod pairing;
mod session;
mod strangers;
#[cfg(target_os = "linux")]
#[path = "linux/mod.rs"]
mod system;
#[cfg(windows)]
#[path = "windows.rs"]
mod system;
#[cfg(test)]
mod tests;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use pane_control::{Event, Request};
use pane_transport::auth::ClientStore;
use pane_transport::{
    CLOSE_NORMAL, CLOSE_SHUTDOWN, DEFAULT_PREFERRED_IFACE, Identity, Listeners, MdnsAdvertiser,
    MdnsOptions, detect_preferred_ipv4, detect_tailscale_ipv4, render_terminal_qr,
};
use tracing::{debug, info, warn};

use crate::host::Host;
use crate::pairing::Pairing;

const DEFAULT_PORT: u16 = 48990;

const USAGE: &str = "\
paned - use this desktop from your phone

  paned serve [ADDR:PORT] [--no-mdns] [--iface NAME] [--config-dir DIR] [--im-socket PATH]
                          run the daemon (normally started by systemd)
  paned pair [--hours N]  show a one-time link and QR code that pairs a phone (default 1 hour)
  paned clients           list paired phones
  paned revoke NAME|ID    remove a phone's access
  paned probe             check that this PC can stream
  paned restore-profile   undo desktop tweaks left behind by a crash
";

#[derive(Debug, Clone)]
struct ServeOptions {
    bind: SocketAddr,
    mdns: bool,
    config_dir: PathBuf,
    im_socket: Option<PathBuf>,
    iface: String,
}

fn default_config_dir() -> Result<PathBuf> {
    let key = Identity::default_identity_path()?;
    Ok(key
        .parent()
        .context("identity path has no parent")?
        .to_path_buf())
}

/// Where the daemon that uses `config_dir` listens for the app and the commands below.
fn control_path(config_dir: &Path) -> Result<PathBuf> {
    let own = (config_dir != default_config_dir()?).then_some(config_dir);
    Ok(pane_control::daemon_path(own))
}

/// Takes `--config-dir DIR` out of `args`.
fn take_config_dir(args: &mut Vec<String>) -> Result<PathBuf> {
    let Some(at) = args.iter().position(|a| a == "--config-dir") else {
        return default_config_dir();
    };
    let dir = args.drain(at..args.len().min(at + 2)).nth(1);
    dir.map(PathBuf::from).context("--config-dir needs a value")
}

fn parse_serve_args(args: &[String]) -> Result<ServeOptions> {
    let mut opts = ServeOptions {
        bind: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
        mdns: true,
        config_dir: default_config_dir()?,
        im_socket: None,
        iface: DEFAULT_PREFERRED_IFACE.to_string(),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--no-mdns" => opts.mdns = false,
            "--iface" => opts.iface = value()?.clone(),
            "--config-dir" => opts.config_dir = PathBuf::from(value()?),
            "--im-socket" => opts.im_socket = Some(PathBuf::from(value()?)),
            addr if !addr.starts_with('-') => opts.bind = addr.parse().context("listen address")?,
            other => bail!("unknown option {other}"),
        }
    }
    Ok(opts)
}

fn main() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        "warn,paned=info,pane_transport=info,pane_host_video=info,pane_host_input=info".into()
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(|a| a.trim_start_matches('-'));
    let rest = args.get(1..).unwrap_or_default();
    // These run as the system, so they start with as little as possible.
    #[cfg(windows)]
    match command {
        Some("secure-helper") => return pane_secure_desktop::serve(),
        Some("secure-hands") => return pane_secure_desktop::help(rest),
        _ => {}
    }
    run(command, rest)
}

#[tokio::main]
async fn run(command: Option<&str>, rest: &[String]) -> Result<()> {
    match command {
        Some("serve") => serve(parse_serve_args(rest)?).await,
        Some("pair") => pair(rest),
        Some("clients") => list_clients(rest),
        Some("revoke") => revoke(rest).await,
        Some("probe") => system::probe(),
        Some("restore-profile") => {
            pane_host_video::restore_settings();
            Ok(())
        }
        // For Windows itself and the installer.
        #[cfg(windows)]
        Some("screen-helper") => pane_host_video::extra_screen::serve(),
        #[cfg(windows)]
        Some("screen-install") => pane_host_video::extra_screen::install(),
        #[cfg(windows)]
        Some("screen-remove") => pane_host_video::extra_screen::remove(),
        #[cfg(windows)]
        Some("secure-install") => {
            pane_secure_desktop::install(rest.iter().any(|a| a == "--prompts"))
        }
        #[cfg(windows)]
        Some("secure-check") => pane_secure_desktop::check(),
        #[cfg(windows)]
        Some("secure-remove") => pane_secure_desktop::remove(),
        Some("help" | "h") | None => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown command {other}\n\n{USAGE}"),
    }
}

fn pair(args: &[String]) -> Result<()> {
    let mut hours = 1u64;
    let mut config_dir = default_config_dir()?;
    let mut port = DEFAULT_PORT;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--hours" => hours = value()?.parse().context("--hours")?,
            "--config-dir" => config_dir = PathBuf::from(value()?),
            "--port" => port = value()?.parse().context("--port")?,
            other => bail!("unknown option {other}"),
        }
    }
    let hours = hours.clamp(1, 24 * 7);
    let (uri, _) = Pairing::load(&config_dir, port)?.link(hours)?;
    match render_terminal_qr(&uri) {
        Ok(qr) => println!("{qr}\n"),
        Err(err) => warn!("Could not draw a QR code: {err:#}"),
    }
    println!("Scan this with the phone's camera, or open the link on the phone:\n\n  {uri}\n");
    println!("It works once, for one phone, within {hours} h. Treat it like a password.");
    Ok(())
}

fn list_clients(args: &[String]) -> Result<()> {
    let clients = ClientStore::new(take_config_dir(&mut args.to_vec())?).list()?;
    if clients.is_empty() {
        println!("No phones are paired. Run `paned pair` to add one.");
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for c in clients {
        let hours = now.saturating_sub(c.last_seen_unix) / 3600;
        let seen = match hours {
            0 => "in the last hour".to_string(),
            1..48 => format!("{hours} h ago"),
            _ => format!("{} days ago", hours / 24),
        };
        println!(
            "{}  {:<32} last connected {seen}",
            &c.fingerprint[..12],
            c.name
        );
    }
    Ok(())
}

async fn revoke(args: &[String]) -> Result<()> {
    let mut args = args.to_vec();
    let config_dir = take_config_dir(&mut args)?;
    let [who] = &args[..] else {
        bail!("usage: paned revoke NAME|ID (see `paned clients`)");
    };
    let store = ClientStore::new(&config_dir);
    let clients = store.matching(who)?;
    if clients.is_empty() {
        bail!("no paired phone matches {who:?}");
    }
    // The daemon also ends their sessions. An older one has nothing to connect to.
    match pane_control::connect(&control_path(&config_dir)?).await {
        Ok(stream) => tokio::time::timeout(Duration::from_secs(20), async {
            let (mut rx, mut tx) = pane_control::split(stream);
            for c in &clients {
                let fingerprint = c.fingerprint.clone();
                tx.send(&Request::Remove { fingerprint }).await?;
            }
            loop {
                match rx.next().await?.context("the service went away")? {
                    Event::State(state)
                        if !state
                            .devices
                            .iter()
                            .any(|d| clients.iter().any(|c| c.fingerprint == d.fingerprint)) =>
                    {
                        return Ok(());
                    }
                    Event::Failed { message } => bail!(message),
                    _ => {}
                }
            }
        })
        .await
        .context("the service does not answer")??,
        Err(_) => {
            store.revoke(who)?;
        }
    }
    println!("Removed {}.", clients.len());
    Ok(())
}

/// Wi-Fi may be switched on, or an adapter plugged in, while the service runs.
const INTERFACE_INTERVAL: Duration = Duration::from_secs(5);

async fn serve(opts: ServeOptions) -> Result<()> {
    // Left over if the previous run was killed.
    pane_host_video::restore_settings();

    let mut pairing = Pairing::load(&opts.config_dir, opts.bind.port())?;
    let mut listeners = Listeners::new(opts.bind, &pairing.identity)?;
    let local = listeners.main().local_addr()?;
    pairing.port = local.port();
    let (iface, ip) = match local.ip() {
        IpAddr::V4(v4) if !v4.is_unspecified() => (opts.iface.clone(), v4),
        _ => detect_preferred_ipv4(&opts.iface),
    };
    let tailscale_ip = detect_tailscale_ipv4();
    info!(
        name = pairing.name,
        listen = %local,
        %ip,
        ?tailscale_ip,
        paired = pairing.clients.list().map_or(0, |c| c.len()),
        "Ready"
    );

    let _mdns = opts
        .mdns
        .then(|| {
            MdnsAdvertiser::advertise(MdnsOptions {
                host_name: pairing.name.clone(),
                port: local.port(),
                fingerprint_compact: pairing.identity.fingerprint_compact_hex(),
                preferred_iface: iface,
                ipv4: Some(ip),
                tailscale_ipv4: tailscale_ip,
            })
            .inspect_err(|err| warn!("Phones will not find this PC by themselves: {err:#}"))
            .ok()
        })
        .flatten();

    let host = Host::start(
        pairing,
        &opts.config_dir,
        true,
        opts.im_socket,
        files::taildrop(opts.config_dir == default_config_dir()?),
    );
    let control = tokio::spawn(control::serve(
        control_path(&opts.config_dir)?,
        Arc::clone(&host),
    ));
    let (arrived, mut arrivals) = tokio::sync::mpsc::channel(16);
    let listen = |endpoint: quinn::Endpoint| {
        let arrived = arrived.clone();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                if arrived.send(incoming).await.is_err() {
                    break;
                }
            }
        });
    };
    listen(listeners.main().clone());
    let mut look_at_interfaces = tokio::time::interval(INTERFACE_INTERVAL);
    look_at_interfaces.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sessions = tokio::task::JoinSet::new();
    let stop = system::stop_requested()?;
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _ = &mut stop => break,
            () = host.stop.notified() => break,
            Some(_) = sessions.join_next() => {}
            _ = look_at_interfaces.tick() => listeners.refresh().into_iter().for_each(&listen),
            incoming = arrivals.recv() => {
                let Some(incoming) = incoming else { break };
                let host = Arc::clone(&host);
                sessions.spawn(async move {
                    let remote = incoming.remote_address();
                    let Some(conn) = host.strangers.shake_hands(incoming).await else {
                        return;
                    };
                    if let Err(err) = session::handle_connection(conn.clone(), host).await {
                        // Phones also connect just to compare routes.
                        if matches!(conn.close_reason(), Some(quinn::ConnectionError::ApplicationClosed(c)) if c.error_code == CLOSE_NORMAL.into()) {
                            debug!(%remote, "Connection ended: {err:#}");
                        } else {
                            warn!(%remote, "Connection ended: {err:#}");
                        }
                    }
                });
            }
        }
    }

    info!("Shutting down");
    control.abort();
    for endpoint in listeners.all() {
        endpoint.close(CLOSE_SHUTDOWN.into(), b"server shutdown");
    }
    // Lets sessions release held keys, end capture and restore desktop settings.
    let finish = async { while sessions.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(4), finish)
        .await
        .is_err()
    {
        warn!("Some sessions did not finish in time");
    }
    drop(host);
    pane_host_video::restore_settings();
    Ok(())
}
