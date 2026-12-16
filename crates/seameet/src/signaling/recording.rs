use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::domain::{ParticipantId, RecordingId, Role};
use crate::signaling::engine::{Room, SignalingState};
use crate::signaling::message::{RecordingStopReason, RoomRecording, SdpMessage};

#[cfg_attr(not(feature = "recording"), allow(dead_code))]
pub(crate) const RECORDING_REQUEST_CAP: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordingAction {
    Start,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordingRequest {
    pub room_id: String,
    pub by: ParticipantId,
    pub action: RecordingAction,
}

#[derive(Debug)]
pub(crate) struct RoomRecordingState {
    pub id: RecordingId,
    pub started: Instant,
}

#[cfg_attr(not(feature = "recording"), allow(dead_code))]
fn error_json(code: u16, message: &str) -> Option<String> {
    serde_json::to_string(&SdpMessage::Error {
        code,
        message: message.to_owned(),
    })
    .ok()
}

#[cfg_attr(not(feature = "recording"), allow(dead_code))]
impl SignalingState {
    pub(crate) fn set_recording_requests(&mut self, tx: mpsc::Sender<RecordingRequest>) {
        self.recording_requests = Some(tx);
    }

    /// The caller must check `is_recording` first: an active recording is replaced.
    pub(crate) fn mark_recording(
        &mut self,
        room_id: &str,
        id: RecordingId,
        started: Instant,
    ) -> bool {
        let Some(room) = self.room_mut(room_id) else {
            return false;
        };
        room.recording = Some(RoomRecordingState { id, started });
        if let Some(recording) = room.recording_snapshot(Instant::now()) {
            let msg = SdpMessage::RecordingStarted {
                room_id: room_id.to_owned(),
                recording,
            };
            if let Ok(json) = serde_json::to_string(&msg) {
                room.broadcast_all(&json);
            }
        }
        true
    }

    pub(crate) fn unmark_recording(
        &mut self,
        room_id: &str,
        id: RecordingId,
        reason: RecordingStopReason,
    ) -> bool {
        let Some(room) = self.room_mut(room_id) else {
            return false;
        };
        if room.recording.as_ref().is_none_or(|r| r.id != id) {
            return false;
        }
        room.recording = None;
        let msg = SdpMessage::RecordingStopped {
            room_id: room_id.to_owned(),
            recording_id: id,
            reason,
        };
        if let Ok(json) = serde_json::to_string(&msg) {
            room.broadcast_all(&json);
        }
        true
    }

    pub(crate) fn notify_hosts(&self, room_id: &str, code: u16, message: &str) {
        let Some(room) = self.room(room_id) else {
            return;
        };
        let Some(json) = error_json(code, message) else {
            return;
        };
        for member in room.members.values().filter(|m| m.role == Role::Host) {
            member.send(&json);
        }
    }

    pub(crate) fn send_error_to(&self, id: &ParticipantId, code: u16, message: &str) {
        let Some((sink, _)) = self.connections.get(id) else {
            return;
        };
        if let Some(json) = error_json(code, message) {
            sink.send(json);
        }
    }
}

impl Room {
    pub(crate) fn recording_snapshot(&self, now: Instant) -> Option<RoomRecording> {
        self.recording.as_ref().map(|r| RoomRecording {
            recording_id: r.id,
            elapsed_ms: u64::try_from(now.saturating_duration_since(r.started).as_millis())
                .unwrap_or(u64::MAX),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::mpsc::error::TryRecvError;
    use tokio::sync::RwLock;
    use tokio::time::{advance, timeout};

    use super::*;
    use crate::domain::Admission;
    use crate::signaling::engine::tests::{Client, FixedAdmission};
    use crate::signaling::engine::NoopHooks;

    const ROOM: &str = "r";

    fn state() -> Arc<RwLock<SignalingState>> {
        Arc::new(RwLock::new(SignalingState::new()))
    }

    fn send(client: &Client, msg: &SdpMessage) {
        client
            .input
            .send(serde_json::to_string(msg).unwrap())
            .unwrap();
    }

    async fn joined(state: &Arc<RwLock<SignalingState>>, role: Role) -> (Client, ParticipantId) {
        let pid = ParticipantId::random();
        let mut client = Client::connect(
            state,
            FixedAdmission(Admission::identified(pid).with_role(role)),
        );
        send(
            &client,
            &SdpMessage::Join {
                participant: pid,
                room_id: ROOM.to_owned(),
                display_name: None,
                token: None,
                protocol: None,
            },
        );
        loop {
            if let SdpMessage::RoomStatus { participants, .. } = client.next().await {
                if participants.iter().any(|p| p.id == pid) {
                    break;
                }
            }
        }
        (client, pid)
    }

    fn start(client: &Client, pid: ParticipantId) {
        send(
            client,
            &SdpMessage::StartRecording {
                from: pid,
                room_id: ROOM.to_owned(),
            },
        );
    }

    fn stop(client: &Client, pid: ParticipantId) {
        send(
            client,
            &SdpMessage::StopRecording {
                from: pid,
                room_id: ROOM.to_owned(),
            },
        );
    }

    async fn error(client: &mut Client) -> (u16, String) {
        loop {
            if let SdpMessage::Error { code, message } = client.next().await {
                return (code, message);
            }
        }
    }

    async fn recording_status(client: &mut Client) -> Option<RoomRecording> {
        loop {
            if let SdpMessage::RoomStatus { recording, .. } = client.next().await {
                return recording;
            }
        }
    }

    fn no_error_pending(client: &mut Client) -> bool {
        while let Ok(raw) = client.output.try_recv() {
            if matches!(
                serde_json::from_str::<SdpMessage>(&raw),
                Ok(SdpMessage::Error { .. })
            ) {
                return false;
            }
        }
        true
    }

    fn mute(client: &Client, pid: ParticipantId) {
        send(
            client,
            &SdpMessage::MuteAudio {
                from: pid,
                room_id: ROOM.to_owned(),
            },
        );
    }

    #[tokio::test]
    async fn member_cannot_start_or_stop_recording() {
        let state = state();
        let (tx, mut rx) = mpsc::channel(RECORDING_REQUEST_CAP);
        state.write().await.set_recording_requests(tx);
        let (mut member, pid) = joined(&state, Role::Member).await;
        start(&member, pid);
        stop(&member, pid);
        for _ in 0..2 {
            assert_eq!(
                error(&mut member).await,
                (403, "recording: host role required".to_owned())
            );
        }
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn host_request_reaches_the_recorder() {
        let state = state();
        let (tx, mut rx) = mpsc::channel(RECORDING_REQUEST_CAP);
        state.write().await.set_recording_requests(tx);
        let (mut host, pid) = joined(&state, Role::Host).await;
        start(&host, pid);
        let request = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("closed");
        assert_eq!(
            request,
            RecordingRequest {
                room_id: ROOM.to_owned(),
                by: pid,
                action: RecordingAction::Start,
            }
        );
        stop(&host, pid);
        let request = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout")
            .expect("closed");
        assert_eq!(request.action, RecordingAction::Stop);
        assert!(no_error_pending(&mut host));
    }

    #[tokio::test]
    async fn host_request_without_recorder_is_501() {
        let state = state();
        let (mut host, pid) = joined(&state, Role::Host).await;
        start(&host, pid);
        assert_eq!(
            error(&mut host).await,
            (501, "recording: not available on this server".to_owned())
        );

        let (tx, rx) = mpsc::channel(RECORDING_REQUEST_CAP);
        state.write().await.set_recording_requests(tx);
        drop(rx);
        stop(&host, pid);
        assert_eq!(
            error(&mut host).await,
            (501, "recording: not available on this server".to_owned())
        );
    }

    #[tokio::test]
    async fn full_request_queue_answers_503() {
        let state = state();
        let (tx, _rx) = mpsc::channel(1);
        state.write().await.set_recording_requests(tx);
        let (mut host, pid) = joined(&state, Role::Host).await;
        start(&host, pid);
        start(&host, pid);
        assert_eq!(
            error(&mut host).await,
            (503, "recording: busy, try again".to_owned())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn marked_recording_is_listed_for_late_joiners() {
        let state = state();
        let (mut a, _) = joined(&state, Role::Host).await;
        let id = RecordingId::random();
        assert!(state.write().await.mark_recording(ROOM, id, Instant::now()));
        let recording = loop {
            if let SdpMessage::RecordingStarted { recording, .. } = a.next().await {
                break recording;
            }
        };
        assert_eq!(recording.recording_id, id);
        assert_eq!(recording.elapsed_ms, 0);

        advance(Duration::from_secs(120)).await;

        let pid = ParticipantId::random();
        let mut b = Client::connect(&state, NoopHooks);
        send(
            &b,
            &SdpMessage::Join {
                participant: pid,
                room_id: ROOM.to_owned(),
                display_name: None,
                token: None,
                protocol: None,
            },
        );
        let recording = recording_status(&mut b).await.expect("recording listed");
        assert_eq!(recording.recording_id, id);
        assert!(recording.elapsed_ms >= 120_000);
    }

    #[tokio::test]
    async fn mark_without_room_is_refused() {
        let state = state();
        assert!(!state
            .write()
            .await
            .mark_recording(ROOM, RecordingId::random(), Instant::now()));
    }

    #[tokio::test]
    async fn unmark_broadcasts_and_clears_status() {
        let state = state();
        let (mut a, a_id) = joined(&state, Role::Host).await;
        let id = RecordingId::random();
        assert!(state.write().await.mark_recording(ROOM, id, Instant::now()));
        assert!(state
            .write()
            .await
            .unmark_recording(ROOM, id, RecordingStopReason::Stopped));
        let (recording_id, reason) = loop {
            if let SdpMessage::RecordingStopped {
                recording_id,
                reason,
                ..
            } = a.next().await
            {
                break (recording_id, reason);
            }
        };
        assert_eq!(recording_id, id);
        assert_eq!(reason, RecordingStopReason::Stopped);
        mute(&a, a_id);
        assert_eq!(recording_status(&mut a).await, None);
    }

    #[tokio::test]
    async fn unmark_with_another_id_is_ignored() {
        let state = state();
        let (mut a, a_id) = joined(&state, Role::Host).await;
        let id = RecordingId::random();
        assert!(state.write().await.mark_recording(ROOM, id, Instant::now()));
        assert!(!state.write().await.unmark_recording(
            ROOM,
            RecordingId::random(),
            RecordingStopReason::Stopped
        ));
        mute(&a, a_id);
        let recording = loop {
            match a.next().await {
                SdpMessage::RecordingStopped { .. } => panic!("unexpected recording_stopped"),
                SdpMessage::RoomStatus { recording, .. } => break recording,
                _ => {}
            }
        };
        assert_eq!(recording.map(|r| r.recording_id), Some(id));
    }

    #[tokio::test]
    async fn notify_hosts_reaches_hosts_only() {
        let state = state();
        let (mut host, _) = joined(&state, Role::Host).await;
        let (mut member, _) = joined(&state, Role::Member).await;
        state
            .read()
            .await
            .notify_hosts(ROOM, 424, "recording: failed");
        assert_eq!(
            error(&mut host).await,
            (424, "recording: failed".to_owned())
        );
        assert!(no_error_pending(&mut member));
    }

    #[tokio::test]
    async fn send_error_to_reaches_one_participant() {
        let state = state();
        let (mut host, host_id) = joined(&state, Role::Host).await;
        let (mut member, _) = joined(&state, Role::Member).await;
        state.read().await.send_error_to(&host_id, 500, "boom");
        assert_eq!(error(&mut host).await, (500, "boom".to_owned()));
        assert!(no_error_pending(&mut member));
    }
}
