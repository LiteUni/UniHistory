//! Mistral Vibe session adapter for UniHistory.

#![forbid(unsafe_code)]

mod adapter;
mod fingerprint;
mod parser;
mod writer;

pub use self::adapter::VibeAdapter;
pub use self::fingerprint::fingerprint;
