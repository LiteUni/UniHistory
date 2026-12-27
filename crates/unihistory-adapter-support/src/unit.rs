//! Grouping and function-call conversion helpers for chat-shaped native formats.

use std::collections::HashMap;

use anyhow::Result;
use serde_json::{Value, json};
use unihistory_core::{Body, Event, ToolCall, ToolResult, User};

use crate::normalize;

/// Indexes tool calls in `events` by `call_id`.
#[must_use]
pub fn calls_by_id<'a>(events: &[&'a Event]) -> HashMap<&'a str, &'a ToolCall> {
    events
        .iter()
        .filter_map(|event| match &event.body {
            Body::ToolCall(call) => Some((call.call_id.as_str(), call)),
            _ => None,
        })
        .collect()
}

/// Decodes a `function` tool call object and its `id` field into a [`ToolCall`].
///
/// # Errors
///
/// Returns an error if `id` is not a non-empty string.
pub fn decode_function_call(call: &Value, id: &Value) -> Result<ToolCall> {
    let function = &call["function"];
    Ok(ToolCall {
        call_id: normalize::call_id(id)?,
        name: function["name"].as_str().unwrap_or("unknown").to_owned(),
        input: normalize::arguments(&function["arguments"]),
    })
}

/// Encodes `call` as a JSON `function` tool call object.
#[must_use]
pub fn encode_function_call(call: &ToolCall) -> Value {
    json!({"id": call.call_id, "type": "function", "function": {"name": call.name, "arguments": call.input.to_string()}})
}

/// One native message per run of replayed events, matching how chat transcripts group them.
#[derive(Debug)]
pub enum Unit<'a> {
    /// A single user message event.
    User(&'a Event, &'a User),
    /// Text blocks and tool calls produced by the assistant in one contiguous run.
    Assistant(Vec<&'a Event>),
    /// A single tool result event.
    ToolResult(&'a Event, &'a ToolResult),
    /// A compaction summary event and its summary text.
    Compaction(&'a Event, &'a str),
}

/// Groups replayable `events` into transcript [`Unit`]s.
#[must_use]
pub fn units<'a>(events: &[&'a Event]) -> Vec<Unit<'a>> {
    let mut units = Vec::new();
    for &event in events {
        match &event.body {
            Body::User(user) => units.push(Unit::User(event, user)),
            Body::Assistant(_) | Body::ToolCall(_) => match units.last_mut() {
                Some(Unit::Assistant(run)) => run.push(event),
                _ => units.push(Unit::Assistant(vec![event])),
            },
            Body::ToolResult(result) => units.push(Unit::ToolResult(event, result)),
            Body::Compaction(compaction) => {
                units.push(Unit::Compaction(event, &compaction.summary));
            }
            Body::Thinking(_) | Body::Meta(_) => {}
        }
    }
    units
}

/// An assistant message with one text block and the tool calls that followed it.
#[derive(Debug)]
pub struct Reply<'a> {
    /// The event that opened this reply.
    pub event: &'a Event,
    /// Assistant text, or empty when the run starts with a tool call.
    pub text: &'a str,
    /// Tool calls following `text`.
    pub calls: Vec<&'a ToolCall>,
}

/// Splits an assistant `run` into [`Reply`] items so every text block starts a new reply.
#[must_use]
pub fn replies<'a>(run: &[&'a Event]) -> Vec<Reply<'a>> {
    let mut replies: Vec<Reply<'_>> = Vec::new();
    for &event in run {
        match &event.body {
            Body::Assistant(assistant) => replies.push(Reply {
                event,
                text: &assistant.text,
                calls: Vec::new(),
            }),
            Body::ToolCall(call) => match replies.last_mut() {
                Some(reply) => reply.calls.push(call),
                None => replies.push(Reply {
                    event,
                    text: "",
                    calls: vec![call],
                }),
            },
            _ => {}
        }
    }
    replies
}

/// Assistant text blocks paired with the tool calls that followed them.
#[derive(Debug)]
pub struct Segment<'a> {
    /// The event that opened this segment.
    pub event: &'a Event,
    /// Consecutive assistant text blocks before `calls`.
    pub texts: Vec<&'a str>,
    /// Tool calls following `texts`.
    pub calls: Vec<&'a ToolCall>,
}

/// Splits an assistant `run` into ordered [`Segment`]s where text after a call starts a new segment.
#[must_use]
pub fn segments<'a>(run: &[&'a Event]) -> Vec<Segment<'a>> {
    let mut segments: Vec<Segment<'_>> = Vec::new();
    for &event in run {
        match &event.body {
            Body::Assistant(assistant) => match segments.last_mut() {
                Some(segment) if segment.calls.is_empty() => segment.texts.push(&assistant.text),
                _ => segments.push(Segment {
                    event,
                    texts: vec![&assistant.text],
                    calls: Vec::new(),
                }),
            },
            Body::ToolCall(call) => match segments.last_mut() {
                Some(segment) => segment.calls.push(call),
                None => segments.push(Segment {
                    event,
                    texts: Vec::new(),
                    calls: vec![call],
                }),
            },
            _ => {}
        }
    }
    segments
}
