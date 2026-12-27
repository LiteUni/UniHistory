use anyhow::Result;
use serde_json::{Value, json};
use unihistory_adapter_support::model::LEGACY_PLACEHOLDER;
use unihistory_adapter_support::normalize::{self, Content};
use unihistory_adapter_support::{images, json, tool_order};
use unihistory_core::{
    Blobs, Body, Compaction, Draft, Image, Info, NativeRead, Progress, Thinking, ToolCall,
    ToolResult, time,
};

use crate::writer::bundle::UNNAMED;

// Tool results follow the step that produced them, where the model saw them, and a compaction request with its summary reply becomes one compaction.
pub(crate) fn parse(bundle: &Value, blobs: &Blobs) -> Result<NativeRead> {
    let session = &bundle["info"];
    let created = session["time"]["created"]
        .as_i64()
        .and_then(time::from_unix_millis);
    let fallback = created.clone().unwrap_or_else(time::now);
    let mut drafts = Vec::new();
    let mut compacting = false;
    let mut model: Option<(String, String)> = None;
    let messages = bundle["messages"].as_array().map_or(&[][..], Vec::as_slice);
    for message in messages {
        let head = &message["info"];
        let parts = message["parts"].as_array().map_or(&[][..], Vec::as_slice);
        let timestamp = json::timestamp_from_millis(&head["time"]["created"], &fallback);
        match head["role"].as_str().unwrap_or_default() {
            "user" if parts.iter().any(|part| part["type"] == "compaction") => compacting = true,
            "user" => {
                if let Some(body) = user_body(parts, blobs)? {
                    drafts.push(draft(&timestamp, body, &head["id"]));
                }
            }
            "assistant" if compacting && head["summary"] == true => {
                compacting = false;
                let summary = text(parts);
                if !summary.trim().is_empty() {
                    drafts.push(draft(
                        &timestamp,
                        Body::Compaction(Compaction { summary }),
                        &head["id"],
                    ));
                }
            }
            "assistant" => {
                drafts.extend(assistant_drafts(
                    head, parts, &timestamp, blobs, &mut model,
                )?);
            }
            _ => {}
        }
    }
    let info = Info {
        cwd: json::string(&session["directory"]),
        title: named(json::string(&session["title"])),
        created,
    };
    Ok(NativeRead {
        info,
        drafts,
        continued: false,
        progress: Progress {
            offset: 0,
            tail_hash: String::new(),
            leaf: None,
        },
    })
}

fn draft(timestamp: &str, body: Body, native_entry_id: &Value) -> Draft {
    Draft {
        timestamp: timestamp.to_owned(),
        native_entry_id: json::string(native_entry_id),
        body,
    }
}

fn user_body(parts: &[Value], blobs: &Blobs) -> Result<Option<Body>> {
    let mut attached = Vec::new();
    for part in parts {
        if part["type"] == "file" {
            attached.extend(file_image(blobs, part)?);
        }
    }
    Ok(normalize::user(Content {
        text: text(parts),
        images: attached,
    }))
}

fn assistant_drafts(
    head: &Value,
    parts: &[Value],
    timestamp: &str,
    blobs: &Blobs,
    model: &mut Option<(String, String)>,
) -> Result<Vec<Draft>> {
    let mut drafts = Vec::new();
    let mut results = Vec::new();
    for part in parts {
        match part["type"].as_str().unwrap_or_default() {
            "text" if part["ignored"] != true => {
                if let Some(body) = part["text"].as_str().and_then(normalize::assistant) {
                    drafts.push(draft(timestamp, body, &part["id"]));
                }
            }
            "reasoning" => {
                if let Some(text) = json::string(&part["text"]) {
                    let thinking = Body::Thinking(Thinking {
                        text,
                        signature: None,
                    });
                    drafts.push(draft(timestamp, thinking, &part["id"]));
                }
            }
            "tool" => {
                if tool_order::synthetic_call_id(&part["state"]).is_none() {
                    drafts.push(draft(timestamp, tool_call(part)?, &part["id"]));
                }
                if let Some(result) = tool_result(blobs, part)? {
                    results.push(draft(timestamp, result, &part["id"]));
                }
            }
            "step-start" | "step-finish" => drafts.append(&mut results),
            _ => {}
        }
    }
    drafts.append(&mut results);
    if !drafts.is_empty()
        && head["summary"] != true
        && let (Some(provider), Some(id)) = (head["providerID"].as_str(), head["modelID"].as_str())
        && !provider.is_empty()
        && provider != LEGACY_PLACEHOLDER
        && !id.is_empty()
        && model
            .as_ref()
            .is_none_or(|(previous_provider, previous_id)| {
                previous_provider != provider || previous_id != id
            })
    {
        drafts.insert(
            0,
            draft(
                timestamp,
                Body::Meta(json!({"type": "model", "provider": provider, "model": id})),
                &head["id"],
            ),
        );
        *model = Some((provider.to_owned(), id.to_owned()));
    }
    Ok(drafts)
}

// A placeholder title is no title, so it never replaces a real one.
pub(crate) fn named(title: Option<String>) -> Option<String> {
    title.filter(|title| !title.is_empty() && !title.starts_with(UNNAMED))
}

fn tool_call(part: &Value) -> Result<Body> {
    Ok(Body::ToolCall(ToolCall {
        call_id: normalize::call_id(&part["callID"])?,
        name: part["tool"].as_str().unwrap_or("unknown").to_owned(),
        input: normalize::tool_input(part["state"]["input"].clone()),
    }))
}

// Pending and running calls have no result yet.
fn tool_result(blobs: &Blobs, part: &Value) -> Result<Option<Body>> {
    let state = &part["state"];
    let (text, attached, is_error) = match state["status"].as_str().unwrap_or_default() {
        "completed" => {
            let attachments = state["attachments"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            let mut attached = Vec::new();
            for attachment in attachments {
                attached.extend(file_image(blobs, attachment)?);
            }
            (state["output"].as_str(), attached, false)
        }
        "error" => {
            let mut attached = Vec::new();
            if let Some(urls) = state["metadata"]["unihistory"]["images"].as_array() {
                for url in urls {
                    if let Some(url) = url.as_str() {
                        attached.extend(images::from_data_url(blobs, url)?);
                    }
                }
            }
            (state["error"].as_str(), attached, true)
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

fn text(parts: &[Value]) -> String {
    let mut texts = Vec::new();
    for part in parts {
        if part["type"] == "text"
            && part["ignored"] != true
            && let Some(text) = part["text"].as_str()
        {
            texts.push(text);
        }
    }
    texts.join("\n")
}

fn file_image(blobs: &Blobs, part: &Value) -> Result<Option<Image>> {
    match (part["mime"].as_str(), part["url"].as_str()) {
        (Some(mime), Some(url)) if mime.starts_with("image/") => images::from_data_url(blobs, url),
        _ => Ok(None),
    }
}
