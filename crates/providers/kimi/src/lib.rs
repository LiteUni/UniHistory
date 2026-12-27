//! Adapter for [Kimi Code](https://github.com/MoonshotAI/kimi-code) sessions under its home directory.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod writer;

pub use self::adapter::KimiAdapter;
