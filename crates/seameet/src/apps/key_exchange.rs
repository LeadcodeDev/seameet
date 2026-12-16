use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::elliptic_curve::Generate;
use p256::{PublicKey, SecretKey};
use zeroize::Zeroizing;

const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

/// Failure to parse, verify or unwrap E2EE key material.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum KeyError {
    /// The input is not valid base64.
    #[error("invalid base64")]
    Base64,
    /// The key bytes are not a valid key.
    #[error("malformed key")]
    MalformedKey,
    /// The announcement lacks an identity key or a signature.
    #[error("announcement has no identity key or signature")]
    MissingIdentity,
    /// The announcement signature does not verify against its identity key.
    #[error("announcement signature does not verify")]
    BadSignature,
    /// The wrapped sender key cannot be unwrapped.
    #[error("sender key does not unwrap")]
    Unwrap,
    /// The unwrapped sender key has the carried length instead of 32 bytes.
    #[error("sender key is {0} bytes, expected 32")]
    BadSenderKeyLength(usize),
}

pub(crate) struct AppEcdhKey(SecretKey);

impl AppEcdhKey {
    pub(crate) fn generate() -> Self {
        Self(SecretKey::generate())
    }

    #[cfg(test)]
    pub(crate) fn from_secret_bytes(bytes: &[u8]) -> Result<Self, KeyError> {
        let bytes = <&p256::FieldBytes>::try_from(bytes).map_err(|_| KeyError::MalformedKey)?;
        SecretKey::from_bytes(bytes)
            .map(Self)
            .map_err(|_| KeyError::MalformedKey)
    }

    pub(crate) fn public_raw(&self) -> [u8; 65] {
        let mut out = [0u8; 65];
        out.copy_from_slice(self.0.public_key().to_sec1_point(false).as_bytes());
        out
    }

    pub(crate) fn unwrap_sender_key(
        &self,
        peer: &PublicKey,
        encrypted_b64: &str,
    ) -> Result<SenderKey, KeyError> {
        let packed = STANDARD
            .decode(encrypted_b64)
            .map_err(|_| KeyError::Base64)?;
        if packed.len() < NONCE_LEN + TAG_LEN {
            return Err(KeyError::Unwrap);
        }
        let (nonce, sealed) = packed.split_at(NONCE_LEN);
        let shared = diffie_hellman(self.0.to_nonzero_scalar(), peer.as_affine());
        let cipher =
            Aes256Gcm::new_from_slice(shared.raw_secret_bytes()).map_err(|_| KeyError::Unwrap)?;
        let nonce = Nonce::try_from(nonce).map_err(|_| KeyError::Unwrap)?;
        let plain = Zeroizing::new(
            cipher
                .decrypt(&nonce, sealed)
                .map_err(|_| KeyError::Unwrap)?,
        );
        let mut key = Zeroizing::new([0u8; 32]);
        if plain.len() != key.len() {
            return Err(KeyError::BadSenderKeyLength(plain.len()));
        }
        key.copy_from_slice(&plain);
        Ok(SenderKey(key))
    }
}

pub(crate) struct SenderKey(Zeroizing<[u8; 32]>);

impl SenderKey {
    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::fixture::{b64d, hex, interop};

    fn app_key() -> AppEcdhKey {
        AppEcdhKey::from_secret_bytes(&hex(&interop().app.ecdh_secret_hex)).unwrap()
    }

    fn peer(public_key_b64: &str) -> PublicKey {
        PublicKey::from_sec1_bytes(&b64d(public_key_b64)).unwrap()
    }

    #[test]
    fn rejects_secret_that_is_not_32_bytes() {
        assert_eq!(
            AppEcdhKey::from_secret_bytes(&[0x11; 31]).err(),
            Some(KeyError::MalformedKey)
        );
        assert_eq!(
            AppEcdhKey::from_secret_bytes(&[0x11; 33]).err(),
            Some(KeyError::MalformedKey)
        );
    }

    #[test]
    fn app_public_key_matches_fixture() {
        assert_eq!(
            STANDARD.encode(app_key().public_raw()),
            interop().app.ecdh_public_b64
        );
    }

    #[test]
    fn unwraps_ts_sender_keys() {
        let app = app_key();
        let fixture = interop();
        let mut count = 0;
        for client in &fixture.clients {
            for sk in &client.sender_keys {
                let peer = peer(&client.announcements[sk.announcement].public_key_b64);
                let key = app
                    .unwrap_sender_key(&peer, &sk.encrypted_key_b64)
                    .unwrap_or_else(|e| panic!("{} key {}: {e}", client.id, sk.key_id));
                assert_eq!(key.as_bytes().as_slice(), hex(&sk.raw_hex).as_slice());
                count += 1;
            }
        }
        assert!(count > 0);
    }

    #[test]
    fn unwrap_with_previous_public_key_fails() {
        let app = app_key();
        let fixture = interop();
        let client = &fixture.clients[0];
        let sk = client.sender_keys.iter().find(|sk| sk.key_id == 1).unwrap();
        assert_eq!(sk.announcement, 1);
        let stale = peer(&client.announcements[0].public_key_b64);
        assert_eq!(
            app.unwrap_sender_key(&stale, &sk.encrypted_key_b64).err(),
            Some(KeyError::Unwrap)
        );
    }

    #[test]
    fn unwrap_rejects_garbage() {
        let app = app_key();
        let fixture = interop();
        let peer = peer(&fixture.clients[0].announcements[0].public_key_b64);
        assert_eq!(
            app.unwrap_sender_key(&peer, "!!").err(),
            Some(KeyError::Base64)
        );
        assert_eq!(
            app.unwrap_sender_key(&peer, &STANDARD.encode([7u8; 10]))
                .err(),
            Some(KeyError::Unwrap)
        );
    }
}
