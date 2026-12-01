use std::collections::{HashMap, VecDeque};

use p256::PublicKey;
use tracing::{debug, warn};

use super::frame::KeyEvent;
use super::identity::verify_announcement;
use super::key_exchange::{AppEcdhKey, SenderKey};
use crate::domain::ParticipantId;
use crate::signaling::apps::{AppSignal, KeyAnnouncement};

const MAX_PENDING: usize = 20;

pub(crate) enum AgentAction {
    Announce { to: ParticipantId },
    Key(KeyEvent),
}

struct Pending {
    key_id: u32,
    encrypted_key: String,
}

#[derive(Default)]
struct PeerKeys {
    identity_key: Option<Box<str>>,
    current: Option<PublicKey>,
    previous: Option<PublicKey>,
    pending: VecDeque<Pending>,
    announce_pending: bool,
}

impl PeerKeys {
    fn unwrap(&self, ecdh: &AppEcdhKey, encrypted_key: &str) -> Option<SenderKey> {
        [&self.current, &self.previous]
            .into_iter()
            .flatten()
            .find_map(|public| ecdh.unwrap_sender_key(public, encrypted_key).ok())
    }

    fn hold(&mut self, pending: Pending) {
        if self.pending.len() == MAX_PENDING {
            self.pending.pop_front();
        }
        self.pending.push_back(pending);
    }
}

pub(crate) struct KeyAgent {
    ecdh: AppEcdhKey,
    peers: HashMap<ParticipantId, PeerKeys>,
}

impl KeyAgent {
    pub(crate) fn new(ecdh: AppEcdhKey) -> Self {
        Self {
            ecdh,
            peers: HashMap::new(),
        }
    }

    pub(crate) fn on_signal(&mut self, s: AppSignal) -> Vec<AgentAction> {
        match s {
            AppSignal::PublicKey { from, announcement } => self.on_public_key(from, &announcement),
            AppSignal::SenderKey {
                from,
                key_id,
                encrypted_key,
            } => {
                let mut actions = self.retry_announce(from);
                actions.extend(self.on_sender_key(from, key_id, encrypted_key));
                actions
            }
            AppSignal::KeyRotation { from, key_id } => {
                debug!(participant = %from, key_id, "sender key rotation announced");
                self.retry_announce(from)
            }
            AppSignal::ParticipantLeft { id } => {
                self.peers.remove(&id);
                vec![AgentAction::Key(KeyEvent::Forget { from: id })]
            }
        }
    }

    pub(crate) fn announce_failed(&mut self, to: ParticipantId) {
        if let Some(peer) = self.peers.get_mut(&to) {
            peer.announce_pending = true;
        }
    }

    fn retry_announce(&mut self, from: ParticipantId) -> Vec<AgentAction> {
        match self.peers.get_mut(&from) {
            Some(peer) if peer.announce_pending => {
                peer.announce_pending = false;
                vec![AgentAction::Announce { to: from }]
            }
            _ => Vec::new(),
        }
    }

    fn on_public_key(&mut self, from: ParticipantId, a: &KeyAnnouncement) -> Vec<AgentAction> {
        let verified = match verify_announcement(from, a) {
            Ok(verified) => verified,
            Err(error) => {
                warn!(participant = %from, %error, "e2ee announcement rejected");
                return Vec::new();
            }
        };
        let peer = self.peers.entry(from).or_default();
        let mut actions = Vec::new();
        let same_identity = peer.identity_key.as_deref() == Some(&*verified.identity_key);
        let rotated = peer.current != Some(verified.ecdh_public);
        if !same_identity {
            peer.identity_key = Some(verified.identity_key);
            peer.current = Some(verified.ecdh_public);
            peer.previous = None;
        } else if rotated {
            peer.previous = peer.current.replace(verified.ecdh_public);
        }
        if rotated || !same_identity || peer.announce_pending {
            peer.announce_pending = false;
            actions.push(AgentAction::Announce { to: from });
        }
        for pending in std::mem::take(&mut peer.pending) {
            match peer.unwrap(&self.ecdh, &pending.encrypted_key) {
                Some(key) => actions.push(AgentAction::Key(KeyEvent::Install {
                    from,
                    key_id: pending.key_id,
                    key,
                })),
                None => peer.pending.push_back(pending),
            }
        }
        actions
    }

    fn on_sender_key(
        &mut self,
        from: ParticipantId,
        key_id: u32,
        encrypted_key: String,
    ) -> Vec<AgentAction> {
        let peer = self.peers.entry(from).or_default();
        match peer.unwrap(&self.ecdh, &encrypted_key) {
            Some(key) => vec![AgentAction::Key(KeyEvent::Install { from, key_id, key })],
            None => {
                debug!(participant = %from, key_id, "sender key held until it unwraps");
                peer.hold(Pending {
                    key_id,
                    encrypted_key,
                });
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::test_client::TestClient;

    fn agent() -> (KeyAgent, PublicKey) {
        let ecdh = AppEcdhKey::generate();
        let public = PublicKey::from_sec1_bytes(&ecdh.public_raw()).unwrap();
        (KeyAgent::new(ecdh), public)
    }

    fn public_key(client: &TestClient) -> AppSignal {
        AppSignal::PublicKey {
            from: client.id,
            announcement: client.announcement(),
        }
    }

    fn sender_key(client: &TestClient, app: &PublicKey, key_id: u32) -> AppSignal {
        AppSignal::SenderKey {
            from: client.id,
            key_id,
            encrypted_key: client.wrap_sender_key(app, &[key_id as u8; 32]),
        }
    }

    fn announced(actions: &[AgentAction]) -> Vec<ParticipantId> {
        actions
            .iter()
            .filter_map(|a| match a {
                AgentAction::Announce { to } => Some(*to),
                AgentAction::Key(_) => None,
            })
            .collect()
    }

    fn installed(actions: &[AgentAction]) -> Vec<(ParticipantId, u32, [u8; 32])> {
        actions
            .iter()
            .filter_map(|a| match a {
                AgentAction::Key(KeyEvent::Install { from, key_id, key }) => {
                    Some((*from, *key_id, *key.as_bytes()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn first_key_and_each_ratchet_announce() {
        let (mut agent, _) = agent();
        let mut client = TestClient::new(ParticipantId::random());
        assert_eq!(
            announced(&agent.on_signal(public_key(&client))),
            vec![client.id]
        );
        client.rotate_ecdh();
        assert_eq!(
            announced(&agent.on_signal(public_key(&client))),
            vec![client.id]
        );
        assert!(agent.on_signal(public_key(&client)).is_empty());
    }

    #[test]
    fn failed_announcement_is_retried_on_the_next_signal() {
        let (mut agent, _) = agent();
        let client = TestClient::new(ParticipantId::random());
        agent.on_signal(public_key(&client));
        agent.announce_failed(client.id);
        let rotation = || AppSignal::KeyRotation {
            from: client.id,
            key_id: 1,
        };
        assert_eq!(announced(&agent.on_signal(rotation())), vec![client.id]);
        assert!(agent.on_signal(rotation()).is_empty());
    }

    #[test]
    fn identity_change_announces_again() {
        let (mut agent, _) = agent();
        let mut client = TestClient::new(ParticipantId::random());
        agent.on_signal(public_key(&client));
        client.rotate_identity();
        client.rotate_ecdh();
        assert_eq!(
            announced(&agent.on_signal(public_key(&client))),
            vec![client.id]
        );
    }

    #[test]
    fn sender_key_before_public_key_is_held_then_installed() {
        let (mut agent, app) = agent();
        let client = TestClient::new(ParticipantId::random());
        assert!(agent.on_signal(sender_key(&client, &app, 3)).is_empty());
        let actions = agent.on_signal(public_key(&client));
        assert_eq!(announced(&actions), vec![client.id]);
        assert_eq!(installed(&actions), vec![(client.id, 3, [3; 32])]);
    }

    #[test]
    fn ratchet_sender_key_uses_the_new_public_key() {
        let (mut agent, app) = agent();
        let mut client = TestClient::new(ParticipantId::random());
        agent.on_signal(public_key(&client));
        let late = sender_key(&client, &app, 0);
        client.rotate_ecdh();
        agent.on_signal(public_key(&client));
        assert_eq!(
            installed(&agent.on_signal(sender_key(&client, &app, 1))),
            vec![(client.id, 1, [1; 32])]
        );
        assert_eq!(
            installed(&agent.on_signal(late)),
            vec![(client.id, 0, [0; 32])]
        );
    }

    #[test]
    fn re_announcing_the_same_key_keeps_the_previous_one() {
        let (mut agent, app) = agent();
        let mut client = TestClient::new(ParticipantId::random());
        agent.on_signal(public_key(&client));
        let late = sender_key(&client, &app, 0);
        client.rotate_ecdh();
        agent.on_signal(public_key(&client));
        assert!(agent.on_signal(public_key(&client)).is_empty());
        assert_eq!(
            installed(&agent.on_signal(late)),
            vec![(client.id, 0, [0; 32])]
        );
    }

    #[test]
    fn pending_queue_caps_at_20() {
        let (mut agent, app) = agent();
        let client = TestClient::new(ParticipantId::random());
        for key_id in 0..25 {
            assert!(agent
                .on_signal(sender_key(&client, &app, key_id))
                .is_empty());
        }
        let ids: Vec<u32> = installed(&agent.on_signal(public_key(&client)))
            .into_iter()
            .map(|(_, key_id, _)| key_id)
            .collect();
        assert_eq!(ids, (5..25).collect::<Vec<u32>>());
    }

    #[test]
    fn bad_signature_is_ignored() {
        let (mut agent, app) = agent();
        let client = TestClient::new(ParticipantId::random());
        let mut announcement = client.announcement();
        announcement.signature = TestClient::new(client.id).announcement().signature;
        let forged = AppSignal::PublicKey {
            from: client.id,
            announcement,
        };
        assert!(agent.on_signal(forged).is_empty());
        assert!(agent.on_signal(sender_key(&client, &app, 0)).is_empty());
    }

    #[test]
    fn participant_left_forgets_the_sender() {
        let (mut agent, _) = agent();
        let client = TestClient::new(ParticipantId::random());
        agent.on_signal(public_key(&client));
        let actions = agent.on_signal(AppSignal::ParticipantLeft { id: client.id });
        assert!(matches!(
            actions.as_slice(),
            [AgentAction::Key(KeyEvent::Forget { from })] if *from == client.id
        ));
        assert_eq!(
            announced(&agent.on_signal(public_key(&client))),
            vec![client.id]
        );
    }
}
