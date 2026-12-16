use std::sync::atomic::{AtomicU64, Ordering};

use crate::server_stats::ServerStats;

#[derive(Default)]
pub(crate) struct Counters {
    received: AtomicU64,
    forwarded: AtomicU64,
    dropped: AtomicU64,
    recording_dropped: AtomicU64,
    send_errors: AtomicU64,
    unrouted: AtomicU64,
    route_refusals: AtomicU64,
    datagrams_dropped: AtomicU64,
}

impl Counters {
    #[inline]
    pub(crate) fn received(&self) {
        self.received.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn forwarded(&self) {
        self.forwarded.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn recording_dropped(&self) {
        self.recording_dropped.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn send_error(&self) {
        self.send_errors.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn unrouted(&self) {
        self.unrouted.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn route_refused(&self) {
        self.route_refusals.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn datagram_dropped(&self) {
        self.datagrams_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self, rooms: usize, participants: usize) -> ServerStats {
        ServerStats {
            rooms,
            participants,
            packets_received: self.received.load(Ordering::Relaxed),
            packets_forwarded: self.forwarded.load(Ordering::Relaxed),
            packets_dropped: self.dropped.load(Ordering::Relaxed),
            recording_packets_dropped: self.recording_dropped.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
            packets_unrouted: self.unrouted.load(Ordering::Relaxed),
            route_refusals: self.route_refusals.load(Ordering::Relaxed),
            datagrams_dropped: self.datagrams_dropped.load(Ordering::Relaxed),
        }
    }
}
