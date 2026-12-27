//! Deterministic and random UUID and SHA-256 hex helpers for provider adapters.

use sha2::{Digest, Sha256};
use uuid::{Builder, Uuid};

/// Returns a UUID v4 derived deterministically from `seed`, or a random UUID v4 when `None`.
#[must_use]
pub fn session_v4(seed: Option<Uuid>) -> Uuid {
    seed.map_or_else(Uuid::new_v4, |seed| {
        Builder::from_random_bytes(seed.into_bytes()).into_uuid()
    })
}

/// Returns a time-ordered UUID v7 derived from `created_millis` and `seed`, or a fresh UUID v7 when `None`.
#[must_use]
pub fn session_v7(seed: Option<Uuid>, created_millis: u64) -> Uuid {
    seed.map_or_else(Uuid::now_v7, |seed| {
        let mut random = [0_u8; 10];
        random.copy_from_slice(&seed.as_bytes()[..10]);
        Builder::from_unix_timestamp_millis(created_millis, &random).into_uuid()
    })
}

/// Returns a fresh random UUID v4 formatted as a hyphenated string.
#[must_use]
pub fn uuid_v4() -> String {
    Uuid::new_v4().to_string()
}

/// Returns the first `length` lowercase hex characters of a fresh random UUID v4.
#[must_use]
pub fn short_hex(length: usize) -> String {
    Uuid::new_v4().simple().to_string()[..length].to_owned()
}

/// Returns the lowercase SHA-256 hex digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    base16ct::lower::encode_string(&Sha256::digest(bytes))
}
