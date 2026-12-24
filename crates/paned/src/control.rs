//! Answers the PC app and the terminal commands.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use pane_control::{Device, Event, Listener, Receiver, Request, Sender, State};
use pane_transport::{DEFAULT_PREFERRED_IFACE, detect_preferred_ipv4, detect_tailscale_ipv4};
use tracing::{debug, info, warn};

use crate::host::Host;

/// Addresses change without anyone telling us. Only looked at while an app is connected.
const REFRESH: Duration = Duration::from_secs(5);

pub async fn serve(path: PathBuf, host: Arc<Host>) {
    let listener = match Listener::bind(&path).await {
        Ok(listener) => listener,
        Err(err) => return warn!("The Pane app cannot reach this service: {err:#}"),
    };
    let mut apps = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = apps.join_next() => {}
            stream = listener.accept() => match stream {
                Ok(stream) => {
                    let (rx, tx) = pane_control::split(stream);
                    let host = Arc::clone(&host);
                    apps.spawn(async move {
                        if let Err(err) = talk(rx, tx, host).await {
                            debug!("App connection ended: {err:#}");
                        }
                    });
                }
                Err(err) => {
                    warn!("Accept: {err:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

async fn talk(mut rx: Receiver, mut tx: Sender, host: Arc<Host>) -> Result<()> {
    let mut changed = host.changed.subscribe();
    let mut refresh = tokio::time::interval(REFRESH);
    let mut sent = None;
    loop {
        tokio::select! {
            _ = refresh.tick() => {}
            result = changed.changed() => result?,
            request = rx.next() => {
                let Some(request) = request? else { return Ok(()) };
                match carry_out(request, &host).await {
                    Ok(Some(event)) => tx.send(&event).await?,
                    Ok(None) => {}
                    Err(err) => {
                        warn!("App request failed: {err:#}");
                        let message = format!("{err:#}");
                        tx.send(&Event::Failed { message }).await?;
                    }
                }
            }
        }
        let state = state(&host);
        if sent.as_ref() != Some(&state) {
            tx.send(&Event::State(Box::new(state.clone()))).await?;
            sent = Some(state);
        }
    }
}

async fn carry_out(request: Request, host: &Arc<Host>) -> Result<Option<Event>> {
    match request {
        Request::Pair { hours } => {
            let (uri, expires_unix) = host.pairing.link(hours)?;
            return Ok(Some(Event::PairLink { uri, expires_unix }));
        }
        Request::Answer { code, allow } => host.approver.answer(&code, allow),
        Request::Remove { fingerprint } => host.remove_device(&fingerprint).await?,
        Request::Disconnect => host.disconnect().await,
        Request::Set(settings) => {
            info!(?settings, "Settings changed");
            host.set_settings(settings)?;
        }
        Request::Targets => {
            let (targets, problem) = match host.files.targets().await {
                Ok(targets) => (targets, None),
                Err(err) => (Vec::new(), Some(format!("{err:#}"))),
            };
            return Ok(Some(Event::Targets { targets, problem }));
        }
        Request::Send { target, paths } => host.files.send(target, paths)?,
        Request::StopSending => host.files.stop_sending(),
        Request::Stop => host.stop.notify_one(),
    }
    Ok(None)
}

fn state(host: &Host) -> State {
    let mut devices: Vec<Device> = host
        .clients
        .list()
        .unwrap_or_default()
        .into_iter()
        .map(|c| Device {
            name: c.name,
            fingerprint: c.fingerprint,
            last_seen_unix: c.last_seen_unix,
        })
        .collect();
    devices.sort_by_key(|d| std::cmp::Reverse(d.last_seen_unix));
    State {
        version: env!("CARGO_PKG_VERSION").into(),
        pc_name: host.name.clone(),
        address: detect_preferred_ipv4(DEFAULT_PREFERRED_IFACE).1.to_string(),
        tailscale_address: detect_tailscale_ipv4().map(|ip| ip.to_string()),
        problem: host.problem(),
        session: host.session(),
        asking: host.approver.asking(),
        devices,
        settings: host.settings(),
        files: host.files.state(),
    }
}
