//! Adapter for [Muse Code](https://dev.meta.ai/docs/muse-code/) sessions under its data directory.

#![forbid(unsafe_code)]

mod adapter;
mod markers;
mod parser;
mod writer;

pub use self::adapter::MuseAdapter;
