//! What someone who is not allowed in may cost this PC, and whoever is.

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Handshakes under way. A phone looks for the best route with a few at once.
const HANDSHAKES: (usize, usize) = (32, 512);
/// Connections that have not proven to be allowed.
const WAITING: (usize, usize) = (4, 64);
/// From here on an address has to show that it is real before any work is done for it.
const BUSY: usize = 32;
/// Someone who hesitates, or picks the wrong phone, does not notice any of this.
const FREE_REFUSALS: u32 = 3;
const FIRST_PAUSE: Duration = Duration::from_secs(30);
const LONGEST_PAUSE: Duration = Duration::from_secs(10 * 60);
const FORGET_AFTER: Duration = Duration::from_secs(60 * 60);
const MOST_REMEMBERED: usize = 1024;

/// Places that are limited for each key and in total.
struct Places<K> {
    each: usize,
    all: usize,
    taken: Mutex<HashMap<K, usize>>,
}

impl<K: Copy + Eq + Hash> Places<K> {
    fn new((each, all): (usize, usize)) -> Self {
        Self {
            each,
            all,
            taken: Default::default(),
        }
    }

    fn taken(&self) -> usize {
        lock(&self.taken).values().sum()
    }

    fn take(&self, key: K) -> Option<Place<'_, K>> {
        let mut taken = lock(&self.taken);
        let own = taken.get(&key).copied().unwrap_or(0);
        if own >= self.each || taken.values().sum::<usize>() >= self.all {
            return None;
        }
        taken.insert(key, own + 1);
        Some(Place { places: self, key })
    }
}

/// Given back when dropped.
pub struct Place<'a, K: Copy + Eq + Hash> {
    places: &'a Places<K>,
    key: K,
}

impl<K: Copy + Eq + Hash> Drop for Place<'_, K> {
    fn drop(&mut self) {
        let mut taken = lock(&self.places.taken);
        if let Some(n) = taken.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                taken.remove(&self.key);
            }
        }
    }
}

struct Refused {
    times: u32,
    last: Instant,
}

impl Refused {
    fn pause(&self) -> Duration {
        match self.times.checked_sub(FREE_REFUSALS + 1) {
            None => Duration::ZERO,
            Some(n) => (FIRST_PAUSE * 4u32.pow(n.min(4))).min(LONGEST_PAUSE),
        }
    }
}

pub struct Strangers {
    handshakes: Places<IpAddr>,
    waiting: Places<IpAddr>,
    refused: Mutex<HashMap<IpAddr, Refused>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Strangers {
    pub fn new() -> Self {
        Self {
            handshakes: Places::new(HANDSHAKES),
            waiting: Places::new(WAITING),
            refused: Default::default(),
        }
    }

    /// Completes the handshake, unless there are too many.
    pub async fn shake_hands(&self, incoming: quinn::Incoming) -> Option<quinn::Connection> {
        let from = incoming.remote_address();
        if self.handshakes.taken() >= BUSY && incoming.may_retry() {
            // The other side comes back with proof of its address.
            let _ = incoming.retry();
            return None;
        }
        let Some(_place) = self.handshakes.take(from.ip().to_canonical()) else {
            incoming.ignore();
            return None;
        };
        let done = async { incoming.await };
        match tokio::time::timeout(Duration::from_secs(10), done).await {
            Ok(Ok(conn)) => Some(conn),
            Ok(Err(err)) => {
                tracing::debug!(remote = %from, "Handshake failed: {err}");
                None
            }
            Err(_) => None,
        }
    }

    /// A place to wait until it is decided whether this device is allowed in.
    pub fn wait(&self, from: IpAddr) -> Option<Place<'_, IpAddr>> {
        self.waiting.take(from.to_canonical())
    }

    /// How long this address has to wait until the owner is asked about it again.
    pub fn pause(&self, from: IpAddr) -> Option<Duration> {
        let refused = lock(&self.refused);
        let r = refused.get(&from.to_canonical())?;
        r.pause()
            .checked_sub(r.last.elapsed())
            .filter(|d| !d.is_zero())
    }

    /// Counts as refused unless it turns out otherwise, also if the device just goes away.
    pub fn asking(&self, from: IpAddr) -> Question<'_> {
        Question {
            strangers: self,
            from: from.to_canonical(),
            allowed: false,
        }
    }

    fn refuse(&self, from: IpAddr) {
        let mut refused = lock(&self.refused);
        refused.retain(|_, r| r.last.elapsed() < FORGET_AFTER);
        if refused.len() >= MOST_REMEMBERED
            && !refused.contains_key(&from)
            && let Some(oldest) = refused
                .iter()
                .min_by_key(|(_, r)| r.last)
                .map(|(ip, _)| *ip)
        {
            refused.remove(&oldest);
        }
        let last = Instant::now();
        let r = refused.entry(from).or_insert(Refused { times: 0, last });
        r.times = r.times.saturating_add(1);
        r.last = last;
    }
}

pub struct Question<'a> {
    strangers: &'a Strangers,
    from: IpAddr,
    allowed: bool,
}

impl Question<'_> {
    pub fn allowed(mut self) {
        self.allowed = true;
        lock(&self.strangers.refused).remove(&self.from);
    }
}

impl Drop for Question<'_> {
    fn drop(&mut self) {
        if !self.allowed {
            self.strangers.refuse(self.from);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    const B: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2));

    #[test]
    fn one_address_cannot_take_all_places() {
        let s = Strangers::new();
        let mut held: Vec<_> = (0..WAITING.0).map(|_| s.wait(A).unwrap()).collect();
        assert!(s.wait(A).is_none());
        assert!(s.wait(B).is_some());
        held.pop();
        assert!(s.wait(A).is_some());
        drop(held);
        assert_eq!(s.waiting.taken(), 0);
        assert!(lock(&s.waiting.taken).is_empty());
    }

    #[test]
    fn whoever_keeps_asking_waits_ever_longer() {
        let s = Strangers::new();
        for _ in 0..FREE_REFUSALS {
            assert_eq!(s.pause(A), None);
            drop(s.asking(A));
        }
        assert_eq!(s.pause(A), None);
        let mut before = Duration::ZERO;
        for _ in 0..3 {
            drop(s.asking(A));
            let pause = s.pause(A).unwrap();
            assert!(pause > before && pause <= LONGEST_PAUSE);
            before = pause;
        }
        assert_eq!(s.pause(B), None);
        s.asking(A).allowed();
        assert_eq!(s.pause(A), None);
    }

    #[test]
    fn remembers_only_so_many() {
        let s = Strangers::new();
        for i in 0..2 * MOST_REMEMBERED as u32 {
            s.refuse(IpAddr::V4(i.into()));
        }
        assert_eq!(lock(&s.refused).len(), MOST_REMEMBERED);
    }
}
