use std::collections::HashMap;
use std::sync::Weak;
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::RwLock;

use crate::domain::ParticipantId;
use crate::signaling::SdpMessage;

use super::media::{periodic, SfuPeer};

const ELECTION_PERIOD: Duration = Duration::from_millis(500);
const SPEAKING_THRESHOLD: f32 = 10.0;
const DECAY: f32 = 0.85;
const SMOOTHING: f32 = 0.3;

#[derive(Default)]
pub(crate) struct RoomSpeakers {
    levels: DashMap<ParticipantId, f32>,
}

impl RoomSpeakers {
    pub(crate) fn record(&self, pid: ParticipantId, audio_level: i8) {
        let loudness = (127 + i32::from(audio_level)).clamp(0, 127) as f32;
        let mut level = self.levels.entry(pid).or_insert(0.0);
        *level = SMOOTHING * loudness + (1.0 - SMOOTHING) * *level;
    }

    fn elect(
        &self,
        current: &mut Option<ParticipantId>,
        is_member: impl Fn(&ParticipantId) -> bool,
    ) -> Option<(ParticipantId, u8)> {
        self.levels.retain(|pid, _| is_member(pid));
        if current.is_some_and(|pid| !self.levels.contains_key(&pid)) {
            *current = None;
        }
        let loudest = self
            .levels
            .iter()
            .filter(|entry| *entry.value() > SPEAKING_THRESHOLD)
            .max_by(|a, b| a.value().total_cmp(b.value()))
            .map(|entry| (*entry.key(), *entry.value()));
        self.levels.iter_mut().for_each(|mut level| *level *= DECAY);
        let (speaker, level) = loudest?;
        if *current == Some(speaker) {
            return None;
        }
        *current = Some(speaker);
        Some((speaker, level.min(127.0) as u8))
    }
}

pub(crate) async fn run_election(
    room_id: String,
    speakers: Weak<RoomSpeakers>,
    peers: Weak<RwLock<HashMap<ParticipantId, SfuPeer>>>,
) {
    let mut tick = periodic(ELECTION_PERIOD);
    let mut current = None;
    loop {
        tick.tick().await;
        let (Some(speakers), Some(peers)) = (speakers.upgrade(), peers.upgrade()) else {
            return;
        };
        let members = peers.read().await;
        let Some((speaker, level)) = speakers.elect(&mut current, |pid| members.contains_key(pid))
        else {
            continue;
        };
        let msg = SdpMessage::ActiveSpeaker {
            room_id: room_id.clone(),
            speaker,
            level,
        };
        let Ok(json) = serde_json::to_string(&msg) else {
            continue;
        };
        for peer in members.values() {
            let _ = peer.ws_tx.send(json.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signaling::engine::WsSink;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    const LOUD: i8 = -20;
    const SILENT: i8 = -127;

    fn pid(n: u128) -> ParticipantId {
        ParticipantId::new(uuid::Uuid::from_u128(n))
    }

    fn anyone(_: &ParticipantId) -> bool {
        true
    }

    fn speak(speakers: &RoomSpeakers, loud: ParticipantId, quiet: &[ParticipantId]) {
        for _ in 0..20 {
            speakers.record(loud, LOUD);
            for q in quiet {
                speakers.record(*q, SILENT);
            }
        }
    }

    #[test]
    fn speaker_changes_back_to_an_earlier_speaker() {
        let speakers = RoomSpeakers::default();
        let (a, b) = (pid(1), pid(2));
        let mut current = None;

        speak(&speakers, a, &[b]);
        assert_eq!(speakers.elect(&mut current, anyone).map(|e| e.0), Some(a));
        speak(&speakers, b, &[a]);
        assert_eq!(speakers.elect(&mut current, anyone).map(|e| e.0), Some(b));
        speak(&speakers, a, &[b]);
        assert_eq!(speakers.elect(&mut current, anyone).map(|e| e.0), Some(a));
    }

    #[test]
    fn silence_keeps_the_current_speaker_without_a_new_broadcast() {
        let speakers = RoomSpeakers::default();
        let (a, b) = (pid(1), pid(2));
        let mut current = None;

        speak(&speakers, a, &[b]);
        assert!(speakers.elect(&mut current, anyone).is_some());
        for _ in 0..20 {
            speakers.record(a, SILENT);
            speakers.record(b, SILENT);
        }
        assert_eq!(speakers.elect(&mut current, anyone), None);
        assert_eq!(current, Some(a));
    }

    #[test]
    fn same_speaker_is_not_broadcast_twice() {
        let speakers = RoomSpeakers::default();
        let a = pid(1);
        let mut current = None;

        speak(&speakers, a, &[]);
        assert!(speakers.elect(&mut current, anyone).is_some());
        speak(&speakers, a, &[]);
        assert_eq!(speakers.elect(&mut current, anyone), None);
    }

    #[test]
    fn departed_speaker_can_be_elected_again() {
        let speakers = RoomSpeakers::default();
        let a = pid(1);
        let mut current = None;

        speak(&speakers, a, &[]);
        assert!(speakers.elect(&mut current, anyone).is_some());
        assert_eq!(speakers.elect(&mut current, |pid| *pid != a), None);
        assert_eq!(current, None);
        speak(&speakers, a, &[]);
        assert_eq!(speakers.elect(&mut current, anyone).map(|e| e.0), Some(a));
    }

    #[test]
    fn late_level_from_a_departed_peer_is_never_elected() {
        let speakers = RoomSpeakers::default();
        let (a, b) = (pid(1), pid(2));
        let mut current = None;
        let present = |pid: &ParticipantId| *pid == a;

        speak(&speakers, b, &[a]);
        assert_eq!(speakers.elect(&mut current, present), None);
        assert!(!speakers.levels.contains_key(&b));
        assert_eq!(current, None);
    }

    #[test]
    fn silence_is_never_elected() {
        let speakers = RoomSpeakers::default();
        let mut current = None;
        for _ in 0..20 {
            speakers.record(pid(1), SILENT);
        }
        assert_eq!(speakers.elect(&mut current, anyone), None);
    }

    fn peer() -> (SfuPeer, mpsc::Receiver<String>) {
        let (cmd_tx, _) = mpsc::unbounded_channel();
        let (ws_tx, ws_rx) = WsSink::channel(16);
        let peer = SfuPeer {
            cmd_tx,
            ws_tx,
            gen: 0,
            audio_inflight: Arc::new(AtomicUsize::new(0)),
            video_inflight: Arc::new(AtomicUsize::new(0)),
            udp_inflight: Arc::new(AtomicUsize::new(0)),
            ice_ufrag: Arc::new(std::sync::RwLock::new("u".into())),
        };
        (peer, ws_rx)
    }

    async fn next_speaker(rx: &mut mpsc::Receiver<String>) -> ParticipantId {
        let json = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("no active_speaker")
            .expect("ws closed");
        match serde_json::from_str::<SdpMessage>(&json) {
            Ok(SdpMessage::ActiveSpeaker { speaker, .. }) => speaker,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn room_broadcasts_every_speaker_change_to_every_peer() {
        let (a, b) = (pid(1), pid(2));
        let (peer_a, mut rx_a) = peer();
        let (peer_b, mut rx_b) = peer();
        let peers = Arc::new(RwLock::new(HashMap::from([(a, peer_a), (b, peer_b)])));
        let speakers = Arc::new(RoomSpeakers::default());
        let election = tokio::spawn(run_election(
            "room".to_owned(),
            Arc::downgrade(&speakers),
            Arc::downgrade(&peers),
        ));

        for expected in [a, b, a] {
            let other = if expected == a { b } else { a };
            speak(&speakers, expected, &[other]);
            assert_eq!(next_speaker(&mut rx_a).await, expected);
            assert_eq!(next_speaker(&mut rx_b).await, expected);
        }

        drop(speakers);
        tokio::time::advance(ELECTION_PERIOD).await;
        assert!(election.await.is_ok());
    }
}
