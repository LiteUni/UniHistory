use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::{fs, str};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use unihistory_adapter_support::normalize::{self, Content};
use unihistory_adapter_support::{images, json, tool_order};
use unihistory_core::{Blobs, Body, Compaction, Draft, Image, Thinking, ToolCall, ToolResult};

pub(super) struct Message {
    pub(super) id: String,
    pub(super) data: Value,
    pub(super) parts: Vec<Value>,
}

type ArtifactDirs = HashMap<PathBuf, Option<Vec<(String, PathBuf)>>>;

pub(super) fn read(
    messages: &[Message],
    revert: Option<String>,
    created: &str,
    blobs: &Blobs,
    artifacts: &Path,
) -> Result<Vec<Draft>> {
    let revert = revert
        .map(|value| serde_json::from_str::<Value>(&value).context("parsing ZCode session revert"))
        .transpose()?;
    let branch = active_branch(messages, revert.as_ref());
    let mut prefixes: Vec<Vec<Draft>> = (0..branch.len()).map(|_| Vec::new()).collect();
    let mut entries: Vec<Vec<Draft>> = (0..branch.len()).map(|_| Vec::new()).collect();
    let mut artifact_dirs = ArtifactDirs::new();
    let mut model = None;

    for (index, message) in branch.iter().enumerate() {
        let timestamp = json::timestamp_from_millis(&message.data["time"]["created"], created);
        if let Some(boundary) = compaction_boundary(&message.parts) {
            if let Some((target, entry)) =
                parse_compaction(message, boundary, &timestamp, &branch[..index])
            {
                match target {
                    Some(target) => prefixes[target].push(entry),
                    None => entries[index].push(entry),
                }
            }
            continue;
        }
        match message.data["role"].as_str() {
            Some("user") if message.data["synthetic"] != true => {
                if let Some(entry) =
                    parse_user(message, &timestamp, blobs, artifacts, &mut artifact_dirs)?
                {
                    entries[index].push(entry);
                }
            }
            Some("assistant") => {
                let mut parsed =
                    parse_assistant(message, &timestamp, blobs, artifacts, &mut artifact_dirs)?;
                if !parsed.is_empty()
                    && let Some(meta) = model_meta(message, &timestamp, &mut model)
                {
                    parsed.insert(0, meta);
                }
                entries[index] = parsed;
            }
            _ => {}
        }
    }
    Ok(prefixes
        .into_iter()
        .zip(entries)
        .flat_map(|(prefix, entry)| prefix.into_iter().chain(entry))
        .collect())
}

fn compaction_boundary(parts: &[Value]) -> Option<&Value> {
    parts.iter().find(|part| {
        part["type"] == "compaction"
            && (!part["compactBoundary"].is_null() || part["timelineStatus"].is_null())
    })
}

fn parse_compaction(
    message: &Message,
    boundary: &Value,
    timestamp: &str,
    earlier: &[&Message],
) -> Option<(Option<usize>, Draft)> {
    let summary = text(&message.parts, true);
    if summary.trim().is_empty() {
        return None;
    }
    let entry = Draft {
        timestamp: timestamp.to_owned(),
        native_entry_id: Some(message.id.clone()),
        body: Body::Compaction(Compaction { summary }),
    };
    let head = boundary["compactBoundary"]["preservedSegment"]["headMessageId"].as_str();
    let target = head.and_then(|head| earlier.iter().position(|earlier| earlier.id == head));
    Some((target, entry))
}

fn parse_user(
    message: &Message,
    timestamp: &str,
    blobs: &Blobs,
    artifacts: &Path,
    artifact_dirs: &mut ArtifactDirs,
) -> Result<Option<Draft>> {
    let mut attached = Vec::new();
    for part in &message.parts {
        if part["type"] == "file" {
            attached.extend(file_image(blobs, artifacts, part, artifact_dirs)?);
        }
    }
    Ok(normalize::user(Content {
        text: text(&message.parts, false),
        images: attached,
    })
    .map(|body| Draft {
        timestamp: timestamp.to_owned(),
        native_entry_id: Some(message.id.clone()),
        body,
    }))
}

fn parse_assistant(
    message: &Message,
    timestamp: &str,
    blobs: &Blobs,
    artifacts: &Path,
    artifact_dirs: &mut ArtifactDirs,
) -> Result<Vec<Draft>> {
    let draft = |body, native_entry_id| Draft {
        timestamp: timestamp.to_owned(),
        native_entry_id,
        body,
    };
    let discarded = message.data["error"]["name"] == "StreamRecoveryDiscarded";
    let mut entries = Vec::new();
    let mut results = Vec::new();
    for part in ordered_blocks(&message.parts) {
        let id = json::string(&part["id"]);
        match part["type"].as_str() {
            Some("text") if !discarded && part["ignored"] != true => {
                if let Some(body) = part["text"].as_str().and_then(normalize::assistant) {
                    entries.push(draft(body, id));
                }
            }
            Some("reasoning") if !discarded => {
                if let Some(text) = json::string(&part["text"]) {
                    entries.push(draft(
                        Body::Thinking(Thinking {
                            text,
                            signature: None,
                        }),
                        id,
                    ));
                }
            }
            Some("tool") => {
                let state = &part["state"];
                if tool_order::synthetic_call_id(state).is_none() {
                    entries.push(draft(
                        Body::ToolCall(ToolCall {
                            call_id: normalize::call_id(&part["callID"])?,
                            name: part["tool"].as_str().unwrap_or("unknown").to_owned(),
                            input: normalize::tool_input(state["input"].clone()),
                        }),
                        id.clone(),
                    ));
                }
                if let Some(body) = tool_result(blobs, artifacts, part, artifact_dirs)? {
                    results.push(draft(body, id));
                }
            }
            _ => {}
        }
    }
    entries.extend(results);
    Ok(entries)
}

fn ordered_blocks(parts: &[Value]) -> Vec<&Value> {
    let mut last_tools = HashMap::new();
    for (part_index, part) in parts.iter().enumerate() {
        if part["type"] == "tool" && part["state"]["input"]["source"] != "browser_turn_end" {
            last_tools.insert(part["callID"].as_str(), part_index);
        }
    }
    let complete_indices = parts
        .iter()
        .filter(|part| {
            matches!(part["type"].as_str(), Some("text" | "reasoning" | "tool"))
                && !(part["type"] == "tool"
                    && part["state"]["input"]["source"] == "browser_turn_end")
        })
        .all(|part| part["blockIndex"].as_u64().is_some());
    let mut blocks: Vec<&Value> = parts
        .iter()
        .enumerate()
        .filter_map(|(part_index, part)| match part["type"].as_str() {
            Some("text" | "reasoning") => Some(part),
            Some("tool") if last_tools.get(&part["callID"].as_str()) == Some(&part_index) => {
                Some(part)
            }
            _ => None,
        })
        .collect();
    if complete_indices {
        blocks.sort_by_key(|part| part["blockIndex"].as_u64());
    }
    blocks
}

fn model_meta(
    message: &Message,
    timestamp: &str,
    last_model: &mut Option<(String, String)>,
) -> Option<Draft> {
    let (Some(provider), Some(id)) = (
        message.data["providerId"].as_str(),
        message.data["modelId"].as_str(),
    ) else {
        return None;
    };
    if provider.is_empty()
        || id.is_empty()
        || last_model
            .as_ref()
            .is_some_and(|(prev_provider, prev_id)| prev_provider == provider && prev_id == id)
    {
        return None;
    }
    *last_model = Some((provider.to_owned(), id.to_owned()));
    Some(Draft {
        timestamp: timestamp.to_owned(),
        native_entry_id: Some(message.id.clone()),
        body: Body::Meta(json!({"type": "model", "provider": provider, "model": id})),
    })
}

fn active_branch<'a>(messages: &'a [Message], revert: Option<&Value>) -> Vec<&'a Message> {
    let Some(revert) = revert else {
        return messages.iter().collect();
    };
    let Some(target) = revert["targetMessageID"]
        .as_str()
        .filter(|target| !target.is_empty())
    else {
        return messages.iter().collect();
    };
    let target_index = messages.iter().position(|message| message.id == target);
    let kept_ids = revert["keptMessageIDs"].as_array();
    let mut kept: Vec<&Message> = kept_ids.map_or_else(
        || {
            messages[..target_index.unwrap_or(messages.len())]
                .iter()
                .collect()
        },
        |ids| {
            let by_id: HashMap<&str, &Message> = messages
                .iter()
                .map(|message| (message.id.as_str(), message))
                .collect();
            ids.iter()
                .filter_map(|id| by_id.get(id.as_str()?).copied())
                .collect()
        },
    );
    if let Some(cut) = revert["branchCutAfterMessageID"]
        .as_str()
        .filter(|cut| !cut.is_empty())
    {
        if let Some(index) = messages.iter().position(|message| message.id == cut) {
            kept.extend(&messages[index + 1..]);
        }
        return kept;
    }
    if kept_ids.is_none() && target_index.is_none() {
        return messages.iter().collect();
    }
    if let Some(created) = revert["createdMessageID"]
        .as_str()
        .filter(|created| !created.is_empty())
        && let Some(index) = messages.iter().position(|message| message.id == created)
    {
        kept.extend(&messages[index..]);
    }
    kept
}

fn text(parts: &[Value], include_synthetic: bool) -> String {
    parts
        .iter()
        .filter(|part| {
            part["type"] == "text"
                && part["ignored"] != true
                && (include_synthetic || part["synthetic"] != true)
        })
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_result(
    blobs: &Blobs,
    artifacts: &Path,
    part: &Value,
    artifact_dirs: &mut ArtifactDirs,
) -> Result<Option<Body>> {
    let state = &part["state"];
    let mut attached = Vec::new();
    let (text, is_error) = match state["status"].as_str() {
        Some("completed") => {
            if let Some(attachments) = state["attachments"].as_array() {
                for attachment in attachments {
                    attached.extend(file_image(blobs, artifacts, attachment, artifact_dirs)?);
                }
            }
            (state["output"].as_str(), false)
        }
        Some("error") => {
            if let Some(urls) = state["metadata"]["unihistory"]["images"].as_array() {
                for url in urls {
                    if let Some(url) = url.as_str() {
                        attached.extend(images::from_data_url(blobs, url)?);
                    }
                }
            }
            (
                state["metadata"]["modelContent"]
                    .as_str()
                    .or_else(|| state["error"].as_str()),
                true,
            )
        }
        _ => return Ok(None),
    };
    Ok(Some(Body::ToolResult(ToolResult {
        call_id: tool_order::synthetic_call_id(state).map_or_else(
            || normalize::call_id(&part["callID"]),
            |id| Ok(id.to_owned()),
        )?,
        text: text.unwrap_or_default().to_owned(),
        images: attached,
        is_error,
    })))
}

fn file_image(
    blobs: &Blobs,
    artifacts: &Path,
    part: &Value,
    artifact_dirs: &mut ArtifactDirs,
) -> Result<Option<Image>> {
    if part["type"] != "file"
        || !part["mime"]
            .as_str()
            .is_some_and(|mime| mime.starts_with("image/"))
    {
        return Ok(None);
    }
    if let Some(url) = part["url"].as_str().filter(|url| url.starts_with("data:")) {
        return images::from_data_url(blobs, url);
    }
    let uri = [
        part["metadata"]["artifactUri"].as_str(),
        part["url"].as_str(),
    ]
    .into_iter()
    .flatten()
    .find_map(|url| url.strip_prefix("zcode-artifact://"));
    let Some((session, artifact)) = uri.and_then(|uri| uri.split_once('/')) else {
        return Ok(None);
    };
    let (Some(session), Some(artifact)) = (percent_decode(session), percent_decode(artifact))
    else {
        return Ok(None);
    };
    if session.is_empty() || artifact.is_empty() {
        return Ok(None);
    }
    let directory: String = session
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    if matches!(directory.as_str(), "." | "..") {
        return Ok(None);
    }
    let directory = artifacts.join(directory);
    let entries = if let Some(entries) = artifact_dirs.get(&directory) {
        entries.as_deref()
    } else {
        let loaded = match fs::read_dir(&directory) {
            Ok(entries) => {
                let mut list = Vec::new();
                for entry in entries {
                    let entry = entry?;
                    list.push((
                        entry.file_name().to_string_lossy().into_owned(),
                        entry.path(),
                    ));
                }
                Some(list)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", directory.display()));
            }
        };
        artifact_dirs.entry(directory).or_insert(loaded).as_deref()
    };
    for (name, path) in entries.into_iter().flatten() {
        if name.contains(&artifact) {
            let url =
                fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
            return images::from_data_url(blobs, &url);
        }
    }
    Ok(None)
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}
