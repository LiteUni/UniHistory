//! Ordering and synthetic-marker helpers for tool calls and results.

use std::collections::{HashMap, VecDeque};

use serde_json::{Value, json};
use unihistory_core::{Body, Event, ToolCall, ToolResult};

use crate::identifiers;

/// Tracks recorded tool calls and pending call order to pair results in place or synthesize entries.
#[derive(Debug, Default)]
pub struct ToolOrder<'a> {
    calls: HashMap<&'a str, (&'a ToolCall, usize, usize)>,
    pending: VecDeque<&'a str>,
}

/// Where a tool result belongs in the exported native message list.
#[derive(Clone, Copy, Debug)]
pub enum Placement<'a> {
    /// Pair directly with the existing call part at `(message, part)`.
    InPlace {
        /// Index of the message containing the call.
        message: usize,
        /// Index of the call part within `message`.
        part: usize,
    },
    /// Emit a synthetic call carrying the original call if one was recorded.
    Synthetic(Option<&'a ToolCall>),
}

/// Synthetic tool call fields emitted when a result arrives out of order.
#[derive(Debug)]
pub struct Synthetic<'a> {
    /// Generated synthetic tool call id.
    pub id: String,
    /// Tool name from the original call, or `"unknown"`.
    pub name: &'a str,
    /// Tool input object from the original call, or `{}`.
    pub input: Value,
    /// Metadata marker preserving the original `call_id`.
    pub marker: Value,
}

impl<'a> ToolOrder<'a> {
    /// Records the message and part position of `call`.
    pub fn insert(&mut self, call: &'a ToolCall, message: usize, part: usize) {
        self.calls.insert(&call.call_id, (call, message, part));
    }

    /// Replaces the pending call queue with tool calls from `events`.
    pub fn assistant(&mut self, events: &[&'a Event]) {
        self.pending = events
            .iter()
            .filter_map(|&event| match &event.body {
                Body::ToolCall(call) => Some(call.call_id.as_str()),
                _ => None,
            })
            .collect();
    }

    /// Clears any pending unmatched tool calls.
    pub fn clear(&mut self) {
        self.pending.clear();
    }

    /// Determines whether `result` pairs in place with the next pending call or needs a synthetic call.
    ///
    /// # Panics
    ///
    /// Panics if a call queued by [`Self::assistant`] was not recorded via [`Self::insert`].
    pub fn result(&mut self, result: &ToolResult) -> Placement<'a> {
        let call = self.calls.get(result.call_id.as_str()).copied();
        if self.pending.front().copied() == Some(result.call_id.as_str()) {
            let _ = self.pending.pop_front();
            let (_, message, part) = call.expect("pending tool calls are recorded");
            Placement::InPlace { message, part }
        } else {
            self.pending.clear();
            Placement::Synthetic(call.map(|(call, ..)| call))
        }
    }
}

/// Builds a [`Synthetic`] wrapper for an out-of-order or orphaned tool `result`.
#[must_use]
pub fn synthetic<'a>(result: &ToolResult, call: Option<&'a ToolCall>) -> Synthetic<'a> {
    Synthetic {
        id: format!("unihistory-synthetic-{}", identifiers::uuid_v4()),
        name: call.map_or("unknown", |call| call.name.as_str()),
        input: call.map_or_else(|| json!({}), |call| call.input.clone()),
        marker: json!({"synthetic": true, "call_id": result.call_id}),
    }
}

/// Stores `marker` under `state["metadata"]["unihistory"]` when present.
pub fn set_marker(state: &mut Value, marker: Option<Value>) {
    if let Some(marker) = marker {
        state["metadata"]["unihistory"] = marker;
    }
}

/// Reads the original `call_id` back from a synthetic tool marker stored on `state`.
#[must_use]
pub fn synthetic_call_id(state: &Value) -> Option<&str> {
    let marker = &state["metadata"]["unihistory"];
    (marker["synthetic"] == true)
        .then(|| marker["call_id"].as_str())
        .flatten()
}
