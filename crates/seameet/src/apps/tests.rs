use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::sync::{mpsc, RwLock};
use tokio::time::{sleep, timeout};

use super::identity::verify_announcement;
use super::test_client::{app_public, seal_frame, TestClient};
use super::{AttachedApp, Fingerprint, SystemApps, SystemIdentityKey};
use crate::domain::{AppSpec, ParticipantId, Role};
use crate::server::tests::mock_connection;
use crate::server::{SeaMeetServer, SeaMeetServerBuilder};
use crate::signaling::apps::KeyAnnouncement;
use crate::signaling::engine::{dispatch, SignalingState, WsSink};
use crate::signaling::SdpMessage;

pub(crate) const ROOM: &str = "r";
pub(crate) const OPUS: &[u8] = b"opus payload";

pub(crate) struct Peer {
    pub(crate) client: TestClient,
    input: mpsc::UnboundedSender<String>,
    output: mpsc::Receiver<String>,
    pub(crate) seen: Vec<SdpMessage>,
}

impl Peer {
    pub(crate) async fn join(server: &SeaMeetServer) -> Self {
        Self::join_with(server, None).await
    }

    pub(crate) async fn join_with(server: &SeaMeetServer, token: Option<&str>) -> Self {
        let handler = server.connection_handler();
        let (conn, input, output) = mock_connection();
        tokio::spawn(async move { handler.handle(conn).await });
        let mut peer = Self {
            client: TestClient::new(ParticipantId::random()),
            input,
            output,
            seen: Vec::new(),
        };
        peer.send(&SdpMessage::Join {
            participant: peer.id(),
            room_id: ROOM.into(),
            display_name: None,
            token: token.map(str::to_owned),
            protocol: None,
        });
        peer.until(|m| matches!(m, SdpMessage::Ready { .. }).then_some(()))
            .await;
        peer
    }

    pub(crate) fn id(&self) -> ParticipantId {
        self.client.id
    }

    pub(crate) fn send(&self, msg: &SdpMessage) {
        self.input
            .send(serde_json::to_string(msg).unwrap())
            .unwrap();
    }

    pub(crate) fn announce(&self) {
        self.send(&self.client.announce(ROOM));
    }

    pub(crate) async fn next(&mut self) -> SdpMessage {
        loop {
            let raw = timeout(Duration::from_secs(2), self.output.recv())
                .await
                .expect("timed out waiting for a message")
                .expect("connection closed");
            if let Ok(msg) = serde_json::from_str::<SdpMessage>(&raw) {
                self.seen.push(msg.clone());
                return msg;
            }
        }
    }

    pub(crate) async fn until<T>(&mut self, mut f: impl FnMut(&SdpMessage) -> Option<T>) -> T {
        loop {
            if let Some(found) = f(&self.next().await) {
                return found;
            }
        }
    }

    pub(crate) async fn app_key(&mut self, app: ParticipantId) -> KeyAnnouncement {
        self.until(|m| app_announcement(m, app)).await
    }

    pub(crate) async fn flush(&mut self) {
        let id = self.id();
        self.send(&SdpMessage::MuteAudio {
            from: id,
            room_id: ROOM.into(),
        });
        self.until(|m| match m {
            SdpMessage::RoomStatus { participants, .. } => participants
                .iter()
                .any(|p| p.id == id && p.audio_muted)
                .then_some(()),
            _ => None,
        })
        .await;
    }
}

pub(crate) fn app_announcement(msg: &SdpMessage, app: ParticipantId) -> Option<KeyAnnouncement> {
    match msg {
        SdpMessage::E2eePublicKey {
            from,
            public_key,
            identity_key,
            signature,
            ..
        } if *from == app => Some(KeyAnnouncement {
            public_key: public_key.clone(),
            identity_key: identity_key.clone(),
            signature: signature.clone(),
        }),
        _ => None,
    }
}

pub(crate) async fn server(
    configure: impl FnOnce(SeaMeetServerBuilder) -> SeaMeetServerBuilder,
) -> SeaMeetServer {
    configure(
        SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins(),
    )
    .build()
    .await
    .unwrap()
}

fn spec() -> AppSpec {
    AppSpec::new("Recorder", "Transcript").unwrap()
}

async fn attach(server: &SeaMeetServer) -> AttachedApp {
    server.system_apps().attach(ROOM, spec()).await.unwrap()
}

#[tokio::test]
async fn attached_app_decrypts_a_participant_audio_frame() {
    let server = server(|b| b).await;
    let mut a = Peer::join(&server).await;
    a.announce();
    let mut app = attach(&server).await;
    let mut decryptor = app.take_decryptor().unwrap();
    assert!(app.take_decryptor().is_none());
    assert_eq!(app.room_id(), ROOM);
    let attached = a
        .until(|m| match m {
            SdpMessage::AppAttached { app, .. } => Some(app.clone()),
            _ => None,
        })
        .await;
    assert_eq!(attached.id, app.id());
    assert_eq!(attached.name, "Recorder");
    let announcement = a.app_key(app.id()).await;
    let verified = verify_announcement(app.id(), &announcement).unwrap();
    assert_eq!(
        Fingerprint::of_identity_key(&STANDARD.decode(&*verified.identity_key).unwrap()),
        server.system_identity_fingerprint()
    );
    let raw = [7u8; 32];
    a.send(&SdpMessage::E2eeSenderKey {
        from: a.id(),
        to: app.id(),
        room_id: ROOM.into(),
        encrypted_key: a
            .client
            .wrap_sender_key(&app_public(&announcement.public_key), &raw),
        key_id: 0,
    });
    timeout(Duration::from_secs(2), async {
        while !decryptor.has_key(a.id()) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sender key never installed");
    let frame = seal_frame(&raw, 0, a.id(), 1, &[], OPUS);
    assert_eq!(decryptor.decrypt(a.id(), &frame).unwrap(), OPUS);
}

#[tokio::test]
async fn a_missed_sender_key_is_asked_for_again() {
    let server = server(|b| b).await;
    let mut a = Peer::join(&server).await;
    a.announce();
    let mut b = Peer::join(&server).await;
    let mut app = attach(&server).await;
    let mut decryptor = app.take_decryptor().unwrap();
    let announcement = a.app_key(app.id()).await;
    let app_key = app_public(&announcement.public_key);
    let send_key = |a: &Peer, key_id: u32, raw: &[u8; 32]| {
        a.send(&SdpMessage::E2eeSenderKey {
            from: a.id(),
            to: app.id(),
            room_id: ROOM.into(),
            encrypted_key: a.client.wrap_sender_key(&app_key, raw),
            key_id,
        });
    };
    send_key(&a, 0, &[7; 32]);
    let rotated = seal_frame(&[8; 32], 1, a.id(), 1, &[], OPUS);
    timeout(Duration::from_secs(2), async {
        while !decryptor.has_key(a.id()) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sender key never installed");
    assert_eq!(
        decryptor.decrypt(a.id(), &rotated),
        Err(crate::apps::FrameError::UnknownKeyId(1))
    );

    decryptor.request_key(a.id());
    let again = a.app_key(app.id()).await;
    assert_eq!(again, announcement);
    send_key(&a, 1, &[8; 32]);
    timeout(Duration::from_secs(2), async {
        while decryptor.decrypt(a.id(), &rotated).is_err() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rotated sender key never installed");
    b.flush().await;
    assert!(b
        .seen
        .iter()
        .all(|m| app_announcement(m, app.id()).is_none()));
}

#[tokio::test]
async fn late_joiner_receives_the_app_key_unicast() {
    let server = server(|b| b).await;
    let mut a = Peer::join(&server).await;
    a.announce();
    let app = attach(&server).await;
    a.app_key(app.id()).await;
    let mut b = Peer::join(&server).await;
    b.announce();
    b.app_key(app.id()).await;
    a.flush().await;
    assert_eq!(
        a.seen
            .iter()
            .filter_map(|m| app_announcement(m, app.id()))
            .count(),
        1
    );
}

#[tokio::test]
async fn app_is_never_a_participant() {
    let server = server(|b| b.max_room_members(2)).await;
    let mut a = Peer::join(&server).await;
    let app = attach(&server).await;
    a.until(|m| matches!(m, SdpMessage::AppAttached { .. }).then_some(()))
        .await;
    a.seen.clear();
    let mut b = Peer::join(&server).await;
    a.flush().await;
    b.flush().await;
    let mut statuses = 0;
    for msg in a.seen.iter().chain(&b.seen) {
        if let SdpMessage::RoomStatus {
            participants, apps, ..
        } = msg
        {
            statuses += 1;
            assert!(participants.iter().all(|p| p.id != app.id()));
            assert_eq!(apps.len(), 1);
            assert_eq!(apps[0].id, app.id());
        }
    }
    assert!(statuses >= 2);
}

#[tokio::test]
async fn dropping_the_handle_detaches() {
    let server = server(|b| b).await;
    let mut a = Peer::join(&server).await;
    let app = attach(&server).await;
    let id = app.id();
    a.until(|m| matches!(m, SdpMessage::AppAttached { .. }).then_some(()))
        .await;
    drop(app);
    let detached = timeout(
        Duration::from_secs(1),
        a.until(|m| match m {
            SdpMessage::AppDetached { app_id, .. } => Some(*app_id),
            _ => None,
        }),
    )
    .await
    .expect("app_detached not received");
    assert_eq!(detached, id);
}

#[tokio::test]
async fn detach_after_the_room_closed_returns() {
    let server = server(|b| b).await;
    let a = Peer::join(&server).await;
    let app = attach(&server).await;
    let apps = server.system_apps();
    drop(a);
    timeout(Duration::from_secs(2), async {
        while apps.state.read().await.room(ROOM).is_some() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("room never closed");
    timeout(Duration::from_secs(1), app.detach())
        .await
        .expect("detach did not return");
}

#[tokio::test]
async fn app_reports_it_was_dropped_with_the_room() {
    let server = server(|b| b).await;
    let a = Peer::join(&server).await;
    let mut app = attach(&server).await;
    let decryptor = app.take_decryptor().unwrap();
    assert!(app.is_attached());
    assert!(!decryptor.is_detached());
    drop(a);
    timeout(Duration::from_secs(2), async {
        while app.is_attached() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("app never reported detached");
    assert!(decryptor.is_detached());
}

#[tokio::test]
async fn injected_identity_key_sets_the_fingerprint() {
    let secret = [0x11; 32];
    let server =
        server(|b| b.system_identity_key(SystemIdentityKey::from_secret_bytes(&secret).unwrap()))
            .await;
    assert_eq!(
        server.system_identity_fingerprint(),
        SystemIdentityKey::from_secret_bytes(&secret)
            .unwrap()
            .fingerprint()
    );
    let mut a = Peer::join(&server).await;
    a.announce();
    let first = attach(&server).await;
    let second = attach(&server).await;
    let mut keys = HashMap::new();
    while keys.len() < 2 {
        let msg = a.next().await;
        for id in [first.id(), second.id()] {
            if let Some(key) = app_announcement(&msg, id) {
                keys.insert(id, key);
            }
        }
    }
    let (one, two) = (&keys[&first.id()], &keys[&second.id()]);
    assert!(one.identity_key.is_some());
    assert_eq!(one.identity_key, two.identity_key);
    assert_ne!(one.public_key, two.public_key);
}

async fn deliver(
    state: &Arc<RwLock<SignalingState>>,
    sink: &WsSink,
    from: ParticipantId,
    msg: &SdpMessage,
) {
    let raw = serde_json::to_string(msg).unwrap();
    dispatch(msg, &raw, from, Role::Member, sink, state, 0, 25).await;
}

#[tokio::test]
async fn missed_announcement_is_resent_after_the_peer_ratchets() {
    let state = Arc::new(RwLock::new(SignalingState::new()));
    let apps = SystemApps::new(Arc::clone(&state), SystemIdentityKey::generate());
    let mut client = TestClient::new(ParticipantId::random());
    let (sink, mut output) = WsSink::channel(8);
    let join = SdpMessage::Join {
        participant: client.id,
        room_id: ROOM.into(),
        display_name: None,
        token: None,
        protocol: None,
    };
    deliver(&state, &sink, client.id, &join).await;
    deliver(&state, &sink, client.id, &client.announce(ROOM)).await;
    while sink.send(String::new()) {}
    let mut app = apps.attach(ROOM, spec()).await.unwrap();
    let mut decryptor = app.take_decryptor().unwrap();
    sleep(Duration::from_millis(200)).await;
    while let Ok(raw) = output.try_recv() {
        let msg = serde_json::from_str::<SdpMessage>(&raw).ok();
        assert!(msg.and_then(|m| app_announcement(&m, app.id())).is_none());
    }
    client.rotate_ecdh();
    deliver(&state, &sink, client.id, &client.announce(ROOM)).await;
    let announcement = timeout(Duration::from_secs(2), async {
        loop {
            let raw = output.recv().await.expect("connection closed");
            let msg = serde_json::from_str::<SdpMessage>(&raw).ok();
            if let Some(found) = msg.and_then(|m| app_announcement(&m, app.id())) {
                return found;
            }
        }
    })
    .await
    .expect("app never re-announced");
    let raw = [9u8; 32];
    let key = SdpMessage::E2eeSenderKey {
        from: client.id,
        to: app.id(),
        room_id: ROOM.into(),
        encrypted_key: client.wrap_sender_key(&app_public(&announcement.public_key), &raw),
        key_id: 0,
    };
    deliver(&state, &sink, client.id, &key).await;
    timeout(Duration::from_secs(2), async {
        while !decryptor.has_key(client.id) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sender key never installed");
    let frame = seal_frame(&raw, 0, client.id, 1, &[], OPUS);
    assert_eq!(decryptor.decrypt(client.id, &frame).unwrap(), OPUS);
}
