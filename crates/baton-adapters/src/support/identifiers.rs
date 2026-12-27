use sha2::{Digest, Sha256};
use uuid::{Builder, Uuid};

pub(crate) fn session_v4(seed: Option<Uuid>) -> Uuid {
    seed.map_or_else(Uuid::new_v4, |seed| {
        Builder::from_random_bytes(seed.into_bytes()).into_uuid()
    })
}

// Time ordered, like the session ids pi, Oh My Pi, and Codex generate themselves.
pub(crate) fn session_v7(seed: Option<Uuid>, created_millis: u64) -> Uuid {
    seed.map_or_else(Uuid::now_v7, |seed| {
        let mut random = [0_u8; 10];
        random.copy_from_slice(&seed.as_bytes()[..10]);
        Builder::from_unix_timestamp_millis(created_millis, &random).into_uuid()
    })
}

pub(crate) fn uuid_v4() -> String {
    Uuid::new_v4().to_string()
}

pub(crate) fn short_hex(length: usize) -> String {
    Uuid::new_v4().simple().to_string()[..length].to_owned()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    base16ct::lower::encode_string(&Sha256::digest(bytes))
}
