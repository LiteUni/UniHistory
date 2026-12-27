//! Adapter for [Hermes Agent](https://github.com/NousResearch/hermes-agent) sessions stored in `state.db`.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod writer;

pub use self::adapter::HermesAdapter;
