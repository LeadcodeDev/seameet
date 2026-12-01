use std::sync::Arc;

use bytes::Bytes;
use dashmap::DashMap;

use crate::domain::ParticipantId;

#[cfg(feature = "recording")]
use crate::signaling::message::ParticipantStatus;
#[cfg(feature = "recording")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(feature = "recording")]
use std::sync::{Mutex, MutexGuard, PoisonError};
#[cfg(feature = "recording")]
use tokio::sync::mpsc::{self, error::TrySendError};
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
    Stop { at: tokio::time::Instant },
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
    dropped: Arc<AtomicU64>,
    room_id: Arc<str>,
}

#[cfg(feature = "recording")]
impl TapSender {
    pub(crate) fn new(tx: mpsc::Sender<IngestMsg>, dropped: Arc<AtomicU64>, room_id: &str) -> Self {
        Self {
            tx,
            dropped,
            room_id: Arc::from(room_id),
        }
    }

    fn send(&self, msg: IngestMsg) -> Offered {
        match self.tx.try_send(msg) {
            Ok(()) => Offered::Sent,
            Err(TrySendError::Closed(_)) => Offered::Closed,
            Err(TrySendError::Full(_)) => {
                let previous = self.dropped.fetch_add(1, Ordering::Relaxed);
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
            let offered = sender.send(IngestMsg::Packet(packet()));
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

    fn installed(capacity: usize) -> (RoomTap, mpsc::Receiver<IngestMsg>, Arc<AtomicU64>) {
        let tap = RoomTap::default();
        let (tx, rx) = mpsc::channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        assert!(tap.install(TapSender::new(tx, Arc::clone(&dropped), "room")));
        (tap, rx, dropped)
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
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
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
        assert!(tap.install(TapSender::new(tx, Arc::new(AtomicU64::new(0)), "room")));
    }

    #[test]
    fn second_install_is_refused() {
        let (tap, _rx, _) = installed(8);
        let (tx, _rx2) = mpsc::channel(8);
        assert!(!tap.install(TapSender::new(tx, Arc::new(AtomicU64::new(0)), "room")));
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
