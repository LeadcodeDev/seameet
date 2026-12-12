use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, RwLock};
use tracing::warn;

use super::agent::{AgentAction, KeyAgent};
use super::frame::KeyEvent;
use super::identity::SystemIdentityKey;
use super::key_exchange::AppEcdhKey;
use super::quota::{QuotaReceiver, QuotaSender, Refused};
use crate::domain::ParticipantId;
use crate::signaling::apps::AppSignal;
use crate::signaling::engine::SignalingState;

pub(crate) const KEY_EVENT_CAP: usize = 1024;
pub(crate) const KEY_EVENTS_PER_SENDER: usize = 32;
pub(crate) const KEY_REQUEST_CAP: usize = 64;

pub(crate) struct Runtime {
    pub state: Arc<RwLock<SignalingState>>,
    pub identity: Arc<SystemIdentityKey>,
    pub room_id: String,
    pub id: ParticipantId,
    pub ecdh: AppEcdhKey,
    pub inbox: QuotaReceiver<AppSignal>,
    pub keys: QuotaSender<KeyEvent>,
    pub key_requests: mpsc::Receiver<ParticipantId>,
    pub stop: oneshot::Receiver<()>,
}

pub(crate) async fn run(rt: Runtime) {
    let Runtime {
        state,
        identity,
        room_id,
        id,
        ecdh,
        mut inbox,
        keys,
        mut key_requests,
        mut stop,
    } = rt;
    let ecdh_public = ecdh.public_raw();
    let mut agent = KeyAgent::new(ecdh);
    loop {
        tokio::select! {
            _ = &mut stop => {
                state.write().await.detach_app(&room_id, &id);
                return;
            }
            signal = inbox.recv() => {
                let Some(signal) = signal else {
                    return;
                };
                for action in agent.on_signal(signal) {
                    match action {
                        AgentAction::Announce { to } => {
                            if !announce(&state, &identity, &room_id, id, &ecdh_public, to).await {
                                agent.announce_failed(to);
                            }
                        }
                        AgentAction::Key(event) => deliver(&keys, event),
                    }
                }
            }
            // A participant answers the app's public key with its current
            // sender key, so announcing again is how a missing key is asked for.
            Some(to) = key_requests.recv() => {
                if !announce(&state, &identity, &room_id, id, &ecdh_public, to).await {
                    agent.announce_failed(to);
                }
            }
        }
    }
}

async fn announce(
    state: &RwLock<SignalingState>,
    identity: &SystemIdentityKey,
    room_id: &str,
    id: ParticipantId,
    ecdh_public: &[u8; 65],
    to: ParticipantId,
) -> bool {
    let announcement = identity.announce(id, room_id, ecdh_public);
    state
        .read()
        .await
        .send_from_app(room_id, &id, &announcement, Some(to))
}

fn deliver(keys: &QuotaSender<KeyEvent>, event: KeyEvent) {
    if let Err(Refused::OverQuota(event) | Refused::Full(event)) = keys.try_send(event) {
        match event {
            KeyEvent::Install { from, key_id, .. } => {
                warn!(participant = %from, key_id, "decryptor key queue full, sender key dropped");
            }
            KeyEvent::Forget { from } => {
                warn!(participant = %from, "decryptor key queue full, forget dropped");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use p256::PublicKey;

    use super::*;
    use crate::apps::quota;
    use crate::apps::test_client::{app_public, seal_frame, TestClient};
    use crate::apps::FrameDecryptor;

    fn install(tx: &QuotaSender<KeyEvent>, app: &AppEcdhKey, client: &TestClient, key_id: u8) {
        let app_key = PublicKey::from_sec1_bytes(&app.public_raw()).unwrap();
        let client_key = app_public(&client.announcement().public_key);
        let wrapped = client.wrap_sender_key(&app_key, &[key_id; 32]);
        let key = app.unwrap_sender_key(&client_key, &wrapped).unwrap();
        deliver(
            tx,
            KeyEvent::Install {
                from: client.id,
                key_id: u32::from(key_id),
                key,
            },
        );
    }

    #[test]
    fn key_events_are_bounded_and_never_block() {
        let app = AppEcdhKey::generate();
        let client = TestClient::new(ParticipantId::random());
        let (tx, rx) = quota::channel(KEY_EVENT_CAP, KEY_EVENTS_PER_SENDER);
        for key_id in 0..100u8 {
            install(&tx, &app, &client, key_id);
        }
        assert_eq!(rx.len(), KEY_EVENTS_PER_SENDER);
        let mut decryptor = FrameDecryptor::new(rx);
        let last = u8::try_from(KEY_EVENTS_PER_SENDER - 1).unwrap();
        let frame = seal_frame(&[last; 32], u32::from(last), client.id, 1, &[], b"opus");
        assert_eq!(decryptor.decrypt(client.id, &frame).unwrap(), b"opus");
    }

    #[test]
    fn installing_pending_keys_keeps_the_queue_from_filling() {
        let app = AppEcdhKey::generate();
        let client = TestClient::new(ParticipantId::random());
        let (tx, rx) = quota::channel(KEY_EVENT_CAP, KEY_EVENTS_PER_SENDER);
        let mut decryptor = FrameDecryptor::new(rx);
        for key_id in 0..100u8 {
            install(&tx, &app, &client, key_id);
            if key_id % 10 == 9 {
                decryptor.install_pending_keys();
            }
        }
        let frame = seal_frame(&[99; 32], 99, client.id, 1, &[], b"opus");
        assert_eq!(decryptor.decrypt(client.id, &frame).unwrap(), b"opus");
    }

    #[test]
    fn one_sender_cannot_use_up_the_key_queue() {
        let app = AppEcdhKey::generate();
        let noisy = TestClient::new(ParticipantId::random());
        let quiet = TestClient::new(ParticipantId::random());
        let (tx, rx) = quota::channel(KEY_EVENT_CAP, KEY_EVENTS_PER_SENDER);
        for key_id in 0..=u8::MAX {
            install(&tx, &app, &noisy, key_id);
        }
        install(&tx, &app, &quiet, 5);
        let mut decryptor = FrameDecryptor::new(rx);
        let frame = seal_frame(&[5; 32], 5, quiet.id, 1, &[], b"opus");
        assert_eq!(decryptor.decrypt(quiet.id, &frame).unwrap(), b"opus");
    }
}
