use std::fmt;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::Generate;
use p256::{FieldBytes, PublicKey};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use super::key_exchange::KeyError;
use crate::domain::ParticipantId;
use crate::signaling::apps::KeyAnnouncement;
use crate::signaling::SdpMessage;

/// Long-lived ECDSA P-256 key that signs a system app's E2EE announcements.
pub struct SystemIdentityKey(SigningKey);

impl SystemIdentityKey {
    /// Generates a fresh identity key from the system RNG.
    pub fn generate() -> Self {
        Self(SigningKey::generate())
    }

    /// Restores an identity key from its 32-byte secret scalar.
    pub fn from_secret_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        let bytes = <&FieldBytes>::try_from(bytes).map_err(|_| KeyError::MalformedKey)?;
        SigningKey::from_bytes(bytes)
            .map(Self)
            .map_err(|_| KeyError::MalformedKey)
    }

    /// Returns the 32-byte secret scalar, zeroized on drop.
    pub fn to_secret_bytes(&self) -> Zeroizing<[u8; 32]> {
        let mut out = Zeroizing::new([0u8; 32]);
        let mut bytes = self.0.to_bytes();
        out.copy_from_slice(&bytes);
        bytes.zeroize();
        out
    }

    /// Returns the fingerprint participants compare to trust this app.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of_identity_key(self.public_raw().as_bytes())
    }

    fn public_raw(&self) -> p256::Sec1Point {
        self.0.verifying_key().to_sec1_point(false)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn announce(
        &self,
        from: ParticipantId,
        room_id: &str,
        ecdh_public: &[u8; 65],
    ) -> SdpMessage {
        let signature: Signature = self.0.sign(&signing_payload(ecdh_public, from));
        SdpMessage::E2eePublicKey {
            from,
            room_id: room_id.to_owned(),
            public_key: STANDARD.encode(ecdh_public),
            identity_key: Some(STANDARD.encode(self.public_raw().as_bytes())),
            signature: Some(STANDARD.encode(signature.to_bytes())),
        }
    }
}

impl fmt::Debug for SystemIdentityKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SystemIdentityKey")
            .field(&self.fingerprint().as_str())
            .finish()
    }
}

/// Human-comparable digest of an identity key: 12 groups of 5 digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint(Box<str>);

impl Fingerprint {
    /// Computes the fingerprint of a raw SEC1 identity public key.
    pub fn of_identity_key(raw: &[u8]) -> Self {
        let hash = Sha256::digest(raw);
        let digits: String = hash.iter().map(|b| format!("{b:03}")).collect();
        let groups: Vec<&str> = (0..60).step_by(5).map(|i| &digits[i..i + 5]).collect();
        Self(groups.join(" ").into_boxed_str())
    }

    /// Returns the fingerprint text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct VerifiedAnnouncement {
    pub identity_key: Box<str>,
    pub ecdh_public: PublicKey,
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn verify_announcement(
    from: ParticipantId,
    a: &KeyAnnouncement,
) -> Result<VerifiedAnnouncement, KeyError> {
    let (Some(identity_key), Some(signature)) = (&a.identity_key, &a.signature) else {
        return Err(KeyError::MissingIdentity);
    };
    let public_raw = decode(&a.public_key)?;
    let identity_raw = decode(identity_key)?;
    let signature_raw = decode(signature)?;
    let ecdh_public =
        PublicKey::from_sec1_bytes(&public_raw).map_err(|_| KeyError::MalformedKey)?;
    let verifying_key =
        VerifyingKey::from_sec1_bytes(&identity_raw).map_err(|_| KeyError::MalformedKey)?;
    let signature = Signature::from_slice(&signature_raw).map_err(|_| KeyError::BadSignature)?;
    verifying_key
        .verify(&signing_payload(&public_raw, from), &signature)
        .map_err(|_| KeyError::BadSignature)?;
    Ok(VerifiedAnnouncement {
        identity_key: identity_key.as_str().into(),
        ecdh_public,
    })
}

fn decode(value: &str) -> Result<Vec<u8>, KeyError> {
    STANDARD.decode(value).map_err(|_| KeyError::Base64)
}

fn signing_payload(public_raw: &[u8], from: ParticipantId) -> Vec<u8> {
    let id = from.to_string();
    let mut payload = Vec::with_capacity(public_raw.len() + id.len());
    payload.extend_from_slice(public_raw);
    payload.extend_from_slice(id.as_bytes());
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::fixture::{b64d, interop, Client};
    use crate::apps::key_exchange::AppEcdhKey;
    use p256::elliptic_curve::sec1::ToSec1Point;
    use uuid::Uuid;

    const APP_ID: &str = "00000000-0000-4000-8000-0000000000aa";
    const FIXTURE_PATH: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/app_announcement.json"
    );

    fn pid(id: &str) -> ParticipantId {
        ParticipantId::new(Uuid::parse_str(id).unwrap())
    }

    fn announcement(client: &Client, index: usize) -> KeyAnnouncement {
        let a = &client.announcements[index];
        KeyAnnouncement {
            public_key: a.public_key_b64.clone(),
            identity_key: Some(client.identity_key_b64.clone()),
            signature: Some(a.signature_b64.clone()),
        }
    }

    fn key_announcement(message: &SdpMessage) -> KeyAnnouncement {
        let SdpMessage::E2eePublicKey {
            public_key,
            identity_key,
            signature,
            ..
        } = message
        else {
            panic!("expected e2ee_public_key");
        };
        KeyAnnouncement {
            public_key: public_key.clone(),
            identity_key: identity_key.clone(),
            signature: signature.clone(),
        }
    }

    #[test]
    fn fingerprint_matches_ts() {
        for client in interop().clients {
            let fingerprint = Fingerprint::of_identity_key(&b64d(&client.identity_key_b64));
            assert_eq!(fingerprint.as_str(), client.identity_fingerprint);
        }
    }

    #[test]
    fn fingerprint_is_12_groups_of_5_digits() {
        let fingerprint = SystemIdentityKey::generate().fingerprint();
        let groups: Vec<&str> = fingerprint.as_str().split(' ').collect();
        assert_eq!(groups.len(), 12);
        assert!(groups
            .iter()
            .all(|g| g.len() == 5 && g.bytes().all(|b| b.is_ascii_digit())));
        assert_eq!(fingerprint.to_string(), fingerprint.as_str());
    }

    #[test]
    fn verifies_ts_announcements_including_high_s() {
        let fixture = interop();
        let mut high_s = 0;
        for client in &fixture.clients {
            for (index, a) in client.announcements.iter().enumerate() {
                let verified = verify_announcement(pid(&client.id), &announcement(client, index))
                    .unwrap_or_else(|e| panic!("{} #{index}: {e}", client.id));
                assert_eq!(&*verified.identity_key, client.identity_key_b64);
                assert_eq!(
                    verified.ecdh_public.to_sec1_point(false).as_bytes(),
                    b64d(&a.public_key_b64).as_slice()
                );
                high_s += usize::from(a.high_s);
            }
        }
        assert!(high_s >= 1);
    }

    #[test]
    fn rejects_announcement_for_another_sender() {
        let fixture = interop();
        let a = announcement(&fixture.clients[0], 0);
        assert_eq!(
            verify_announcement(pid(&fixture.clients[1].id), &a).err(),
            Some(KeyError::BadSignature)
        );
    }

    #[test]
    fn rejects_unsigned_announcement() {
        let fixture = interop();
        let client = &fixture.clients[0];
        let mut a = announcement(client, 0);
        a.signature = None;
        assert_eq!(
            verify_announcement(pid(&client.id), &a).err(),
            Some(KeyError::MissingIdentity)
        );
        let mut a = announcement(client, 0);
        a.identity_key = None;
        assert_eq!(
            verify_announcement(pid(&client.id), &a).err(),
            Some(KeyError::MissingIdentity)
        );
    }

    #[test]
    fn own_announcement_round_trips() {
        let identity = SystemIdentityKey::generate();
        let ecdh = AppEcdhKey::generate();
        let app_id = ParticipantId::random();
        let message = identity.announce(app_id, "r", &ecdh.public_raw());
        let a = key_announcement(&message);
        assert_eq!(a.public_key.len(), 88);
        assert!(a.public_key.starts_with('B'));
        let verified = verify_announcement(app_id, &a).unwrap();
        assert_eq!(
            Fingerprint::of_identity_key(&b64d(&verified.identity_key)),
            identity.fingerprint()
        );
    }

    #[test]
    fn secret_round_trip_keeps_fingerprint() {
        let identity = SystemIdentityKey::generate();
        let restored = SystemIdentityKey::from_secret_bytes(&*identity.to_secret_bytes()).unwrap();
        assert_eq!(restored.fingerprint(), identity.fingerprint());
        assert_eq!(
            SystemIdentityKey::from_secret_bytes(&[0x11; 31]).err(),
            Some(KeyError::MalformedKey)
        );
        assert_eq!(
            SystemIdentityKey::from_secret_bytes(&[0x11; 33]).err(),
            Some(KeyError::MalformedKey)
        );
    }

    #[test]
    fn app_announcement_fixture_is_current() {
        let identity = SystemIdentityKey::from_secret_bytes(&[0x11; 32]).unwrap();
        let ecdh = AppEcdhKey::from_secret_bytes(&[0x22; 32]).unwrap();
        let app_id = pid(APP_ID);
        let message = identity.announce(app_id, "r", &ecdh.public_raw());
        let expected = serde_json::json!({
            "app_id": APP_ID,
            "message": message,
            "fingerprint": identity.fingerprint().as_str(),
        });
        if std::env::var("SEAMEET_WRITE_FIXTURES").as_deref() == Ok("1") {
            let mut json = serde_json::to_string_pretty(&expected).unwrap();
            json.push('\n');
            std::fs::write(FIXTURE_PATH, json).unwrap();
        }
        let current: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(FIXTURE_PATH).unwrap()).unwrap();
        assert_eq!(current, expected);
    }
}
