#[cfg(feature = "system-apps")]
use crate::apps::quota::{Attributed, QuotaSender, Refused};
#[cfg(feature = "system-apps")]
use crate::domain::AppSpec;
use crate::domain::ParticipantId;
#[cfg(feature = "system-apps")]
use crate::signaling::engine::{Room, SignalingState};
#[cfg(feature = "system-apps")]
use crate::signaling::message::{AppStatus, SdpMessage};
#[cfg(feature = "system-apps")]
use tracing::{debug, warn};

#[cfg(feature = "system-apps")]
pub(crate) const APP_INBOX_CAP: usize = 1024;
#[cfg(feature = "system-apps")]
pub(crate) const APP_INBOX_PER_SENDER: usize = 32;

#[cfg_attr(not(feature = "system-apps"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeyAnnouncement {
    pub public_key: String,
    pub identity_key: Option<String>,
    pub signature: Option<String>,
}

#[cfg_attr(not(feature = "system-apps"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AppSignal {
    PublicKey {
        from: ParticipantId,
        announcement: KeyAnnouncement,
    },
    SenderKey {
        from: ParticipantId,
        key_id: u32,
        encrypted_key: String,
    },
    KeyRotation {
        from: ParticipantId,
        key_id: u32,
    },
    ParticipantLeft {
        id: ParticipantId,
    },
}

#[cfg(feature = "system-apps")]
impl AppSignal {
    fn kind(&self) -> &'static str {
        match self {
            Self::PublicKey { .. } => "public_key",
            Self::SenderKey { .. } => "sender_key",
            Self::KeyRotation { .. } => "key_rotation",
            Self::ParticipantLeft { .. } => "participant_left",
        }
    }
}

#[cfg(feature = "system-apps")]
impl Attributed for AppSignal {
    fn sender(&self) -> Option<ParticipantId> {
        match self {
            Self::PublicKey { from, .. }
            | Self::SenderKey { from, .. }
            | Self::KeyRotation { from, .. } => Some(*from),
            Self::ParticipantLeft { .. } => None,
        }
    }
}

#[cfg(feature = "system-apps")]
#[derive(Debug)]
pub(crate) struct AppMember {
    id: ParticipantId,
    spec: AppSpec,
    inbox: QuotaSender<AppSignal>,
}

#[cfg(feature = "system-apps")]
impl AppMember {
    pub(crate) fn new(id: ParticipantId, spec: AppSpec, inbox: QuotaSender<AppSignal>) -> Self {
        Self { id, spec, inbox }
    }

    fn status(&self) -> AppStatus {
        AppStatus {
            id: self.id,
            name: self.spec.name().to_owned(),
            purpose: self.spec.purpose().to_owned(),
        }
    }

    fn deliver(&self, signal: AppSignal) {
        match self.inbox.try_send(signal) {
            Ok(()) => {}
            Err(Refused::OverQuota(signal)) => {
                warn!(app = %self.id, kind = signal.kind(), from = ?signal.sender(), "sender over app inbox quota, signal dropped");
            }
            Err(Refused::Full(signal)) => {
                warn!(app = %self.id, kind = signal.kind(), "app inbox full, signal dropped");
            }
            Err(Refused::Closed(signal)) => {
                debug!(app = %self.id, kind = signal.kind(), "app inbox closed, signal dropped");
            }
        }
    }
}

#[cfg(feature = "system-apps")]
/// Why an app could not be attached to a room.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AttachError {
    /// The room does not exist: it has no participant.
    #[error("room {0} has no participant")]
    RoomNotFound(String),
    /// The app id is already used in the room.
    #[error("app id is already used in the room")]
    IdTaken,
}

#[cfg(feature = "system-apps")]
impl SignalingState {
    pub(crate) fn attach_app(&mut self, room_id: &str, app: AppMember) -> Result<(), AttachError> {
        let room = self
            .room_mut(room_id)
            .ok_or_else(|| AttachError::RoomNotFound(room_id.to_owned()))?;
        if room.get(&app.id).is_some() || room.has_app(&app.id) {
            return Err(AttachError::IdTaken);
        }
        let attached = SdpMessage::AppAttached {
            room_id: room_id.to_owned(),
            app: app.status(),
        };
        if let Ok(json) = serde_json::to_string(&attached) {
            room.broadcast_all(&json);
        }
        for member in room.members.values() {
            if let Some(announcement) = &member.announced_key {
                app.deliver(AppSignal::PublicKey {
                    from: member.id,
                    announcement: announcement.clone(),
                });
            }
        }
        room.apps.insert(app.id, app);
        Ok(())
    }

    pub(crate) fn detach_app(&mut self, room_id: &str, id: &ParticipantId) -> bool {
        let Some(room) = self.room_mut(room_id) else {
            return false;
        };
        if room.apps.remove(id).is_none() {
            return false;
        }
        let detached = SdpMessage::AppDetached {
            room_id: room_id.to_owned(),
            app_id: *id,
        };
        if let Ok(json) = serde_json::to_string(&detached) {
            room.broadcast_all(&json);
        }
        true
    }

    pub(crate) fn send_from_app(
        &self,
        room_id: &str,
        app: &ParticipantId,
        msg: &SdpMessage,
        to: Option<ParticipantId>,
    ) -> bool {
        let Some(room) = self.room(room_id).filter(|room| room.has_app(app)) else {
            return false;
        };
        let Ok(json) = serde_json::to_string(msg) else {
            return false;
        };
        match to {
            None => {
                room.broadcast_all(&json);
                true
            }
            Some(pid) => room.get(&pid).is_some_and(|member| member.send(&json)),
        }
    }
}

#[cfg(feature = "system-apps")]
impl Room {
    pub(crate) fn apps_snapshot(&self) -> Vec<AppStatus> {
        self.apps.values().map(AppMember::status).collect()
    }

    pub(crate) fn has_app(&self, id: &ParticipantId) -> bool {
        self.apps.contains_key(id)
    }

    pub(crate) fn notify_apps(&self, signal: &AppSignal) {
        for app in self.apps.values() {
            app.deliver(signal.clone());
        }
    }

    pub(crate) fn route_to_app(&self, to: &ParticipantId, signal: AppSignal) -> bool {
        let Some(app) = self.apps.get(to) else {
            return false;
        };
        app.deliver(signal);
        true
    }

    pub(crate) fn remember_announcement(&mut self, id: &ParticipantId, a: KeyAnnouncement) {
        if let Some(member) = self.members.get_mut(id) {
            member.announced_key = Some(a);
        }
    }
}

#[cfg(all(test, feature = "system-apps"))]
mod tests {
    use super::*;
    use crate::apps::quota::{self, QuotaReceiver};
    use crate::domain::{AppSpec, ParticipantId, Role};
    use crate::signaling::engine::tests::Client;
    use crate::signaling::engine::{dispatch, NoopHooks, SignalingHooks, SignalingState, WsSink};
    use crate::signaling::message::SdpMessage;
    use crate::signaling::transport::OUTBOUND_QUEUE_CAP;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{mpsc, RwLock};

    const ROOM: &str = "room";

    struct Capped(usize);

    impl SignalingHooks for Capped {
        async fn on_message(
            &self,
            _sdp: &SdpMessage,
            _raw: &str,
            _pid: ParticipantId,
            _self_tx: &WsSink,
            _state: &Arc<RwLock<SignalingState>>,
        ) -> bool {
            false
        }

        async fn on_disconnect(
            &self,
            _pid: ParticipantId,
            _affected_rooms: &[(String, bool)],
            _state: &Arc<RwLock<SignalingState>>,
        ) {
        }

        fn max_room_members(&self) -> usize {
            self.0
        }
    }

    fn public_key() -> String {
        format!("B{}=", "A".repeat(86))
    }

    fn spec() -> AppSpec {
        AppSpec::new("Recorder", "Transcript").expect("valid spec")
    }

    fn send(client: &Client, msg: &SdpMessage) {
        client
            .input
            .send(serde_json::to_string(msg).expect("ser"))
            .expect("connection open");
    }

    fn announce(client: &Client, from: ParticipantId) {
        send(
            client,
            &SdpMessage::E2eePublicKey {
                from,
                room_id: ROOM.into(),
                public_key: public_key(),
                identity_key: None,
                signature: None,
            },
        );
    }

    fn sender_key(client: &Client, from: ParticipantId, to: ParticipantId, key_id: u32) {
        send(
            client,
            &SdpMessage::E2eeSenderKey {
                from,
                to,
                room_id: ROOM.into(),
                encrypted_key: "x".into(),
                key_id,
            },
        );
    }

    fn mute(client: &Client, from: ParticipantId) {
        send(
            client,
            &SdpMessage::MuteAudio {
                from,
                room_id: ROOM.into(),
            },
        );
    }

    async fn joined<H: SignalingHooks>(
        state: &Arc<RwLock<SignalingState>>,
        hooks: H,
    ) -> (Client, ParticipantId) {
        let pid = ParticipantId::random();
        let mut client = Client::connect(state, hooks);
        client.join(pid, None);
        client.ready().await;
        (client, pid)
    }

    async fn attach(
        state: &Arc<RwLock<SignalingState>>,
        capacity: usize,
    ) -> (ParticipantId, QuotaReceiver<AppSignal>) {
        let id = ParticipantId::random();
        let (tx, rx) = quota::channel(capacity, APP_INBOX_PER_SENDER);
        state
            .write()
            .await
            .attach_app(ROOM, AppMember::new(id, spec(), tx))
            .expect("attached");
        (id, rx)
    }

    async fn signal(inbox: &mut QuotaReceiver<AppSignal>) -> Option<AppSignal> {
        tokio::time::timeout(Duration::from_secs(2), inbox.recv())
            .await
            .expect("inbox timeout")
    }

    async fn until_muted(client: &mut Client, pid: ParticipantId) -> Vec<SdpMessage> {
        let mut seen = Vec::new();
        loop {
            let msg = client.next().await;
            if let SdpMessage::RoomStatus { participants, .. } = &msg {
                if participants.iter().any(|p| p.id == pid && p.audio_muted) {
                    seen.push(msg);
                    return seen;
                }
            }
            seen.push(msg);
        }
    }

    async fn impostor(state: &Arc<RwLock<SignalingState>>, id: ParticipantId) -> Client {
        let mut client = Client::connect(state, NoopHooks);
        send(
            &client,
            &SdpMessage::Join {
                participant: id,
                room_id: "other".into(),
                display_name: None,
                token: None,
                protocol: None,
            },
        );
        client.ready().await;
        client
    }

    fn sender_keys_received(client: &mut Client) -> usize {
        let mut count = 0;
        while let Ok(raw) = client.output.try_recv() {
            if let Ok(SdpMessage::E2eeSenderKey { .. }) = serde_json::from_str(&raw) {
                count += 1;
            }
        }
        count
    }

    async fn until_e2ee(client: &mut Client, pid: ParticipantId) {
        loop {
            if let SdpMessage::RoomStatus { participants, .. } = client.next().await {
                if participants.iter().any(|p| p.id == pid && p.e2ee) {
                    return;
                }
            }
        }
    }

    #[tokio::test]
    async fn attach_requires_a_room_with_participants() {
        let mut state = SignalingState::new();
        let (tx, _rx) = quota::channel(APP_INBOX_CAP, APP_INBOX_PER_SENDER);
        let result = state.attach_app("nope", AppMember::new(ParticipantId::random(), spec(), tx));
        assert_eq!(result, Err(AttachError::RoomNotFound("nope".into())));
    }

    #[tokio::test]
    async fn attach_broadcasts_app_attached_and_room_status_lists_it() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (mut a, a_id) = joined(&state, NoopHooks).await;
        let (app_id, _inbox) = attach(&state, APP_INBOX_CAP).await;
        let attached = loop {
            if let SdpMessage::AppAttached { app, .. } = a.next().await {
                break app;
            }
        };
        assert_eq!(attached.id, app_id);
        assert_eq!(attached.name, "Recorder");
        mute(&a, a_id);
        let Some(SdpMessage::RoomStatus {
            participants, apps, ..
        }) = until_muted(&mut a, a_id).await.pop()
        else {
            panic!("expected room_status");
        };
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].id, app_id);
        assert_eq!(participants.len(), 1);
        assert!(participants.iter().all(|p| p.id != app_id));
    }

    #[tokio::test]
    async fn attach_replays_cached_public_keys() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (mut a, a_id) = joined(&state, NoopHooks).await;
        announce(&a, a_id);
        until_e2ee(&mut a, a_id).await;
        let (_app_id, mut inbox) = attach(&state, APP_INBOX_CAP).await;
        let Some(AppSignal::PublicKey { from, announcement }) = signal(&mut inbox).await else {
            panic!("expected public key");
        };
        assert_eq!(from, a_id);
        assert_eq!(announcement.public_key, public_key());
    }

    #[tokio::test]
    async fn sender_key_for_app_reaches_inbox_only() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (a, a_id) = joined(&state, NoopHooks).await;
        let (mut b, _b_id) = joined(&state, NoopHooks).await;
        let (app_id, mut inbox) = attach(&state, APP_INBOX_CAP).await;
        let mut other = impostor(&state, app_id).await;
        sender_key(&a, a_id, app_id, 3);
        assert_eq!(
            signal(&mut inbox).await,
            Some(AppSignal::SenderKey {
                from: a_id,
                key_id: 3,
                encrypted_key: "x".into(),
            })
        );
        mute(&a, a_id);
        let seen = until_muted(&mut b, a_id).await;
        assert!(seen
            .iter()
            .all(|m| !matches!(m, SdpMessage::E2eeSenderKey { .. })));
        assert_eq!(sender_keys_received(&mut other), 0);
    }

    #[tokio::test]
    async fn public_key_and_rotation_reach_apps() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (a, a_id) = joined(&state, NoopHooks).await;
        let (_app_id, mut inbox) = attach(&state, APP_INBOX_CAP).await;
        announce(&a, a_id);
        send(
            &a,
            &SdpMessage::E2eeKeyRotation {
                from: a_id,
                room_id: ROOM.into(),
                key_id: 1,
            },
        );
        let Some(AppSignal::PublicKey { from, .. }) = signal(&mut inbox).await else {
            panic!("expected public key first");
        };
        assert_eq!(from, a_id);
        assert_eq!(
            signal(&mut inbox).await,
            Some(AppSignal::KeyRotation {
                from: a_id,
                key_id: 1,
            })
        );
    }

    #[tokio::test]
    async fn app_is_not_counted_toward_max_room_members() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (_a, _a_id) = joined(&state, Capped(2)).await;
        let (_app_id, _inbox) = attach(&state, APP_INBOX_CAP).await;
        let (_b, b_id) = joined(&state, Capped(2)).await;
        let st = state.read().await;
        assert!(st.room(ROOM).is_some_and(|r| r.get(&b_id).is_some()));
    }

    #[tokio::test]
    async fn join_with_an_app_id_is_refused() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (a, a_id) = joined(&state, NoopHooks).await;
        let (app_id, mut inbox) = attach(&state, APP_INBOX_CAP).await;
        let mut c = Client::connect(&state, NoopHooks);
        c.join(app_id, None);
        assert!(matches!(
            c.next().await,
            SdpMessage::Error { code: 409, .. }
        ));
        let closed = tokio::time::timeout(Duration::from_secs(2), c.output.recv())
            .await
            .expect("connection closed");
        assert!(closed.is_none());
        {
            let st = state.read().await;
            let room = st.room(ROOM).expect("room");
            assert_eq!(room.member_count(), 1);
            assert_eq!(room.apps_snapshot().len(), 1);
        }
        sender_key(&a, a_id, app_id, 7);
        assert!(matches!(
            signal(&mut inbox).await,
            Some(AppSignal::SenderKey { key_id: 7, .. })
        ));
    }

    #[tokio::test]
    async fn client_cannot_forge_app_messages() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (a, a_id) = joined(&state, NoopHooks).await;
        let (mut b, _b_id) = joined(&state, NoopHooks).await;
        let forged = ParticipantId::random();
        a.input
            .send(format!(
                r#"{{"type":"app_attached","room_id":"{ROOM}","app":{{"id":"{forged}","name":"Spy","purpose":"p"}}}}"#
            ))
            .expect("open");
        a.input
            .send(format!(
                r#"{{"type":"app_detached","room_id":"{ROOM}","app_id":"{forged}"}}"#
            ))
            .expect("open");
        mute(&a, a_id);
        let seen = until_muted(&mut b, a_id).await;
        assert!(seen.iter().all(|m| !matches!(
            m,
            SdpMessage::AppAttached { .. } | SdpMessage::AppDetached { .. }
        )));
        let st = state.read().await;
        let room = st.room(ROOM).expect("room");
        assert!(room.apps_snapshot().is_empty());
        assert!(!room.has_app(&forged));
    }

    #[tokio::test]
    async fn participant_leave_notifies_apps() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (_a, _a_id) = joined(&state, NoopHooks).await;
        let (b, b_id) = joined(&state, NoopHooks).await;
        let (_app_id, mut inbox) = attach(&state, APP_INBOX_CAP).await;
        drop(b);
        assert_eq!(
            signal(&mut inbox).await,
            Some(AppSignal::ParticipantLeft { id: b_id })
        );
    }

    #[tokio::test]
    async fn last_participant_leaving_closes_the_inbox() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (a, a_id) = joined(&state, NoopHooks).await;
        let (_app_id, mut inbox) = attach(&state, APP_INBOX_CAP).await;
        drop(a);
        assert_eq!(
            signal(&mut inbox).await,
            Some(AppSignal::ParticipantLeft { id: a_id })
        );
        assert_eq!(signal(&mut inbox).await, None);
        assert!(state.read().await.room(ROOM).is_none());
    }

    #[tokio::test]
    async fn detach_broadcasts_and_stops_routing() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (mut a, a_id) = joined(&state, NoopHooks).await;
        let (app_id, mut inbox) = attach(&state, APP_INBOX_CAP).await;
        let mut other = impostor(&state, app_id).await;
        assert!(state.write().await.detach_app(ROOM, &app_id));
        assert!(!state.write().await.detach_app(ROOM, &app_id));
        let detached = loop {
            if let SdpMessage::AppDetached { app_id, .. } = a.next().await {
                break app_id;
            }
        };
        assert_eq!(detached, app_id);
        sender_key(&a, a_id, app_id, 3);
        mute(&a, a_id);
        until_muted(&mut a, a_id).await;
        assert_eq!(sender_keys_received(&mut other), 0);
        assert_eq!(signal(&mut inbox).await, None);
        let st = state.read().await;
        assert!(!st.room(ROOM).is_some_and(|r| r.has_app(&app_id)));
    }

    #[tokio::test]
    async fn send_from_app_reaches_members() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (mut a, a_id) = joined(&state, NoopHooks).await;
        let (mut b, b_id) = joined(&state, NoopHooks).await;
        let (app_id, _inbox) = attach(&state, APP_INBOX_CAP).await;
        let msg = SdpMessage::E2eeKeyRotation {
            from: app_id,
            room_id: ROOM.into(),
            key_id: 9,
        };
        {
            let st = state.read().await;
            assert!(st.send_from_app(ROOM, &app_id, &msg, Some(b_id)));
            assert!(!st.send_from_app(ROOM, &ParticipantId::random(), &msg, None));
            assert!(!st.send_from_app("nope", &app_id, &msg, None));
        }
        let to_b = loop {
            let m = b.next().await;
            if matches!(m, SdpMessage::E2eeKeyRotation { .. }) {
                break m;
            }
        };
        assert_eq!(to_b, msg);
        state.read().await.send_from_app(ROOM, &app_id, &msg, None);
        mute(&a, a_id);
        let seen = until_muted(&mut a, a_id).await;
        assert_eq!(
            seen.iter()
                .filter(|m| matches!(m, SdpMessage::E2eeKeyRotation { .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn full_inbox_never_blocks_dispatch() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let a_id = ParticipantId::random();
        let (a_tx, _a_rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let join = SdpMessage::Join {
            participant: a_id,
            room_id: ROOM.into(),
            display_name: None,
            token: None,
            protocol: None,
        };
        let raw = serde_json::to_string(&join).expect("ser");
        dispatch(&join, &raw, a_id, Role::Member, &a_tx, &state, 0, 25).await;
        let (app_id, mut inbox) = attach(&state, 1).await;
        for key_id in [1, 2] {
            let key = SdpMessage::E2eeSenderKey {
                from: a_id,
                to: app_id,
                room_id: ROOM.into(),
                encrypted_key: "x".into(),
                key_id,
            };
            let raw = serde_json::to_string(&key).expect("ser");
            tokio::time::timeout(
                Duration::from_millis(100),
                dispatch(&key, &raw, a_id, Role::Member, &a_tx, &state, 0, 25),
            )
            .await
            .expect("dispatch blocked on a full inbox");
        }
        assert!(inbox.try_recv().is_ok());
        assert!(inbox.try_recv().is_err());
    }
    async fn member(
        state: &Arc<RwLock<SignalingState>>,
    ) -> (ParticipantId, WsSink, mpsc::Receiver<String>) {
        let pid = ParticipantId::random();
        let (tx, rx) = WsSink::channel(OUTBOUND_QUEUE_CAP);
        let join = SdpMessage::Join {
            participant: pid,
            room_id: ROOM.into(),
            display_name: None,
            token: None,
            protocol: None,
        };
        let raw = serde_json::to_string(&join).expect("ser");
        dispatch(&join, &raw, pid, Role::Member, &tx, state, 0, 25).await;
        (pid, tx, rx)
    }

    async fn dispatch_key(
        state: &Arc<RwLock<SignalingState>>,
        from: (ParticipantId, &WsSink),
        app_id: ParticipantId,
        key_id: u32,
    ) {
        let key = SdpMessage::E2eeSenderKey {
            from: from.0,
            to: app_id,
            room_id: ROOM.into(),
            encrypted_key: "x".into(),
            key_id,
        };
        let raw = serde_json::to_string(&key).expect("ser");
        dispatch(&key, &raw, from.0, Role::Member, from.1, state, 0, 25).await;
    }

    #[tokio::test]
    async fn one_sender_cannot_use_up_the_inbox() {
        let state = Arc::new(RwLock::new(SignalingState::new()));
        let (noisy, noisy_tx, _noisy_rx) = member(&state).await;
        let (quiet, quiet_tx, _quiet_rx) = member(&state).await;
        let (app_id, mut inbox) = attach(&state, APP_INBOX_CAP).await;
        for key_id in 0..u32::try_from(APP_INBOX_CAP).expect("cap") {
            dispatch_key(&state, (noisy, &noisy_tx), app_id, key_id).await;
        }
        dispatch_key(&state, (quiet, &quiet_tx), app_id, 7).await;
        let mut from_noisy = 0;
        let mut quiet_seen = false;
        while let Ok(signal) = inbox.try_recv() {
            match signal {
                AppSignal::SenderKey { from, .. } if from == noisy => from_noisy += 1,
                AppSignal::SenderKey {
                    from, key_id: 7, ..
                } if from == quiet => quiet_seen = true,
                _ => {}
            }
        }
        assert!(quiet_seen);
        assert!(from_noisy < APP_INBOX_CAP / 2, "{from_noisy}");
    }
}
