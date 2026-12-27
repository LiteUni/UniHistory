//! Adapter for [MastraCode](https://github.com/mastra-ai/mastra/tree/main/mastracode) threads stored in `mastra.db`.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod project;
mod writer;

pub use self::adapter::MastracodeAdapter;
