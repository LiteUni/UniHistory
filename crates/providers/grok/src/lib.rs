//! Adapters for [Grok Build](https://github.com/xai-org/grok-build) sessions and official [Grok](https://grok.com/) web data exports.

#![forbid(unsafe_code)]

mod adapter;
mod bucket;
mod parser;
#[cfg(test)]
mod tests;
mod web;
mod writer;

pub use self::adapter::GrokAdapter;
pub use self::web::{
    GrokWebAdapter, has_web_export_in_dir, is_web_export_json, is_web_export_target,
};
