use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};
use unihistory_adapter_support::images;
use unihistory_adapter_support::normalize::{self, Content};
use unihistory_core::{Blobs, Body, Draft, Image, Thinking, ToolCall, ToolResult, time};

use super::archive::{self, AssetReader};

const GROK_RENDER_OPEN: &str = "<grok:render";
const GROK_RENDER_CLOSE: &str = "</grok:render>";
const ARGUMENT_OPEN: &str = "<argument";
const ARGUMENT_CLOSE: &str = "</argument>";

pub(super) fn drafts(
    entry: &Value,
    fallback_created: Option<&str>,
    assets: &mut AssetReader<'_>,
    blobs: &Blobs,
) -> Result<Vec<Draft>> {
    let responses = entry
        .get("responses")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if responses.is_empty() {
        return Ok(Vec::new());
    }

    let nodes: Vec<&Value> = responses
        .iter()
        .map(|wrapped| {
            wrapped
                .get("response")
                .filter(|value| value.is_object())
                .unwrap_or(wrapped)
        })
        .collect();
    let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(nodes.len());
    for (index, node) in nodes.iter().enumerate() {
        if let Some(id) = response_id(node) {
            by_id.insert(id, index);
        }
    }

    let active_indices = active_branch(
        &nodes,
        &by_id,
        entry["conversation"]["leaf_response_id"].as_str(),
    );
    let fallback_ts = fallback_created
        .map(str::to_owned)
        .or_else(|| {
            active_indices
                .first()
                .and_then(|&index| parse_timestamp(&nodes[index]["create_time"]))
        })
        .unwrap_or_else(time::now);

    let mut drafts = Vec::new();
    let mut last_model: Option<String> = None;

    for index in active_indices {
        let node = nodes[index];
        let timestamp =
            parse_timestamp(&node["create_time"]).unwrap_or_else(|| fallback_ts.clone());
        let entry_id = response_id(node).map(str::to_owned);
        match sender_kind(node) {
            Some(Sender::Human) => {
                let text = node["message"].as_str().unwrap_or_default().to_owned();
                let attached = load_attachments(node, assets, blobs)?;
                if let Some(body) = normalize::user(Content {
                    text,
                    images: attached,
                }) {
                    drafts.push(Draft {
                        timestamp,
                        native_entry_id: entry_id,
                        body,
                    });
                }
            }
            Some(Sender::Assistant) => {
                append_assistant_drafts(
                    node,
                    &nodes,
                    &by_id,
                    &timestamp,
                    entry_id.as_deref(),
                    &mut last_model,
                    &mut drafts,
                )?;
            }
            None => {}
        }
    }

    Ok(drafts)
}

fn append_assistant_drafts(
    node: &Value,
    nodes: &[&Value],
    by_id: &HashMap<&str, usize>,
    timestamp: &str,
    entry_id: Option<&str>,
    last_model: &mut Option<String>,
    drafts: &mut Vec<Draft>,
) -> Result<()> {
    let parent_human = node["parent_response_id"]
        .as_str()
        .and_then(|parent_id| by_id.get(parent_id).copied())
        .map(|parent_index| nodes[parent_index])
        .filter(|parent| sender_kind(parent) == Some(Sender::Human));
    if let Some(model) = response_model(node).or_else(|| parent_human.and_then(response_model))
        && last_model.as_deref() != Some(model)
    {
        drafts.push(Draft {
            timestamp: timestamp.to_owned(),
            native_entry_id: entry_id.map(str::to_owned),
            body: Body::Meta(json!({
                "type": "model",
                "provider": "xai",
                "model": model,
            })),
        });
        *last_model = Some(model.to_owned());
    }

    if let Some(thinking) = thinking_text(node) {
        let thinking_ts =
            parse_timestamp(&node["thinking_start_time"]).unwrap_or_else(|| timestamp.to_owned());
        drafts.push(Draft {
            timestamp: thinking_ts,
            native_entry_id: entry_id.map(str::to_owned),
            body: Body::Thinking(Thinking {
                text: thinking,
                signature: None,
            }),
        });
    }

    push_step_tools(node, timestamp, entry_id, drafts)?;

    if let Some(raw_text) = assistant_message(node) {
        let cards = citation_urls(node);
        let rendered = render_citations(raw_text, &cards);
        if let Some(body) = normalize::assistant(rendered.as_ref()) {
            drafts.push(Draft {
                timestamp: timestamp.to_owned(),
                native_entry_id: entry_id.map(str::to_owned),
                body,
            });
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sender {
    Human,
    Assistant,
}

fn sender_kind(node: &Value) -> Option<Sender> {
    let sender = node["sender"].as_str()?;
    if sender.eq_ignore_ascii_case("human") || sender.eq_ignore_ascii_case("user") {
        Some(Sender::Human)
    } else if sender.eq_ignore_ascii_case("assistant") {
        Some(Sender::Assistant)
    } else {
        None
    }
}

fn response_id(node: &Value) -> Option<&str> {
    node["_id"]
        .as_str()
        .or_else(|| node["response_id"].as_str())
        .filter(|id| !id.is_empty())
}

fn active_branch(
    nodes: &[&Value],
    by_id: &HashMap<&str, usize>,
    leaf_id: Option<&str>,
) -> Vec<usize> {
    let leaf = leaf_id.and_then(|id| by_id.get(id).copied()).or_else(|| {
        nodes
            .iter()
            .enumerate()
            .max_by_key(|(index, node)| (parse_timestamp_millis(&node["create_time"]), *index))
            .map(|(index, _)| index)
    });
    let Some(mut cursor) = leaf else {
        return Vec::new();
    };
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    while seen.insert(cursor) {
        chain.push(cursor);
        let Some(next) = nodes[cursor]["parent_response_id"]
            .as_str()
            .and_then(|parent_id| by_id.get(parent_id).copied())
        else {
            break;
        };
        cursor = next;
    }
    chain.reverse();
    chain
}

fn response_model(node: &Value) -> Option<&str> {
    let meta = &node["metadata"];
    let req_meta = &meta["request_metadata"];
    [
        &node["model"],
        &req_meta["resolved_model"],
        &req_meta["model"],
        &meta["requestModelDetails"]["modelId"],
        &meta["last_used_model"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|model| !model.is_empty())
}

fn thinking_text(node: &Value) -> Option<String> {
    if let Some(trace) = node["thinking_trace"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
    {
        return Some(trace.to_owned());
    }
    if let Some(traces) = node["agent_thinking_traces"].as_array() {
        let joined: Vec<&str> = traces
            .iter()
            .filter_map(|entry| entry["thinking_trace"].as_str())
            .filter(|text| !text.trim().is_empty())
            .collect();
        if !joined.is_empty() {
            return Some(joined.join("\n\n"));
        }
    }
    if let Some(steps) = node["steps"].as_array() {
        let mut parts = Vec::new();
        for step in steps {
            let tagged = &step["tagged_text"];
            for key in ["decision", "summary"] {
                if let Some(text) = tagged[key].as_str().filter(|text| !text.trim().is_empty()) {
                    parts.push(text);
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
    }
    None
}

fn push_step_tools(
    node: &Value,
    timestamp: &str,
    entry_id: Option<&str>,
    drafts: &mut Vec<Draft>,
) -> Result<()> {
    let Some(steps) = node["steps"].as_array() else {
        return Ok(());
    };
    let mut seen_calls = HashSet::new();
    let mut settled_results = HashSet::new();
    for step in steps {
        if let Some(cards) = step["tool_usage_cards"].as_array() {
            for card in cards {
                let id_value = &card["tool_usage_card_id"];
                if id_value.as_str().is_none_or(str::is_empty) {
                    continue;
                }
                let call_id = normalize::call_id(id_value)?;
                if !seen_calls.insert(call_id.clone()) {
                    continue;
                }
                let (name, input) = card["tool"]
                    .as_object()
                    .and_then(|tool| tool.iter().next())
                    .map_or_else(
                        || ("unknown", json!({})),
                        |(tool_name, payload)| {
                            let raw_input = if payload["args"].is_null() {
                                payload.clone()
                            } else {
                                payload["args"].clone()
                            };
                            (tool_name.as_str(), normalize::tool_input(raw_input))
                        },
                    );
                drafts.push(Draft {
                    timestamp: timestamp.to_owned(),
                    native_entry_id: entry_id.map(str::to_owned),
                    body: Body::ToolCall(ToolCall {
                        call_id,
                        name: name.to_owned(),
                        input,
                    }),
                });
            }
        }
        if let Some(results) = step["tool_usage_results"].as_array() {
            for item in results {
                let id_value = &item["tool_usage_card_id"];
                if id_value.as_str().is_none_or(str::is_empty) {
                    continue;
                }
                let call_id = normalize::call_id(id_value)?;
                if !settled_results.insert(call_id.clone()) {
                    continue;
                }
                let text = match &item["result"] {
                    Value::Null => String::new(),
                    Value::String(text) => text.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                drafts.push(Draft {
                    timestamp: timestamp.to_owned(),
                    native_entry_id: entry_id.map(str::to_owned),
                    body: Body::ToolResult(ToolResult {
                        call_id,
                        text,
                        images: Vec::new(),
                        is_error: false,
                    }),
                });
            }
        }
    }
    Ok(())
}

fn assistant_message(node: &Value) -> Option<&str> {
    if let Some(message) = node["message"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
    {
        return Some(message);
    }
    if node["partial"] != true {
        return None;
    }
    node["steps"]
        .as_array()?
        .iter()
        .filter_map(|step| step["tagged_text"]["assistant"].as_str())
        .rfind(|text| !text.trim().is_empty())
}

fn load_attachments(
    node: &Value,
    assets: &mut AssetReader<'_>,
    blobs: &Blobs,
) -> Result<Vec<Image>> {
    let Some(ids) = node["file_attachments"].as_array() else {
        return Ok(Vec::new());
    };
    let mut attached = Vec::new();
    for id in ids.iter().filter_map(Value::as_str) {
        let Some(bytes) = assets.read(id)? else {
            continue;
        };
        let Some(mime) = archive::detect_image_mime(&bytes) else {
            continue;
        };
        attached.push(images::store(blobs, mime, &bytes)?);
    }
    Ok(attached)
}

fn citation_urls(node: &Value) -> HashMap<String, String> {
    let mut urls = HashMap::new();
    let Some(cards) = node["card_attachments_json"].as_array() else {
        return urls;
    };
    for raw in cards.iter().filter_map(Value::as_str) {
        let Ok(card) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        let (Some(id), Some(url)) = (card["id"].as_str(), card["url"].as_str()) else {
            continue;
        };
        if !id.is_empty() && (url.starts_with("http://") || url.starts_with("https://")) {
            urls.insert(id.to_owned(), url.to_owned());
        }
    }
    urls
}

fn render_citations<'a>(message: &'a str, urls: &HashMap<String, String>) -> Cow<'a, str> {
    if !message.contains(GROK_RENDER_OPEN) {
        return Cow::Borrowed(message);
    }
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(start) = rest.find(GROK_RENDER_OPEN) {
        out.push_str(&rest[..start]);
        let after_name = &rest[start + GROK_RENDER_OPEN.len()..];
        let valid_boundary = after_name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_whitespace() || matches!(ch, '>' | '/'));
        if !valid_boundary {
            out.push_str(GROK_RENDER_OPEN);
            rest = after_name;
            continue;
        }
        let Some(open_end) = find_tag_end(after_name) else {
            out.push_str(&rest[start..]);
            return Cow::Owned(out);
        };
        let raw_attrs = &after_name[..open_end];
        let self_closing = raw_attrs.trim_end().ends_with('/');
        let attrs = raw_attrs.trim_end().strip_suffix('/').unwrap_or(raw_attrs);
        let after_open = &after_name[open_end + 1..];
        let (inner, next_rest) = if self_closing {
            ("", after_open)
        } else {
            let Some(close_start) = after_open.find(GROK_RENDER_CLOSE) else {
                out.push_str(&rest[start..]);
                return Cow::Owned(out);
            };
            (
                &after_open[..close_start],
                &after_open[close_start + GROK_RENDER_CLOSE.len()..],
            )
        };
        let card_id = attr_value(attrs, "card_id");
        let label = citation_argument(inner, "citation_id");
        let url = card_id.and_then(|id| urls.get(id)).map(String::as_str);
        match (url, label.filter(|value| !value.is_empty())) {
            (Some(url), Some(label)) => {
                out.push_str("[[");
                out.push_str(label);
                out.push_str("]](");
                push_escaped_url(&mut out, url);
                out.push(')');
            }
            (Some(url), None) => {
                out.push_str("[source](");
                push_escaped_url(&mut out, url);
                out.push(')');
            }
            (None, Some(label)) => {
                out.push('[');
                out.push_str(label);
                out.push(']');
            }
            (None, None) => {}
        }
        rest = next_rest;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn find_tag_end(input: &str) -> Option<usize> {
    let mut quote = None;
    for (index, ch) in input.char_indices() {
        match quote {
            Some(active) if ch == active => quote = None,
            None if matches!(ch, '"' | '\'') => quote = Some(ch),
            None if ch == '>' => return Some(index),
            Some(_) | None => {}
        }
    }
    None
}

fn attr_value<'a>(attrs: &'a str, target: &str) -> Option<&'a str> {
    let mut rest = attrs;
    while !rest.is_empty() {
        rest = rest.trim_start();
        let eq_pos = rest.find('=')?;
        let name = rest[..eq_pos].trim_end();
        let mut after_eq = rest[eq_pos + 1..].trim_start();
        let (value, tail) =
            if let Some(quote) = after_eq.chars().next().filter(|&c| matches!(c, '"' | '\'')) {
                after_eq = &after_eq[quote.len_utf8()..];
                let end = after_eq.find(quote)?;
                (&after_eq[..end], &after_eq[end + quote.len_utf8()..])
            } else {
                let end = after_eq
                    .find(|ch: char| ch.is_ascii_whitespace())
                    .unwrap_or(after_eq.len());
                (&after_eq[..end], &after_eq[end..])
            };
        if name == target {
            return Some(value);
        }
        rest = tail;
    }
    None
}

fn citation_argument<'a>(inner: &'a str, target_name: &str) -> Option<&'a str> {
    let mut rest = inner;
    while let Some(start) = rest.find(ARGUMENT_OPEN) {
        let after_name = &rest[start + ARGUMENT_OPEN.len()..];
        let valid_boundary = after_name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_whitespace() || ch == '>');
        if !valid_boundary {
            rest = after_name;
            continue;
        }
        let open_end = find_tag_end(after_name)?;
        let attrs = &after_name[..open_end];
        let after_open = &after_name[open_end + 1..];
        let close_start = after_open.find(ARGUMENT_CLOSE)?;
        if attr_value(attrs, "name") == Some(target_name) {
            return Some(after_open[..close_start].trim());
        }
        rest = &after_open[close_start + ARGUMENT_CLOSE.len()..];
    }
    None
}

fn push_escaped_url(out: &mut String, url: &str) {
    for ch in url.chars() {
        match ch {
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            ch if ch.is_ascii_whitespace() => out.push_str("%20"),
            ch => out.push(ch),
        }
    }
}

fn parse_timestamp(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => time::normalize(text),
        Value::Number(number) => number.as_i64().and_then(time::from_unix_millis),
        Value::Object(map) => match map.get("$date")? {
            Value::String(text) => time::normalize(text),
            Value::Number(number) => number.as_i64().and_then(time::from_unix_millis),
            Value::Object(inner) => inner
                .get("$numberLong")
                .and_then(Value::as_str)
                .and_then(|digits| digits.parse::<i64>().ok())
                .and_then(time::from_unix_millis),
            _ => None,
        },
        _ => None,
    }
}

fn parse_timestamp_millis(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => time::parse(text).map(|_| time::unix_millis(text)),
        Value::Number(number) => number.as_i64(),
        Value::Object(map) => match map.get("$date")? {
            Value::String(text) => time::parse(text).map(|_| time::unix_millis(text)),
            Value::Number(number) => number.as_i64(),
            Value::Object(inner) => inner
                .get("$numberLong")
                .and_then(Value::as_str)
                .and_then(|digits| digits.parse::<i64>().ok()),
            _ => None,
        },
        _ => None,
    }
}
