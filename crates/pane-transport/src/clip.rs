//! Copied images, each on a stream of its own that whoever wants the image opens.
//!
//! Request: the number of the image. Answer: its length, then its bytes. An image that is gone
//! resets the stream.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use quinn::{Connection, RecvStream, SendStream};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

pub const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Without any progress. The other side may first have to get the image from another app.
const STALLED: Duration = Duration::from_secs(20);
const GONE: u32 = 1;

/// Asks the other side for an image it announced. Dropping the future cancels the transfer.
pub async fn fetch(conn: &Connection, id: u32) -> Result<Vec<u8>> {
    let (mut tx, mut rx) = conn.open_bi().await?;
    tx.write_all(&id.to_be_bytes()).await?;
    tx.finish()?;
    let mut len = [0; 4];
    tokio::time::timeout(STALLED, rx.read_exact(&mut len))
        .await
        .context("no answer")??;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_IMAGE_BYTES {
        bail!("the image is too large");
    }
    // Grows with what really arrives, whatever the other side claims.
    let mut image = Vec::new();
    while let Some(chunk) = tokio::time::timeout(STALLED, rx.read_chunk(256 * 1024, true))
        .await
        .context("stalled")??
    {
        image.extend_from_slice(&chunk.bytes);
        if image.len() > len {
            bail!("longer than announced");
        }
    }
    if image.len() < len {
        bail!("shorter than announced");
    }
    Ok(image)
}

/// Answers requests until the connection ends. `read` may block.
pub async fn serve(
    conn: Connection,
    read: impl Fn(u32) -> Option<Vec<u8>> + Clone + Send + Sync + 'static,
) {
    let mut answers = JoinSet::new();
    let at_once = Arc::new(Semaphore::new(2));
    loop {
        tokio::select! {
            stream = conn.accept_bi() => {
                let Ok((tx, rx)) = stream else { return };
                let (conn, read, at_once) = (conn.clone(), read.clone(), Arc::clone(&at_once));
                answers.spawn(async move {
                    let _permit = at_once.acquire_owned().await;
                    if let Err(err) = answer(&conn, tx, rx, read).await {
                        tracing::debug!("Image not sent: {err:#}");
                    }
                });
            }
            Some(_) = answers.join_next() => {}
        }
    }
}

async fn answer(
    conn: &Connection,
    mut tx: SendStream,
    mut rx: RecvStream,
    read: impl FnOnce(u32) -> Option<Vec<u8>> + Send + 'static,
) -> Result<()> {
    let mut id = [0; 4];
    tokio::time::timeout(STALLED, rx.read_exact(&mut id)).await??;
    let id = u32::from_be_bytes(id);
    let image = tokio::task::spawn_blocking(move || read(id)).await?;
    let Some(image) = image.filter(|i| i.len() <= MAX_IMAGE_BYTES) else {
        let _ = tx.reset(GONE.into());
        return Ok(());
    };
    // Below all video, which goes down to `i32::MIN + 1`.
    tx.set_priority(i32::MIN)?;
    let sent = send_gently(conn, &mut tx, &image).await;
    if sent.is_err() {
        let _ = tx.reset(GONE.into());
    }
    sent
}

/// Priority does not help against bytes that already wait in a router, so this slows down as
/// soon as they begin to pile up there, which shows in the round trip.
async fn send_gently(conn: &Connection, tx: &mut SendStream, image: &[u8]) -> Result<()> {
    tx.write_all(&(image.len() as u32).to_be_bytes()).await?;
    let mut pace = Pace::new(conn.rtt());
    let mut due = Instant::now();
    let mut left = image;
    while !left.is_empty() {
        // A few milliseconds' worth: whatever is typed meanwhile has to wait behind it.
        let size = ((pace.rate * 0.003) as usize).clamp(1200, 64 * 1024);
        let (chunk, rest) = left.split_at(size.min(left.len()));
        left = rest;
        tx.write_all(chunk).await?;
        due +=
            Duration::from_secs_f64(chunk.len() as f64 / pace.update(conn.rtt(), Instant::now()));
        let now = Instant::now();
        if due > now + Duration::from_millis(1) {
            tokio::time::sleep_until(due.into()).await;
        }
        // Time lost waiting is not made up for in a burst.
        due = due.max(now);
    }
    tx.finish()?;
    // Dropping the stream now would be fine, but the permit bounds what is on its way.
    let _ = tx.stopped().await;
    Ok(())
}

struct Pace {
    /// Bytes per second.
    rate: f64,
    /// Bytes began to pile up a little above this.
    full: f64,
    lowest: Duration,
    changed: Instant,
}

impl Pace {
    fn new(rtt: Duration) -> Self {
        Self {
            rate: 250_000.0,
            full: f64::INFINITY,
            lowest: rtt,
            changed: Instant::now(),
        }
    }

    fn update(&mut self, rtt: Duration, now: Instant) -> f64 {
        self.lowest = self.lowest.min(rtt);
        // Once per round trip: sooner, the last change cannot have had an effect.
        if now.duration_since(self.changed) >= rtt.max(Duration::from_millis(10)) {
            self.changed = now;
            let waiting = rtt.saturating_sub(self.lowest);
            let factor = if waiting > Duration::from_millis(5) {
                self.full = self.rate * 0.8;
                0.5
            } else if self.rate < self.full {
                1.2
            } else {
                1.02
            };
            self.rate = (self.rate * factor).clamp(20_000.0, 60_000_000.0);
        }
        self.rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Identity, make_client_endpoint, make_server_endpoint};

    async fn pair() -> (Connection, Connection, [quinn::Endpoint; 2]) {
        let pc = Identity::generate("pc").unwrap();
        let server = make_server_endpoint("127.0.0.1:0".parse().unwrap(), &pc).unwrap();
        let phone = Identity::generate("phone").unwrap();
        let client = make_client_endpoint(pc.fingerprint_sha256, &phone).unwrap();
        let connecting = client
            .connect(server.local_addr().unwrap(), "pane")
            .unwrap();
        let accepted = async { server.accept().await.unwrap().await.unwrap() };
        let (a, b) = tokio::join!(connecting, accepted);
        (a.unwrap(), b, [server, client])
    }

    #[tokio::test]
    async fn images_arrive_whole_and_gone_ones_do_not() {
        let (a, b, _keep) = pair().await;
        let image: Vec<u8> = (0..3_000_000u32).map(|i| (i / 7) as u8).collect();
        let copy = image.clone();
        tokio::spawn(serve(b, move |id| match id {
            7 => Some(copy.clone()),
            8 => Some(vec![0; MAX_IMAGE_BYTES + 1]),
            _ => None,
        }));
        assert!(fetch(&a, 7).await.unwrap() == image);
        assert!(fetch(&a, 8).await.is_err(), "too large");
        // More often than there are streams.
        for _ in 0..20 {
            assert!(fetch(&a, 1).await.is_err());
            let cancelled = tokio::time::timeout(Duration::from_millis(5), fetch(&a, 7)).await;
            assert!(cancelled.is_err());
        }
        assert!(fetch(&a, 7).await.unwrap() == image);
    }

    #[test]
    fn slows_down_when_the_link_fills_up() {
        let ms = Duration::from_millis;
        let (mut pace, mut now) = (Pace::new(ms(40)), Instant::now());
        let mut run = |rtt| {
            for _ in 0..20 {
                now += ms(200);
                pace.update(rtt, now);
            }
            pace.rate
        };
        let fast = run(ms(42));
        assert!(fast > 5_000_000.0);
        assert!(run(ms(90)) < fast / 100.0);
    }
}
