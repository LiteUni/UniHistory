//! OpenHands CLI session adapter for UniHistory.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod writer;

pub use self::adapter::OpenhandsAdapter;
