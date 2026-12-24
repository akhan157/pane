//! Talks to the daemon and to the system's service manager, away from the window's thread.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use pane_control::{Event, Request, State, Target};
use tokio::sync::mpsc;
use tracing::debug;

use crate::system;

const RETRY: Duration = Duration::from_secs(1);

pub enum Command {
    Ask(Request),
    /// Whether phones can connect at all, now and after the next login.
    Service(bool),
    Restart,
    Autostart(bool),
    /// With whatever the system opens it with.
    Open(String),
}

pub enum Update {
    State(Box<State>),
    PairLink {
        uri: String,
        expires_unix: u64,
    },
    Targets {
        targets: Vec<Target>,
        problem: Option<String>,
    },
    /// The daemon cannot be reached. `running` is what the service manager says about it.
    Gone {
        running: bool,
    },
    Working,
    Autostart(bool),
    Failed(String),
}

pub struct Backend {
    /// Set to try the app out. The user's real service and login settings are then left alone.
    pub config_dir: Option<PathBuf>,
    /// What to start at login.
    pub program: PathBuf,
    pub commands: mpsc::UnboundedReceiver<Command>,
    pub update: Box<dyn Fn(Update) + Send>,
}

impl Backend {
    pub async fn run(mut self) {
        (self.update)(Update::Autostart(self.real() && system::autostart()));
        let path = pane_control::daemon_path(self.config_dir.as_deref());
        loop {
            if let Ok(stream) = pane_control::connect(&path).await {
                match self.talk(stream).await {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(err) => debug!("Connection to the daemon ended: {err:#}"),
                }
                // On its way out, or being restarted: look again before saying so.
                tokio::time::sleep(Duration::from_millis(300)).await;
                if pane_control::connect(&path).await.is_ok() {
                    continue;
                }
            }
            let running = self.real() && system::service_running().await;
            (self.update)(Update::Gone { running });
            tokio::select! {
                _ = tokio::time::sleep(RETRY) => {}
                command = self.commands.recv() => match command {
                    None => return,
                    Some(Command::Ask(_)) => {
                        self.fail("The service is not running.");
                    }
                    Some(command) => self.system(command).await,
                }
            }
        }
    }

    fn real(&self) -> bool {
        self.config_dir.is_none()
    }

    fn fail(&self, message: &str) {
        (self.update)(Update::Failed(message.into()));
    }

    /// True once the window's side is gone.
    async fn talk(&mut self, stream: pane_control::Stream) -> Result<bool> {
        let (mut rx, mut tx) = pane_control::split(stream);
        loop {
            tokio::select! {
                event = rx.next() => (self.update)(match event? {
                    None => return Ok(false),
                    Some(Event::State(state)) => Update::State(state),
                    Some(Event::PairLink { uri, expires_unix }) => Update::PairLink { uri, expires_unix },
                    Some(Event::Targets { targets, problem }) => Update::Targets { targets, problem },
                    Some(Event::Failed { message }) => Update::Failed(message),
                }),
                command = self.commands.recv() => match command {
                    None => return Ok(true),
                    Some(Command::Ask(request)) => tx.send(&request).await?,
                    Some(command) => self.system(command).await,
                }
            }
        }
    }

    async fn system(&self, command: Command) {
        if let Command::Open(path) = command {
            if let Err(err) = system::open(&path).await {
                self.fail(&format!("{err:#}"));
            }
            return;
        }
        if !self.real() {
            return self.fail("Not available while trying the app out.");
        }
        let result = match command {
            Command::Service(on) => {
                (self.update)(Update::Working);
                system::set_service(on).await
            }
            Command::Restart => {
                (self.update)(Update::Working);
                system::restart_service().await
            }
            Command::Autostart(on) => {
                let result = system::set_autostart(on, &self.program);
                (self.update)(Update::Autostart(system::autostart()));
                result
            }
            Command::Ask(_) | Command::Open(_) => Ok(()),
        };
        if let Err(err) = result {
            self.fail(&format!("{err:#}"));
        }
    }
}
