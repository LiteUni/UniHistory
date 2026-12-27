//! Adapter for [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) sessions under its home directory.

#![forbid(unsafe_code)]

mod adapter;
mod parser;
mod project_key;
mod writer;

pub use self::adapter::DshAdapter;
