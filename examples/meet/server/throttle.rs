use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const MAX_FAILURES: u32 = 5;
pub const WINDOW: Duration = Duration::from_secs(60);
pub const BLOCK: Duration = Duration::from_secs(60);
const MAX_TRACKED: usize = 10_000;

#[derive(Debug, Clone, Copy)]
struct Entry {
    failures: u32,
    since: Instant,
    blocked_until: Option<Instant>,
}

/// Failed authentication attempts per client address. After
/// [`MAX_FAILURES`] failures within [`WINDOW`], every attempt from that
/// address is refused for [`BLOCK`], whatever its secret.
#[derive(Debug, Default)]
pub struct AuthFailures {
    entries: Mutex<HashMap<IpAddr, Entry>>,
}

impl AuthFailures {
    pub fn allows(&self, ip: IpAddr, now: Instant) -> bool {
        let Ok(entries) = self.entries.lock() else {
            return false;
        };
        entries
            .get(&ip)
            .and_then(|entry| entry.blocked_until)
            .is_none_or(|until| now >= until)
    }

    pub fn failed(&self, ip: IpAddr, now: Instant) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if entries.len() >= MAX_TRACKED && !entries.contains_key(&ip) {
            entries.retain(|_, entry| Self::live(entry, now));
            if entries.len() >= MAX_TRACKED {
                return;
            }
        }
        let entry = entries.entry(ip).or_insert(Entry {
            failures: 0,
            since: now,
            blocked_until: None,
        });
        if !Self::live(entry, now) {
            *entry = Entry {
                failures: 0,
                since: now,
                blocked_until: None,
            };
        }
        entry.failures += 1;
        if entry.failures >= MAX_FAILURES {
            entry.blocked_until = Some(now + BLOCK);
        }
    }

    pub fn succeeded(&self, ip: IpAddr) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(&ip);
        }
    }

    fn live(entry: &Entry, now: Instant) -> bool {
        match entry.blocked_until {
            Some(until) => now < until,
            None => now.duration_since(entry.since) < WINDOW,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1));
    const B: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2));

    #[test]
    fn an_address_is_blocked_after_too_many_failures_then_released() {
        let failures = AuthFailures::default();
        let t0 = Instant::now();
        for i in 0..MAX_FAILURES {
            assert!(failures.allows(A, t0), "attempt {i}");
            failures.failed(A, t0 + Duration::from_secs(u64::from(i)));
        }
        let blocked_at = t0 + Duration::from_secs(u64::from(MAX_FAILURES - 1));
        assert!(!failures.allows(A, blocked_at));
        assert!(failures.allows(B, blocked_at));
        assert!(!failures.allows(A, blocked_at + BLOCK - Duration::from_secs(1)));
        assert!(failures.allows(A, blocked_at + BLOCK));
    }

    #[test]
    fn failures_older_than_the_window_do_not_count() {
        let failures = AuthFailures::default();
        let t0 = Instant::now();
        for _ in 0..MAX_FAILURES - 1 {
            failures.failed(A, t0);
        }
        failures.failed(A, t0 + WINDOW);
        assert!(failures.allows(A, t0 + WINDOW));
    }

    #[test]
    fn a_success_clears_the_count() {
        let failures = AuthFailures::default();
        let t0 = Instant::now();
        for _ in 0..MAX_FAILURES - 1 {
            failures.failed(A, t0);
        }
        failures.succeeded(A);
        failures.failed(A, t0);
        assert!(failures.allows(A, t0));
    }
}
