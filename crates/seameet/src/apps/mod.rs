//! System apps: in-process room members that receive E2EE sender keys.

mod agent;
mod frame;
mod identity;
mod key_exchange;
pub(crate) mod quota;
mod runtime;
#[cfg(test)]
pub(crate) mod test_client;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, RwLock};
use tokio::task::JoinHandle;

pub use crate::signaling::apps::AttachError;
pub use frame::{FrameDecryptor, FrameError};
#[cfg(all(test, feature = "recording"))]
pub(crate) use identity::verify_announcement;
pub use identity::{Fingerprint, SystemIdentityKey};
pub use key_exchange::KeyError;

use crate::domain::{AppSpec, ParticipantId};
use crate::signaling::apps::{AppMember, APP_INBOX_CAP, APP_INBOX_PER_SENDER};
use crate::signaling::engine::SignalingState;
use key_exchange::AppEcdhKey;
use runtime::{Runtime, KEY_EVENTS_PER_SENDER, KEY_EVENT_CAP, KEY_REQUEST_CAP};

/// Attaches system apps to rooms. Cheap to clone.
#[derive(Clone)]
pub struct SystemApps {
    state: Arc<RwLock<SignalingState>>,
    identity: Arc<SystemIdentityKey>,
}

impl SystemApps {
    pub(crate) fn new(state: Arc<RwLock<SignalingState>>, identity: SystemIdentityKey) -> Self {
        Self {
            state,
            identity: Arc::new(identity),
        }
    }

    /// Returns the fingerprint of the server's system identity key.
    pub fn fingerprint(&self) -> Fingerprint {
        self.identity.fingerprint()
    }

    /// Attaches an app to a room that has at least one participant.
    /// The app is dropped when the room closes: `AttachedApp::is_attached` and `FrameDecryptor::is_detached` then report it.
    pub async fn attach(&self, room_id: &str, spec: AppSpec) -> Result<AttachedApp, AttachError> {
        let (inbox_tx, inbox) = quota::channel(APP_INBOX_CAP, APP_INBOX_PER_SENDER);
        let id = {
            let mut state = self.state.write().await;
            let id = ParticipantId::random();
            match state.attach_app(room_id, AppMember::new(id, spec.clone(), inbox_tx.clone())) {
                Err(AttachError::IdTaken) => {
                    let id = ParticipantId::random();
                    state.attach_app(room_id, AppMember::new(id, spec, inbox_tx))?;
                    id
                }
                attached => attached.map(|()| id)?,
            }
        };
        let (key_tx, key_rx) = quota::channel(KEY_EVENT_CAP, KEY_EVENTS_PER_SENDER);
        let (request_tx, key_requests) = mpsc::channel(KEY_REQUEST_CAP);
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(runtime::run(Runtime {
            state: Arc::clone(&self.state),
            identity: Arc::clone(&self.identity),
            room_id: room_id.to_owned(),
            id,
            ecdh: AppEcdhKey::generate(),
            inbox,
            keys: key_tx,
            key_requests,
            stop: stopped,
        }));
        Ok(AttachedApp {
            id,
            room_id: room_id.to_owned(),
            decryptor: Some(FrameDecryptor::new(key_rx).with_key_requests(request_tx)),
            stop,
            task,
        })
    }
}

/// An app attached to a room. Dropping it detaches the app.
#[must_use = "dropping the handle detaches the app"]
pub struct AttachedApp {
    id: ParticipantId,
    room_id: String,
    decryptor: Option<FrameDecryptor>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl AttachedApp {
    /// The app's id in the room.
    pub fn id(&self) -> ParticipantId {
        self.id
    }

    /// The room the app is attached to.
    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    /// Returns false once the app is gone: detached, or dropped when its room closed.
    pub fn is_attached(&self) -> bool {
        !self.task.is_finished()
    }

    /// Takes the frame decryptor fed with the participants' sender keys. Returns `Some` once.
    pub fn take_decryptor(&mut self) -> Option<FrameDecryptor> {
        self.decryptor.take()
    }

    /// Detaches the app and waits until its runtime stopped. Broadcasts `app_detached` unless the room already closed.
    pub async fn detach(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use serde::Deserialize;

    pub(crate) const INTEROP: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/e2ee_interop.json"
    ));

    #[derive(Deserialize)]
    pub(crate) struct Interop {
        pub app: App,
        pub clients: Vec<Client>,
    }

    #[derive(Deserialize)]
    pub(crate) struct App {
        pub ecdh_secret_hex: String,
        pub ecdh_public_b64: String,
    }

    #[derive(Deserialize)]
    pub(crate) struct Client {
        pub id: String,
        pub identity_key_b64: String,
        pub identity_fingerprint: String,
        pub announcements: Vec<Announcement>,
        pub sender_keys: Vec<SenderKeyFixture>,
    }

    #[derive(Deserialize)]
    pub(crate) struct Announcement {
        pub public_key_b64: String,
        pub signature_b64: String,
        pub high_s: bool,
    }

    #[derive(Deserialize)]
    pub(crate) struct SenderKeyFixture {
        pub key_id: u32,
        pub raw_hex: String,
        pub announcement: usize,
        pub encrypted_key_b64: String,
    }

    pub(crate) fn interop() -> Interop {
        serde_json::from_str(INTEROP).unwrap()
    }

    pub(crate) fn hex(value: &str) -> Vec<u8> {
        (0..value.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&value[i..i + 2], 16).unwrap())
            .collect()
    }

    pub(crate) fn b64d(value: &str) -> Vec<u8> {
        STANDARD.decode(value).unwrap()
    }
}
