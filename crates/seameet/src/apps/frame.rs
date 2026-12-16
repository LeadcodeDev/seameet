use std::collections::{BTreeMap, HashMap};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use hkdf::Hkdf;
use p256::elliptic_curve::subtle::ConstantTimeEq;
use sha2::Sha256;
use tokio::sync::mpsc;
use tracing::debug;
use uuid::fmt::Hyphenated;
use zeroize::Zeroizing;

use super::key_exchange::SenderKey;
use super::quota::{Attributed, QuotaReceiver};
use crate::domain::ParticipantId;

const HKDF_SALT: [u8; 16] = [0; 16];
const E2EE_HEADER_LEN: usize = 5;
const TAG_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const MAX_KEYS_PER_SENDER: usize = 4;
const MAX_INITIAL_SKIP: u64 = 30_000;
const MAX_SYNCED_SKIP: u64 = 256;
const MAX_SKIPPED_KEYS: usize = 256;
const REPLAY_WINDOW: u32 = 128;

type Secret = Zeroizing<[u8; 32]>;

pub(crate) enum KeyEvent {
    Install {
        from: ParticipantId,
        key_id: u32,
        key: SenderKey,
    },
    Forget {
        from: ParticipantId,
    },
}

impl Attributed for KeyEvent {
    fn sender(&self) -> Option<ParticipantId> {
        match self {
            Self::Install { from, .. } => Some(*from),
            Self::Forget { .. } => None,
        }
    }
}

/// Per-sender E2EE frame decryptor fed with sender keys by the room.
pub struct FrameDecryptor {
    senders: HashMap<ParticipantId, Vec<Chain>>,
    updates: QuotaReceiver<KeyEvent>,
    key_requests: Option<mpsc::Sender<ParticipantId>>,
}

/// Reason an E2EE frame could not be decrypted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FrameError {
    /// No sender key is known for the participant.
    #[error("no sender key for this participant")]
    NoKey,
    /// The frame names a key id with no known key.
    #[error("unknown key id {0}")]
    UnknownKeyId(u8),
    /// The frame is too short or otherwise not a valid E2EE frame.
    #[error("malformed frame")]
    Malformed,
    /// The frame counter was already accepted.
    #[error("replayed frame")]
    Replayed,
    /// The frame counter is older than the replay window.
    #[error("frame counter is behind the chain")]
    TooOld,
    /// The frame counter is too far ahead of the last accepted one.
    #[error("frame counter is too far ahead")]
    TooFarAhead,
    /// The authentication tag does not verify.
    #[error("frame does not authenticate")]
    Authentication,
}

impl FrameDecryptor {
    pub(crate) fn new(updates: QuotaReceiver<KeyEvent>) -> Self {
        Self {
            senders: HashMap::new(),
            updates,
            key_requests: None,
        }
    }

    pub(crate) fn with_key_requests(mut self, requests: mpsc::Sender<ParticipantId>) -> Self {
        self.key_requests = Some(requests);
        self
    }

    /// Asks `from` to send its current sender key again, for example after
    /// [`FrameError::UnknownKeyId`]: the app announces its public key to that
    /// participant once more, which a client answers with its sender key. A
    /// request is dropped when too many are pending, so ask again while
    /// frames keep failing.
    pub fn request_key(&self, from: ParticipantId) {
        let refused = self
            .key_requests
            .as_ref()
            .is_some_and(|requests| requests.try_send(from).is_err());
        if refused {
            debug!(participant = %from, "sender key request dropped");
        }
    }

    /// Installs the sender keys received so far. [`Self::decrypt`] does it
    /// too; an app that goes long without a frame calls this so the bounded
    /// key queue does not fill up.
    pub fn install_pending_keys(&mut self) {
        self.drain();
    }

    /// Decrypts one E2EE frame (an RTP payload) sent by `from`. Returns the codec header followed by the plaintext; for Opus that is the plain Opus payload.
    pub fn decrypt(&mut self, from: ParticipantId, frame: &[u8]) -> Result<Vec<u8>, FrameError> {
        self.drain();
        let parsed = Parsed::new(frame)?;
        let chains = self
            .senders
            .get_mut(&from)
            .filter(|chains| !chains.is_empty())
            .ok_or(FrameError::NoKey)?;
        let chain = chains
            .iter_mut()
            .rev()
            .find(|chain| chain.kid() == parsed.kid)
            .ok_or(FrameError::UnknownKeyId(parsed.kid))?;
        chain.open(from, &parsed)
    }

    /// Returns whether a sender key is installed for `from`.
    pub fn has_key(&mut self, from: ParticipantId) -> bool {
        self.drain();
        self.senders
            .get(&from)
            .is_some_and(|chains| !chains.is_empty())
    }

    /// Returns true once the app is gone and no further sender keys will arrive.
    pub fn is_detached(&self) -> bool {
        self.updates.is_closed()
    }

    fn drain(&mut self) {
        while let Ok(event) = self.updates.try_recv() {
            match event {
                KeyEvent::Install { from, key_id, key } => self.install(from, key_id, &key),
                KeyEvent::Forget { from } => {
                    self.senders.remove(&from);
                }
            }
        }
    }

    fn install(&mut self, from: ParticipantId, key_id: u32, key: &SenderKey) {
        let chains = self.senders.entry(from).or_default();
        if chains.iter().any(|chain| chain.holds(key_id, key)) {
            return;
        }
        let Some(chain) = Chain::new(key_id, key) else {
            return;
        };
        chains.retain(|existing| existing.key_id != key_id);
        chains.push(chain);
        if chains.len() > MAX_KEYS_PER_SENDER {
            chains.remove(0);
        }
    }
}

struct Parsed<'a> {
    header: &'a [u8],
    kid: u8,
    ctr: u32,
    e2ee_header: &'a [u8],
    body: &'a [u8],
}

impl<'a> Parsed<'a> {
    fn new(frame: &'a [u8]) -> Result<Self, FrameError> {
        let (&trailer, rest) = frame.split_last().ok_or(FrameError::Malformed)?;
        let header_len = usize::from(trailer & 0x7f);
        if rest.len() < header_len + E2EE_HEADER_LEN + TAG_LEN {
            return Err(FrameError::Malformed);
        }
        let (header, rest) = rest.split_at(header_len);
        let (e2ee_header, body) = rest.split_at(E2EE_HEADER_LEN);
        let ctr = u32::from_be_bytes([
            e2ee_header[1],
            e2ee_header[2],
            e2ee_header[3],
            e2ee_header[4],
        ]);
        Ok(Self {
            header,
            kid: e2ee_header[0],
            ctr,
            e2ee_header,
            body,
        })
    }

    fn aad(&self, from: ParticipantId) -> Vec<u8> {
        let mut id = [0u8; Hyphenated::LENGTH];
        let id = from.as_uuid().hyphenated().encode_lower(&mut id);
        let mut aad = Vec::with_capacity(id.len() + self.header.len() + E2EE_HEADER_LEN);
        aad.extend_from_slice(id.as_bytes());
        aad.extend_from_slice(self.header);
        aad.extend_from_slice(self.e2ee_header);
        aad
    }
}

struct Chain {
    key_id: u32,
    key: Secret,
    chain_key: Secret,
    base_salt: Zeroizing<[u8; NONCE_LEN]>,
    next_ctr: u64,
    caught_up: bool,
    skipped: BTreeMap<u64, Secret>,
    replay: ReplayWindow,
}

struct Advance {
    chain_key: Secret,
    message_key: Secret,
    skipped: Vec<(u64, Secret)>,
}

impl Chain {
    fn new(key_id: u32, key: &SenderKey) -> Option<Self> {
        let ikm = key.as_bytes();
        Some(Self {
            key_id,
            key: Zeroizing::new(*ikm),
            chain_key: derive(ikm, format!("seameet-chain-{key_id}").as_bytes())?,
            base_salt: derive(ikm, format!("seameet-salt-{key_id}").as_bytes())?,
            next_ctr: 1,
            caught_up: false,
            skipped: BTreeMap::new(),
            replay: ReplayWindow::default(),
        })
    }

    fn holds(&self, key_id: u32, key: &SenderKey) -> bool {
        self.key_id == key_id && bool::from(self.key.ct_eq(key.as_bytes()))
    }

    fn kid(&self) -> u8 {
        self.key_id.to_be_bytes()[3]
    }

    fn open(&mut self, from: ParticipantId, parsed: &Parsed<'_>) -> Result<Vec<u8>, FrameError> {
        if self.replay.seen(parsed.ctr) {
            return Err(FrameError::Replayed);
        }
        let target = u64::from(parsed.ctr);
        let mut advance = None;
        let message_key = match self.skipped.get(&target) {
            Some(cached) => cached,
            None => &advance.insert(self.advance_to(target)?).message_key,
        };
        let plain = open_frame(message_key, &self.nonce(parsed.ctr), parsed, from)?;
        match advance {
            None => {
                self.skipped.remove(&target);
            }
            Some(advance) => {
                self.chain_key = advance.chain_key;
                self.next_ctr = target + 1;
                self.skipped.extend(advance.skipped);
                while self.skipped.len() > MAX_SKIPPED_KEYS {
                    self.skipped.pop_first();
                }
            }
        }
        self.replay.record(parsed.ctr);
        self.caught_up = true;
        let mut out = Vec::with_capacity(parsed.header.len() + plain.len());
        out.extend_from_slice(parsed.header);
        out.extend_from_slice(&plain);
        Ok(out)
    }

    fn advance_to(&self, target: u64) -> Result<Advance, FrameError> {
        if target < self.next_ctr {
            return Err(FrameError::TooOld);
        }
        if target - self.next_ctr > self.max_skip() {
            return Err(FrameError::TooFarAhead);
        }
        let keep_from = target.saturating_sub(MAX_SKIPPED_KEYS as u64);
        let mut chain_key = Zeroizing::new(*self.chain_key);
        let mut skipped = Vec::new();
        for position in self.next_ctr..target {
            if position >= keep_from {
                skipped.push((position, message_key(&chain_key)?));
            }
            chain_key = next_chain_key(&chain_key)?;
        }
        Ok(Advance {
            message_key: message_key(&chain_key)?,
            chain_key: next_chain_key(&chain_key)?,
            skipped,
        })
    }

    fn max_skip(&self) -> u64 {
        if self.caught_up {
            MAX_SYNCED_SKIP
        } else {
            MAX_INITIAL_SKIP
        }
    }

    fn nonce(&self, ctr: u32) -> [u8; NONCE_LEN] {
        let mut nonce = *self.base_salt;
        for (byte, mask) in nonce[8..].iter_mut().zip(ctr.to_be_bytes()) {
            *byte ^= mask;
        }
        nonce
    }
}

fn open_frame(
    key: &Secret,
    nonce: &[u8; NONCE_LEN],
    parsed: &Parsed<'_>,
    from: ParticipantId,
) -> Result<Vec<u8>, FrameError> {
    let cipher =
        Aes256Gcm::new_from_slice(key.as_slice()).map_err(|_| FrameError::Authentication)?;
    let aad = parsed.aad(from);
    cipher
        .decrypt(
            &Nonce::from(*nonce),
            Payload {
                msg: parsed.body,
                aad: &aad,
            },
        )
        .map_err(|_| FrameError::Authentication)
}

fn derive<const L: usize>(ikm: &[u8], info: &[u8]) -> Option<Zeroizing<[u8; L]>> {
    let mut okm = Zeroizing::new([0u8; L]);
    Hkdf::<Sha256>::new(Some(&HKDF_SALT), ikm)
        .expand(info, okm.as_mut_slice())
        .ok()?;
    Some(okm)
}

fn message_key(chain_key: &Secret) -> Result<Secret, FrameError> {
    derive(chain_key.as_slice(), b"msg").ok_or(FrameError::Authentication)
}

fn next_chain_key(chain_key: &Secret) -> Result<Secret, FrameError> {
    derive(chain_key.as_slice(), b"chain").ok_or(FrameError::Authentication)
}

#[derive(Default)]
struct ReplayWindow {
    highest: Option<u32>,
    bitmap: u128,
}

impl ReplayWindow {
    fn seen(&self, ctr: u32) -> bool {
        match self.highest {
            Some(highest) if ctr <= highest => {
                let diff = highest - ctr;
                diff < REPLAY_WINDOW && self.bitmap & (1u128 << diff) != 0
            }
            _ => false,
        }
    }

    fn record(&mut self, ctr: u32) {
        match self.highest {
            Some(highest) if ctr <= highest => {
                let diff = highest - ctr;
                if diff < REPLAY_WINDOW {
                    self.bitmap |= 1u128 << diff;
                }
            }
            Some(highest) => {
                let shift = ctr - highest;
                self.bitmap = if shift < REPLAY_WINDOW {
                    (self.bitmap << shift) | 1
                } else {
                    1
                };
                self.highest = Some(ctr);
            }
            None => {
                self.highest = Some(ctr);
                self.bitmap = 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::fixture::{b64d, hex, interop, INTEROP};
    use crate::apps::key_exchange::AppEcdhKey;
    use crate::apps::quota::{channel, QuotaSender as Sender};
    use p256::PublicKey;
    use serde::Deserialize;
    use uuid::Uuid;

    const A: usize = 0;
    const B: usize = 1;

    #[derive(Deserialize)]
    struct Frames {
        clients: Vec<ClientFrames>,
    }

    #[derive(Deserialize)]
    struct ClientFrames {
        id: String,
        frames: Vec<FrameFixture>,
    }

    #[derive(Deserialize)]
    struct FrameFixture {
        key_id: u32,
        ctr: u32,
        encrypted_hex: String,
        plaintext_hex: String,
    }

    fn frames() -> Frames {
        serde_json::from_str(INTEROP).unwrap()
    }

    fn id(client: usize) -> ParticipantId {
        ParticipantId::new(Uuid::parse_str(&frames().clients[client].id).unwrap())
    }

    fn sender_key(client: usize, key_id: u32) -> SenderKey {
        let fixture = interop();
        let app = AppEcdhKey::from_secret_bytes(&hex(&fixture.app.ecdh_secret_hex)).unwrap();
        let client = &fixture.clients[client];
        let sk = client
            .sender_keys
            .iter()
            .find(|sk| sk.key_id == key_id)
            .unwrap();
        let peer = PublicKey::from_sec1_bytes(&b64d(
            &client.announcements[sk.announcement].public_key_b64,
        ))
        .unwrap();
        app.unwrap_sender_key(&peer, &sk.encrypted_key_b64).unwrap()
    }

    fn find(client: usize, key_id: u32, ctr: u32) -> FrameFixture {
        frames()
            .clients
            .swap_remove(client)
            .frames
            .into_iter()
            .find(|f| f.key_id == key_id && f.ctr == ctr)
            .unwrap()
    }

    fn encrypted(client: usize, key_id: u32, ctr: u32) -> Vec<u8> {
        hex(&find(client, key_id, ctr).encrypted_hex)
    }

    fn plaintext(client: usize, key_id: u32, ctr: u32) -> Vec<u8> {
        hex(&find(client, key_id, ctr).plaintext_hex)
    }

    fn decryptor() -> (Sender<KeyEvent>, FrameDecryptor) {
        let (tx, rx) = channel(64, 64);
        (tx, FrameDecryptor::new(rx))
    }

    fn install_as(tx: &Sender<KeyEvent>, client: usize, source: u32, key_id: u32) {
        tx.try_send(KeyEvent::Install {
            from: id(client),
            key_id,
            key: sender_key(client, source),
        })
        .unwrap();
    }

    fn install(tx: &Sender<KeyEvent>, client: usize, key_id: u32) {
        install_as(tx, client, key_id, key_id);
    }

    fn with_ctr(frame: &[u8], ctr: u32) -> Vec<u8> {
        let mut out = frame.to_vec();
        let n = usize::from(out[out.len() - 1] & 0x7f);
        out[n + 1..n + 5].copy_from_slice(&ctr.to_be_bytes());
        out
    }

    fn decrypt_a(dec: &mut FrameDecryptor, key_id: u32, ctr: u32) -> Result<Vec<u8>, FrameError> {
        dec.decrypt(id(A), &encrypted(A, key_id, ctr))
    }

    #[test]
    fn decrypts_ts_frames_byte_exact() {
        let fixture = frames();
        let mut count = 0;
        for (index, client) in fixture.clients.iter().enumerate() {
            let from = id(index);
            for frame in &client.frames {
                let (tx, mut dec) = decryptor();
                install(&tx, index, frame.key_id);
                let out = dec
                    .decrypt(from, &hex(&frame.encrypted_hex))
                    .unwrap_or_else(|e| {
                        panic!("{} key {} ctr {}: {e}", client.id, frame.key_id, frame.ctr)
                    });
                assert_eq!(out, hex(&frame.plaintext_hex));
                count += 1;
            }
        }
        assert_eq!(count, 8);
    }

    #[test]
    fn video_frame_keeps_its_codec_header() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        decrypt_a(&mut dec, 0, 1).unwrap();
        let out = decrypt_a(&mut dec, 0, 2).unwrap();
        assert_eq!(out[..10], encrypted(A, 0, 2)[..10]);
        assert_eq!(out, plaintext(A, 0, 2));
    }

    #[test]
    fn key_id_256_uses_kid_zero_and_full_id_in_hkdf() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 256);
        assert_eq!(decrypt_a(&mut dec, 256, 1), Ok(plaintext(A, 256, 1)));

        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        assert_eq!(decrypt_a(&mut dec, 256, 1), Err(FrameError::Authentication));
    }

    #[test]
    fn gap_within_the_window_after_catch_up_decrypts_and_a_larger_one_is_refused() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        assert_eq!(decrypt_a(&mut dec, 0, 1), Ok(plaintext(A, 0, 1)));
        assert_eq!(decrypt_a(&mut dec, 0, 3), Ok(plaintext(A, 0, 3)));
        assert_eq!(decrypt_a(&mut dec, 0, 300), Err(FrameError::TooFarAhead));

        let (tx, mut fresh) = decryptor();
        install(&tx, A, 0);
        assert_eq!(decrypt_a(&mut fresh, 0, 300), Ok(plaintext(A, 0, 300)));
    }

    #[test]
    fn reordered_frame_within_cache_decrypts() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        assert_eq!(decrypt_a(&mut dec, 0, 3), Ok(plaintext(A, 0, 3)));
        assert_eq!(decrypt_a(&mut dec, 0, 1), Ok(plaintext(A, 0, 1)));
    }

    #[test]
    fn frame_behind_cache_is_too_old() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        assert_eq!(decrypt_a(&mut dec, 0, 300), Ok(plaintext(A, 0, 300)));
        assert_eq!(decrypt_a(&mut dec, 0, 3), Err(FrameError::TooOld));
    }

    #[test]
    fn replayed_frame_is_rejected() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        assert!(decrypt_a(&mut dec, 0, 1).is_ok());
        assert_eq!(decrypt_a(&mut dec, 0, 1), Err(FrameError::Replayed));
    }

    #[test]
    fn forged_frames_do_not_move_the_chain() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        let genuine = encrypted(A, 0, 1);

        let mut flipped = genuine.clone();
        let last_ciphertext = flipped.len() - 2;
        flipped[last_ciphertext] ^= 0x01;
        assert_eq!(
            dec.decrypt(id(A), &flipped),
            Err(FrameError::Authentication)
        );

        assert_eq!(
            dec.decrypt(id(A), &with_ctr(&genuine, 40_000)),
            Err(FrameError::TooFarAhead)
        );
        assert_eq!(
            dec.decrypt(id(A), &with_ctr(&genuine, 2_000)),
            Err(FrameError::Authentication)
        );

        assert_eq!(dec.decrypt(id(A), &genuine), Ok(plaintext(A, 0, 1)));
        assert_eq!(decrypt_a(&mut dec, 0, 3), Ok(plaintext(A, 0, 3)));
    }

    #[test]
    fn a_synced_chain_refuses_a_jump_larger_than_the_skipped_key_window() {
        let key = sender_key(A, 0);
        let mut chain = Chain::new(0, &key).unwrap();
        let start = chain.next_ctr;
        assert!(chain.advance_to(start + MAX_INITIAL_SKIP).is_ok());
        chain.caught_up = true;
        assert!(chain.advance_to(start + MAX_SYNCED_SKIP).is_ok());
        assert_eq!(
            chain.advance_to(start + MAX_SYNCED_SKIP + 1).err(),
            Some(FrameError::TooFarAhead)
        );
    }

    #[test]
    fn the_first_decrypted_frame_marks_the_chain_in_sync() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        let genuine = encrypted(A, 0, 1);
        assert_eq!(
            dec.decrypt(id(A), &with_ctr(&genuine, 2_000)),
            Err(FrameError::Authentication)
        );
        assert!(!dec.senders[&id(A)][0].caught_up);
        assert_eq!(dec.decrypt(id(A), &genuine), Ok(plaintext(A, 0, 1)));
        assert!(dec.senders[&id(A)][0].caught_up);
        assert_eq!(
            dec.decrypt(id(A), &with_ctr(&genuine, 2_000)),
            Err(FrameError::TooFarAhead)
        );
    }

    #[test]
    fn frame_from_another_sender_fails_authentication() {
        let (tx, mut dec) = decryptor();
        install(&tx, B, 0);
        assert_eq!(
            dec.decrypt(id(B), &encrypted(A, 0, 1)),
            Err(FrameError::Authentication)
        );
        assert_eq!(
            dec.decrypt(id(B), &encrypted(B, 0, 1)),
            Ok(plaintext(B, 0, 1))
        );
    }

    #[test]
    fn reinstalling_a_key_id_with_new_bytes_resets_chain_and_replay() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        assert!(decrypt_a(&mut dec, 0, 1).is_ok());
        install_as(&tx, A, 1, 0);
        install(&tx, A, 0);
        assert_eq!(decrypt_a(&mut dec, 0, 1), Ok(plaintext(A, 0, 1)));
    }

    #[test]
    fn reinstalling_the_same_key_keeps_chain_and_replay() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        assert!(decrypt_a(&mut dec, 0, 1).is_ok());
        install(&tx, A, 0);
        assert_eq!(decrypt_a(&mut dec, 0, 1), Err(FrameError::Replayed));
        assert_eq!(decrypt_a(&mut dec, 0, 2), Ok(plaintext(A, 0, 2)));
    }

    #[test]
    fn keeps_at_most_four_key_ids() {
        let (tx, mut dec) = decryptor();
        for key_id in 0..=4 {
            install_as(&tx, A, 0, key_id);
        }
        assert_eq!(decrypt_a(&mut dec, 0, 1), Err(FrameError::UnknownKeyId(0)));
    }

    #[test]
    fn no_key_then_forget() {
        let (tx, mut dec) = decryptor();
        assert_eq!(decrypt_a(&mut dec, 0, 1), Err(FrameError::NoKey));
        assert!(!dec.has_key(id(A)));

        install(&tx, A, 0);
        assert!(dec.has_key(id(A)));
        tx.try_send(KeyEvent::Forget { from: id(A) }).unwrap();
        assert_eq!(decrypt_a(&mut dec, 0, 1), Err(FrameError::NoKey));
        assert!(!dec.has_key(id(A)));
    }

    #[test]
    fn malformed_inputs_never_panic() {
        let (tx, mut dec) = decryptor();
        install(&tx, A, 0);
        for len in 0..=64usize {
            for trailer in 0..=255u8 {
                let mut frame = vec![0u8; len];
                if let Some(last) = frame.last_mut() {
                    *last = trailer;
                }
                let result = dec.decrypt(id(A), &frame);
                assert!(result.is_err(), "len {len} trailer {trailer}");
                if len < 22 {
                    assert_eq!(result, Err(FrameError::Malformed), "len {len}");
                }
            }
        }
    }

    #[test]
    fn decryptor_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<FrameDecryptor>();
    }
}
