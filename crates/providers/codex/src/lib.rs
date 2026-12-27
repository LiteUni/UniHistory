//! Adapter for [Codex](https://github.com/openai/codex) rollouts and session index under its home directory.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod writer;

pub use self::adapter::CodexAdapter;
