use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hkdf::Hkdf;
use p256::ecdh::diffie_hellman;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::elliptic_curve::Generate;
use p256::{PublicKey, SecretKey};
use sha2::Sha256;
use uuid::Uuid;

use crate::domain::ParticipantId;
use crate::signaling::apps::KeyAnnouncement;
use crate::signaling::SdpMessage;

const HKDF_SALT: [u8; 16] = [0; 16];

pub(crate) struct TestClient {
    pub id: ParticipantId,
    identity: SigningKey,
    ecdh: SecretKey,
}

impl TestClient {
    pub(crate) fn new(id: ParticipantId) -> Self {
        Self {
            id,
            identity: SigningKey::generate(),
            ecdh: SecretKey::generate(),
        }
    }

    pub(crate) fn rotate_ecdh(&mut self) {
        self.ecdh = SecretKey::generate();
    }

    pub(crate) fn rotate_identity(&mut self) {
        self.identity = SigningKey::generate();
    }

    pub(crate) fn announcement(&self) -> KeyAnnouncement {
        let public_raw = self.ecdh.public_key().to_sec1_point(false);
        let mut payload = public_raw.as_bytes().to_vec();
        payload.extend_from_slice(self.id.to_string().as_bytes());
        let signature: Signature = self.identity.sign(&payload);
        KeyAnnouncement {
            public_key: STANDARD.encode(public_raw.as_bytes()),
            identity_key: Some(
                STANDARD.encode(
                    self.identity
                        .verifying_key()
                        .to_sec1_point(false)
                        .as_bytes(),
                ),
            ),
            signature: Some(STANDARD.encode(signature.to_bytes())),
        }
    }

    pub(crate) fn announce(&self, room_id: &str) -> SdpMessage {
        let a = self.announcement();
        SdpMessage::E2eePublicKey {
            from: self.id,
            room_id: room_id.to_owned(),
            public_key: a.public_key,
            identity_key: a.identity_key,
            signature: a.signature,
        }
    }

    pub(crate) fn wrap_sender_key(&self, app_public: &PublicKey, raw: &[u8; 32]) -> String {
        let shared = diffie_hellman(self.ecdh.to_nonzero_scalar(), app_public.as_affine());
        let cipher = Aes256Gcm::new_from_slice(shared.raw_secret_bytes()).unwrap();
        let mut iv = [0u8; 12];
        iv.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
        let sealed = cipher.encrypt(&Nonce::from(iv), raw.as_slice()).unwrap();
        let mut packed = iv.to_vec();
        packed.extend_from_slice(&sealed);
        STANDARD.encode(packed)
    }
}

pub(crate) fn app_public(public_key_b64: &str) -> PublicKey {
    PublicKey::from_sec1_bytes(&STANDARD.decode(public_key_b64).unwrap()).unwrap()
}

fn derive<const L: usize>(ikm: &[u8], info: &[u8]) -> [u8; L] {
    let mut okm = [0u8; L];
    Hkdf::<Sha256>::new(Some(&HKDF_SALT), ikm)
        .expand(info, &mut okm)
        .unwrap();
    okm
}

pub(crate) fn seal_frame(
    raw: &[u8; 32],
    key_id: u32,
    from: ParticipantId,
    ctr: u32,
    header: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let mut chain: [u8; 32] = derive(raw, format!("seameet-chain-{key_id}").as_bytes());
    let salt: [u8; 12] = derive(raw, format!("seameet-salt-{key_id}").as_bytes());
    for _ in 1..ctr {
        chain = derive(&chain, b"chain");
    }
    let message_key: [u8; 32] = derive(&chain, b"msg");
    let mut nonce = salt;
    for (byte, mask) in nonce[8..].iter_mut().zip(ctr.to_be_bytes()) {
        *byte ^= mask;
    }
    let mut e2ee_header = vec![key_id.to_be_bytes()[3]];
    e2ee_header.extend_from_slice(&ctr.to_be_bytes());
    let mut aad = from.to_string().into_bytes();
    aad.extend_from_slice(header);
    aad.extend_from_slice(&e2ee_header);
    let sealed = Aes256Gcm::new_from_slice(&message_key)
        .unwrap()
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: payload,
                aad: &aad,
            },
        )
        .unwrap();
    let mut out = header.to_vec();
    out.extend_from_slice(&e2ee_header);
    out.extend_from_slice(&sealed);
    out.push(u8::try_from(header.len()).unwrap() & 0x7f);
    out
}
