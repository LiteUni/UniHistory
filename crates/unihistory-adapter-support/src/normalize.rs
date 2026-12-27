//! Shared normalization rules so sessions read back consistently across providers.

use anyhow::{Result, bail};
use serde_json::{Value, json};
use unihistory_core::{Assistant, Body, Image, User, portable_call_id};

/// Normalized text and attached images for a message or tool result.
#[derive(Debug)]
pub struct Content {
    /// Message text.
    pub text: String,
    /// Attached image references.
    pub images: Vec<Image>,
}

/// Converts `content` into [`Body::User`], returning `None` when both text and images are empty.
#[must_use]
pub fn user(content: Content) -> Option<Body> {
    if content.text.trim().is_empty() && content.images.is_empty() {
        return None;
    }
    Some(Body::User(User {
        text: content.text,
        images: content.images,
    }))
}

/// Converts `text` into [`Body::Assistant`], returning `None` when `text` is blank.
#[must_use]
pub fn assistant(text: &str) -> Option<Body> {
    if text.trim().is_empty() {
        return None;
    }
    Some(Body::Assistant(Assistant {
        text: text.to_owned(),
    }))
}

/// Extracts and normalizes a non-empty tool call id from JSON.
///
/// # Errors
///
/// Returns an error if `value` is not a non-empty string.
pub fn call_id(value: &Value) -> Result<String> {
    match value.as_str() {
        Some(id) if !id.is_empty() => Ok(portable_call_id(id)),
        _ => bail!("a tool call or result has no id"),
    }
}

/// Wraps non-object tool arguments into an object shape accepted by every agent format.
#[must_use]
pub fn tool_input(value: Value) -> Value {
    match value {
        Value::Object(_) => value,
        Value::Null => json!({}),
        other => json!({ "input": other }),
    }
}

/// Parses JSON-encoded string tool arguments into an object, or delegates to [`tool_input`].
#[must_use]
pub fn arguments(value: &Value) -> Value {
    value.as_str().map_or_else(
        || tool_input(value.clone()),
        |text| {
            serde_json::from_str(text)
                .ok()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({ "input": text }))
        },
    )
}
