//! Adapter for [AfterChat](https://github.com/AfterThink/AfterChat-Script) Markdown and ZIP exports.
//!
//! Targets the format defined by [AfterChat-Script](https://github.com/AfterThink/AfterChat-Script) and [AfterChat-Converter (`afterchat-chatformat`)](https://github.com/AfterThink/AfterChat-Converter) by `AfterThink`, licensed under GNU AGPL-3.0.

#![forbid(unsafe_code)]

mod adapter;
mod archive;
mod markdown;
mod parser;
#[cfg(test)]
mod tests;
mod writer;

pub use self::adapter::AfterchatAdapter;
