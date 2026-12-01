use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, RwLock};

use super::agent::{AgentAction, KeyAgent};
use super::frame::KeyEvent;
use super::identity::SystemIdentityKey;
use super::key_exchange::AppEcdhKey;
use crate::domain::ParticipantId;
use crate::signaling::apps::AppSignal;
use crate::signaling::engine::SignalingState;

pub(crate) struct Runtime {
    pub state: Arc<RwLock<SignalingState>>,
    pub identity: Arc<SystemIdentityKey>,
    pub room_id: String,
    pub id: ParticipantId,
    pub ecdh: AppEcdhKey,
    pub inbox: mpsc::Receiver<AppSignal>,
    pub keys: mpsc::UnboundedSender<KeyEvent>,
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
                            state
                                .read()
                                .await
                                .send_from_app(&room_id, &id, &announcement, Some(to));
                        }
                        AgentAction::Key(event) => {
                            let _ = keys.send(event);
                        }
                    }
                }
            }
        }
    }
}
