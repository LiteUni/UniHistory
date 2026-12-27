//! Adapter for [Devin CLI](https://docs.devin.ai/cli) sessions stored in `sessions.db`.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod writer;

pub use self::adapter::DevinAdapter;
