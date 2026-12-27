//! OpenCode session adapter for UniHistory.

#![forbid(unsafe_code)]

mod adapter;
mod ascending_ids;
mod parser;
#[cfg(test)]
mod tests;
mod writer;

pub use self::adapter::OpencodeAdapter;
