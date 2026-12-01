//! End-to-end encryption identity for system apps attached to a room.

mod frame;
mod identity;
mod key_exchange;

pub use frame::{FrameDecryptor, FrameError};
pub use identity::{Fingerprint, SystemIdentityKey};
pub use key_exchange::KeyError;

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
