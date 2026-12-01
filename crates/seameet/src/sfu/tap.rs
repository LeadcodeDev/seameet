use std::sync::Arc;

use bytes::Bytes;
use dashmap::DashMap;

use crate::domain::ParticipantId;

#[cfg(feature = "recording")]
use crate::signaling::message::ParticipantStatus;
#[cfg(feature = "recording")]
use std::collections::HashMap;
#[cfg(feature = "recording")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(feature = "recording")]
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock};
#[cfg(feature = "recording")]
use tokio::sync::mpsc::{self, error::TrySendError};
#[cfg(feature = "recording")]
use tokio::sync::Notify;
#[cfg(feature = "recording")]
use tracing::warn;

#[cfg_attr(not(feature = "recording"), allow(dead_code))]
pub(crate) struct TappedPacket {
    pub from: ParticipantId,
    pub ssrc: u32,
    pub rtp_ts: u32,
    pub received_at: tokio::time::Instant,
    pub payload: Bytes,
}

pub(crate) type TapRegistry = Arc<DashMap<String, Arc<RoomTap>>>;

pub(crate) fn room_tap(registry: &TapRegistry, room_id: &str) -> Arc<RoomTap> {
    Arc::clone(&registry.entry(room_id.to_owned()).or_default())
}

#[inline]
pub(crate) fn tap_audio(
    tap: &RoomTap,
    from: ParticipantId,
    ssrc: u32,
    rtp_ts: u32,
    payload: &Bytes,
    now: std::time::Instant,
) -> bool {
    tap.offer(|| TappedPacket {
        from,
        ssrc,
        rtp_ts,
        received_at: tokio::time::Instant::from_std(now),
        payload: payload.clone(),
    })
}

#[cfg(feature = "recording")]
pub(crate) const TAP_CAPACITY: usize = 4096;

#[cfg(feature = "recording")]
pub(crate) struct RosterSnapshot {
    pub at: tokio::time::Instant,
    pub participants: Vec<ParticipantStatus>,
}

#[cfg(feature = "recording")]
pub(crate) enum IngestMsg {
    Packet(TappedPacket),
    Roster(RosterSnapshot),
}

#[cfg(feature = "recording")]
#[derive(Default)]
pub(crate) struct TapDrops {
    total: AtomicU64,
    by_participant: RwLock<HashMap<ParticipantId, u64>>,
    degraded: AtomicBool,
    notify: Notify,
}

#[cfg(feature = "recording")]
impl TapDrops {
    pub(crate) fn record(&self, from: ParticipantId) -> u64 {
        *self
            .by_participant
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(from)
            .or_default() += 1;
        self.degrade();
        self.total.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn degrade(&self) {
        if !self.degraded.swap(true, Ordering::Relaxed) {
            self.notify.notify_one();
        }
    }

    pub(crate) async fn degraded(&self) {
        self.notify.notified().await;
    }

    pub(crate) fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub(crate) fn of(&self, participant: ParticipantId) -> u64 {
        self.by_participant
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&participant)
            .copied()
            .unwrap_or(0)
    }
}

#[cfg(feature = "recording")]
enum Offered {
    Sent,
    Dropped(Option<(Arc<str>, u64)>),
    Closed,
}

#[cfg(feature = "recording")]
pub(crate) struct TapSender {
    tx: mpsc::Sender<IngestMsg>,
    drops: Arc<TapDrops>,
    room_id: Arc<str>,
}

#[cfg(feature = "recording")]
impl TapSender {
    pub(crate) fn new(tx: mpsc::Sender<IngestMsg>, drops: Arc<TapDrops>, room_id: &str) -> Self {
        Self {
            tx,
            drops,
            room_id: Arc::from(room_id),
        }
    }

    fn send(&self, packet: TappedPacket) -> Offered {
        let from = packet.from;
        match self.tx.try_send(IngestMsg::Packet(packet)) {
            Ok(()) => Offered::Sent,
            Err(TrySendError::Closed(_)) => Offered::Closed,
            Err(TrySendError::Full(_)) => {
                let previous = self.drops.record(from);
                let dropped = previous + 1;
                let log = previous == 0 || dropped.is_multiple_of(1000);
                Offered::Dropped(log.then(|| (Arc::clone(&self.room_id), dropped)))
            }
        }
    }
}

#[cfg(feature = "recording")]
#[derive(Default)]
pub(crate) struct RoomTap {
    active: AtomicBool,
    sender: Mutex<Option<TapSender>>,
}

#[cfg(feature = "recording")]
impl RoomTap {
    #[inline]
    pub(crate) fn offer(&self, packet: impl FnOnce() -> TappedPacket) -> bool {
        if !self.active.load(Ordering::Relaxed) {
            return false;
        }
        let offered = {
            let mut slot = self.lock();
            let Some(sender) = slot.as_ref() else {
                return false;
            };
            let offered = sender.send(packet());
            if let Offered::Closed = offered {
                self.active.store(false, Ordering::Relaxed);
                slot.take();
            }
            offered
        };
        match offered {
            Offered::Dropped(Some((room, dropped))) => {
                let room = &*room;
                warn!(room, dropped, "recording tap full, audio packet dropped");
                true
            }
            Offered::Dropped(None) => true,
            Offered::Sent | Offered::Closed => false,
        }
    }

    pub(crate) fn install(&self, sender: TapSender) -> bool {
        let mut slot = self.lock();
        if slot.is_some() {
            return false;
        }
        *slot = Some(sender);
        self.active.store(true, Ordering::Relaxed);
        true
    }

    pub(crate) fn clear(&self) {
        let mut slot = self.lock();
        self.active.store(false, Ordering::Relaxed);
        slot.take();
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn degrade(&self) {
        if let Some(sender) = self.lock().as_ref() {
            sender.drops.degrade();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<TapSender>> {
        self.sender.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(not(feature = "recording"))]
#[derive(Default)]
pub(crate) struct RoomTap;

#[cfg(not(feature = "recording"))]
impl RoomTap {
    #[inline(always)]
    pub(crate) fn offer(&self, _: impl FnOnce() -> TappedPacket) -> bool {
        false
    }

    pub(crate) fn is_active(&self) -> bool {
        false
    }
}

#[cfg(all(test, feature = "recording"))]
mod tests {
    use super::*;
    use std::time::Duration;

    fn pid(n: u128) -> ParticipantId {
        ParticipantId::new(uuid::Uuid::from_u128(n))
    }

    fn packet() -> TappedPacket {
        TappedPacket {
            from: pid(7),
            ssrc: 42,
            rtp_ts: 960,
            received_at: tokio::time::Instant::now(),
            payload: Bytes::from_static(b"opus"),
        }
    }

    fn installed(capacity: usize) -> (RoomTap, mpsc::Receiver<IngestMsg>, Arc<TapDrops>) {
        let tap = RoomTap::default();
        let (tx, rx) = mpsc::channel(capacity);
        let drops = Arc::new(TapDrops::default());
        assert!(tap.install(TapSender::new(tx, Arc::clone(&drops), "room")));
        (tap, rx, drops)
    }

    #[test]
    fn inactive_tap_never_builds_the_packet() {
        let tap = RoomTap::default();
        let built = AtomicBool::new(false);
        tap.offer(|| {
            built.store(true, Ordering::Relaxed);
            packet()
        });
        assert!(!built.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn active_tap_forwards_audio() {
        let (tap, mut rx, _) = installed(8);
        let sent = packet();
        let (at, payload) = (sent.received_at, sent.payload.clone());
        tap.offer(|| sent);
        match rx.try_recv() {
            Ok(IngestMsg::Packet(p)) => {
                assert_eq!(p.from, pid(7));
                assert_eq!(p.ssrc, 42);
                assert_eq!(p.rtp_ts, 960);
                assert_eq!(p.received_at, at);
                assert_eq!(p.payload, payload);
            }
            _ => panic!("expected a tapped packet"),
        }
    }

    #[tokio::test]
    async fn full_tap_counts_drops_without_blocking() {
        let (tap, _rx, dropped) = installed(1);
        let offered = tokio::time::timeout(Duration::from_millis(100), async {
            for _ in 0..3 {
                tap.offer(packet);
            }
        })
        .await;
        assert!(offered.is_ok());
        assert_eq!(dropped.total(), 2);
    }

    #[tokio::test]
    async fn drops_are_counted_per_participant_and_degrade_once() {
        let (tap, _rx, drops) = installed(1);
        let from = |n| {
            move || TappedPacket {
                from: pid(n),
                ..packet()
            }
        };
        tap.offer(from(1));
        tap.offer(from(1));
        tap.offer(from(2));
        tap.offer(from(2));
        tap.offer(from(2));
        assert_eq!((drops.of(pid(1)), drops.of(pid(2))), (1, 3));
        assert_eq!(drops.total(), 4);
        let first = tokio::time::timeout(Duration::from_millis(100), drops.degraded()).await;
        assert!(first.is_ok());
        let second = tokio::time::timeout(Duration::from_millis(100), drops.degraded()).await;
        assert!(second.is_err());
    }

    #[tokio::test]
    async fn offer_reports_whether_the_packet_was_dropped() {
        let (tap, _rx, _) = installed(1);
        assert!(!tap.offer(packet));
        assert!(tap.offer(packet));
        assert!(!RoomTap::default().offer(packet));
    }

    #[tokio::test]
    async fn clear_closes_the_channel() {
        let (tap, mut rx, _) = installed(8);
        tap.clear();
        assert!(!tap.is_active());
        assert!(rx.recv().await.is_none());
    }

    #[test]
    fn closed_channel_deactivates_the_tap() {
        let (tap, rx, _) = installed(8);
        drop(rx);
        tap.offer(packet);
        assert!(!tap.is_active());
        let (tx, _rx) = mpsc::channel(8);
        assert!(tap.install(TapSender::new(tx, Arc::new(TapDrops::default()), "room")));
    }

    #[test]
    fn second_install_is_refused() {
        let (tap, _rx, _) = installed(8);
        let (tx, _rx2) = mpsc::channel(8);
        assert!(!tap.install(TapSender::new(tx, Arc::new(TapDrops::default()), "room")));
        assert!(tap.is_active());
    }

    #[test]
    fn registry_shares_one_tap_per_room() {
        let registry = TapRegistry::default();
        assert!(Arc::ptr_eq(
            &room_tap(&registry, "a"),
            &room_tap(&registry, "a")
        ));
        assert!(!Arc::ptr_eq(
            &room_tap(&registry, "a"),
            &room_tap(&registry, "b")
        ));
    }
}
