//! Adapter for [GitHub Copilot CLI](https://github.com/github/copilot-cli) sessions under its home directory.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod workspace;
mod writer;

pub use self::adapter::CopilotAdapter;
