use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, RwLock};
use tracing::warn;

use super::agent::{AgentAction, KeyAgent};
use super::frame::KeyEvent;
use super::identity::SystemIdentityKey;
use super::key_exchange::AppEcdhKey;
use crate::domain::ParticipantId;
use crate::signaling::apps::AppSignal;
use crate::signaling::engine::SignalingState;

pub(crate) const KEY_EVENT_CAP: usize = 64;

pub(crate) struct Runtime {
    pub state: Arc<RwLock<SignalingState>>,
    pub identity: Arc<SystemIdentityKey>,
    pub room_id: String,
    pub id: ParticipantId,
    pub ecdh: AppEcdhKey,
    pub inbox: mpsc::Receiver<AppSignal>,
    pub keys: mpsc::Sender<KeyEvent>,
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
                            let announcement = identity.announce(id, &room_id, &ecdh_public);
                            let sent = state
                                .read()
                                .await
                                .send_from_app(&room_id, &id, &announcement, Some(to));
                            if !sent {
                                agent.announce_failed(to);
                            }
                        }
                        AgentAction::Key(event) => deliver(&keys, event),
                    }
                }
            }
        }
    }
}

fn deliver(keys: &mpsc::Sender<KeyEvent>, event: KeyEvent) {
    if let Err(mpsc::error::TrySendError::Full(event)) = keys.try_send(event) {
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
    use crate::apps::test_client::{app_public, seal_frame, TestClient};
    use crate::apps::FrameDecryptor;

    #[test]
    fn key_events_are_bounded_and_never_block() {
        let app = AppEcdhKey::generate();
        let app_key = PublicKey::from_sec1_bytes(&app.public_raw()).unwrap();
        let client = TestClient::new(ParticipantId::random());
        let client_key = app_public(&client.announcement().public_key);
        let (tx, rx) = mpsc::channel(KEY_EVENT_CAP);
        for key_id in 0..100u8 {
            let wrapped = client.wrap_sender_key(&app_key, &[key_id; 32]);
            let key = app.unwrap_sender_key(&client_key, &wrapped).unwrap();
            deliver(
                &tx,
                KeyEvent::Install {
                    from: client.id,
                    key_id: u32::from(key_id),
                    key,
                },
            );
        }
        assert_eq!(rx.len(), KEY_EVENT_CAP);
        let mut decryptor = FrameDecryptor::new(rx);
        let last = u8::try_from(KEY_EVENT_CAP - 1).unwrap();
        let frame = seal_frame(&[last; 32], u32::from(last), client.id, 1, &[], b"opus");
        assert_eq!(decryptor.decrypt(client.id, &frame).unwrap(), b"opus");
    }
}
