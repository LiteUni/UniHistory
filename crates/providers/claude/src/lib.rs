//! Adapter for [Claude Code](https://github.com/anthropics/claude-code) sessions under its configuration directory.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod project_key;
mod writer;

pub use self::adapter::ClaudeAdapter;
