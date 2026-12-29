//! RikkaHub backup adapter for UniHistory.

#![forbid(unsafe_code)]

mod adapter;
mod backup;
mod parser;
mod writer;

pub use self::adapter::RikkahubAdapter;
pub use self::backup::ZipKind;
