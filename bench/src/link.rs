//! A slow link in user space, for when the kernel cannot simulate one (its modules are gone after an
//! update until the next restart): `pane-bench link LISTEN TO DELAY_US MBIT LOSS_PERCENT PACKETS`.
//! Like `netem` in `run.sh`; the way back has the same delay, 20 Mbit/s and no loss.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

struct Link {
    delay: Duration,
    bytes_per_sec: f64,
    loss: f64,
    packets: usize,
}

impl Link {
    fn run(self, from: UdpSocket, mut to: impl FnMut(&[u8]) + Send + 'static, seen: impl Fn(SocketAddr) + Send + 'static) {
        let (tx, rx) = mpsc::channel::<(Instant, Vec<u8>)>();
        std::thread::spawn(move || {
            for (due, data) in rx {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                to(&data);
            }
        });
        std::thread::spawn(move || {
            let (mut buf, mut waiting, mut free) = ([0; 65536], VecDeque::new(), Instant::now());
            let mut random = 0x9e37_79b9_7f4a_7c15_u64;
            loop {
                let Ok((n, peer)) = from.recv_from(&mut buf) else { continue };
                let now = Instant::now();
                seen(peer);
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                while waiting.front().is_some_and(|sent| *sent <= now) {
                    waiting.pop_front();
                }
                if waiting.len() >= self.packets || (random >> 11) as f64 / (1u64 << 53) as f64 * 100.0 < self.loss {
                    continue;
                }
                // 28 bytes of IP and UDP.
                free = free.max(now) + Duration::from_secs_f64((n + 28) as f64 / self.bytes_per_sec);
                waiting.push_back(free);
                let _ = tx.send((free + self.delay, buf[..n].to_vec()));
            }
        });
    }
}

pub fn run(listen: &str, to: &str, numbers: [f64; 4]) -> anyhow::Result<()> {
    let [delay, mbit, loss, packets] = numbers;
    let (near, far) = (UdpSocket::bind(listen)?, UdpSocket::bind("127.0.0.1:0")?);
    far.connect(to)?;
    let client = Arc::new(Mutex::new(None));
    let link = |mbit: f64, loss, packets| Link { delay: Duration::from_micros(delay as u64), bytes_per_sec: mbit * 125_000.0, loss, packets };
    let (out, known) = (far.try_clone()?, Arc::clone(&client));
    link(20.0, 0.0, 1000).run(near.try_clone()?, move |d| drop(out.send(d)), move |peer| *known.lock().unwrap() = Some(peer));
    link(mbit, loss, packets as usize).run(
        far,
        move |d| {
            if let Some(peer) = *client.lock().unwrap() {
                let _ = near.send_to(d, peer);
            }
        },
        |_| {},
    );
    loop {
        std::thread::park();
    }
}
