//! Small JSON extraction and formatting helpers shared by provider adapters.

use std::fmt::Write;

use serde_json::Value;
use unihistory_core::time;

/// Appends compact JSON for `value` followed by a newline to `out`.
pub fn push_line(out: &mut String, value: &Value) {
    writeln!(out, "{value}").expect("writing to a string cannot fail");
}

/// Returns `value` as an owned string when it is a non-empty JSON string.
#[must_use]
pub fn string(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(String::from)
}

/// Joins the `"text"` fields of blocks whose `"type"` matches any entry in `kinds`.
#[must_use]
pub fn texts(blocks: &[Value], kinds: &[&str]) -> String {
    let mut texts = Vec::new();
    for block in blocks {
        let wanted = block["type"]
            .as_str()
            .is_some_and(|kind| kinds.contains(&kind));
        if wanted && let Some(text) = block["text"].as_str() {
            texts.push(text);
        }
    }
    texts.join("\n")
}

/// Returns strings verbatim, null as empty, and other values as compact JSON.
#[must_use]
pub fn to_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Normalizes an RFC 3339 string value or returns `fallback`.
#[must_use]
pub fn timestamp(value: &Value, fallback: &str) -> String {
    value
        .as_str()
        .and_then(time::normalize)
        .unwrap_or_else(|| fallback.to_owned())
}

/// Formats a Unix millisecond integer value as RFC 3339 or returns `fallback`.
#[must_use]
pub fn timestamp_from_millis(value: &Value, fallback: &str) -> String {
    value
        .as_i64()
        .and_then(time::from_unix_millis)
        .unwrap_or_else(|| fallback.to_owned())
}
