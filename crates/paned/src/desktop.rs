//! The "allow this phone?" question to the person at the PC.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use pane_control::Asking;
use tokio::sync::{MutexGuard, mpsc, watch};
use tracing::warn;

use crate::system;

/// Every question is a guess at the code for someone in between, so they get few.
#[cfg(not(test))]
const PACE: Duration = Duration::from_secs(3);
#[cfg(test)]
const PACE: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allowed,
    Denied,
    TimedOut,
    /// Another device is already waiting for an answer.
    Busy,
}

/// Asks the person at the PC whether a new device may control it. The question shows up as a
/// notification and in the Pane app; whichever is answered first counts.
pub struct Approver {
    /// One question at a time, so nobody can bury the owner in notifications. Holds when the next
    /// one may be asked.
    prompt: tokio::sync::Mutex<Option<Instant>>,
    waiting: Mutex<Option<Waiting>>,
    changed: watch::Sender<()>,
    #[cfg(test)]
    pub fixed: std::sync::OnceLock<Decision>,
}

struct Waiting {
    asking: Asking,
    answer: mpsc::Sender<bool>,
}

impl Approver {
    /// `changed` is told whenever a question appears or goes away.
    pub fn new(changed: watch::Sender<()>) -> Self {
        Self {
            prompt: Default::default(),
            waiting: Mutex::new(None),
            changed,
            #[cfg(test)]
            fixed: Default::default(),
        }
    }

    fn set(&self, waiting: Option<Waiting>) {
        *self.waiting.lock().unwrap_or_else(|e| e.into_inner()) = waiting;
        self.changed.send_replace(());
    }

    pub fn asking(&self) -> Option<Asking> {
        let waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        waiting.as_ref().map(|w| w.asking.clone())
    }

    /// Ignored unless the question with this `code` is still open.
    pub fn answer(&self, code: &str, allow: bool) {
        let waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = waiting.as_ref().filter(|w| w.asking.code == code) {
            let _ = w.answer.try_send(allow);
        }
    }

    /// The right to ask, unless another device keeps it for longer than a moment.
    pub async fn turn(&self) -> Option<Turn<'_>> {
        let wait = tokio::time::timeout(PACE * 2, self.prompt.lock());
        let mut next = wait.await.ok()?;
        if let Some(next) = *next {
            tokio::time::sleep_until(next.into()).await;
        }
        *next = Some(Instant::now() + PACE);
        Some(Turn {
            approver: self,
            next,
        })
    }

    async fn ask(&self, device: &str, code: &str, timeout: Duration) -> Decision {
        #[cfg(test)]
        if let Some(d) = self.fixed.get() {
            return *d;
        }
        let (answer, mut answers) = mpsc::channel(1);
        self.set(Some(Waiting {
            asking: Asking {
                device: device.into(),
                code: code.into(),
            },
            answer,
        }));
        // Also when the device gives up and this future is dropped.
        let _forget = Forget(self);
        let notification = async {
            // Tests must not ask whoever sits at this PC.
            #[cfg(test)]
            std::future::pending::<()>().await;
            match system::prompt(device, code, timeout).await {
                Ok(decision) => decision,
                Err(err) => {
                    warn!("No notification for the new device, only the app can allow it: {err:#}");
                    std::future::pending().await
                }
            }
        };
        tokio::select! {
            decision = notification => decision,
            Some(allow) = answers.recv() => if allow { Decision::Allowed } else { Decision::Denied },
            _ = tokio::time::sleep(timeout) => Decision::TimedOut,
        }
    }
}

/// Whoever has it is the only one who may ask.
pub struct Turn<'a> {
    approver: &'a Approver,
    next: MutexGuard<'a, Option<Instant>>,
}

impl Turn<'_> {
    pub async fn ask(mut self, device: &str, code: &str, timeout: Duration) -> Decision {
        let decision = self.approver.ask(device, code, timeout).await;
        if decision == Decision::Allowed {
            *self.next = None;
        }
        decision
    }
}

struct Forget<'a>(&'a Approver);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.set(None);
    }
}
