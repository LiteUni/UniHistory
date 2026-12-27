//! Adapter for [Grok Build](https://github.com/xai-org/grok-build) sessions under its home directory.

#![forbid(unsafe_code)]

mod adapter;
mod bucket;
mod parser;
mod writer;

pub use self::adapter::GrokAdapter;
