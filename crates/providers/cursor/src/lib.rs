//! Adapters for [Cursor Agent](https://cursor.com/cli) chats and the [Cursor](https://cursor.com/) editor's global state database.

#![forbid(unsafe_code)]

mod adapter;
mod ide_adapter;
mod parser;
#[cfg(test)]
mod tests;
mod writer;

pub use self::adapter::CursorAdapter;
pub use self::ide_adapter::CursorIdeAdapter;
