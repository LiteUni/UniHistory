use anyhow::Result;
use serde_json::{Value, json};
use unihistory_adapter_support::model::LEGACY_PLACEHOLDER;
use unihistory_adapter_support::normalize::{self, Content};
use unihistory_adapter_support::{images, json, tool_order};
use unihistory_core::{
    Blobs, Body, Compaction, Draft, Image, Info, NativeRead, Progress, Thinking, ToolCall,
    ToolResult, time,
};

// An OpenCode 2 export: flat typed messages, with each tool's result in its call's state.
pub(crate) fn parse(data: &Value, blobs: &Blobs) -> Result<NativeRead> {
    let session = &data["info"];
    let created = session["time"]["created"]
        .as_i64()
        .and_then(time::from_unix_millis);
    let fallback = created.clone().unwrap_or_else(time::now);
    let mut drafts = Vec::new();
    let mut last_model: Option<(String, String)> = None;
    let messages = data["messages"].as_array().map_or(&[][..], Vec::as_slice);
    for message in messages {
        let timestamp = json::timestamp_from_millis(&message["time"]["created"], &fallback);
        let bodies = match message["type"].as_str().unwrap_or_default() {
            "user" => user_body(message, blobs)?.into_iter().collect(),
            "assistant" => assistant_bodies(message, blobs, &mut last_model)?,
            "compaction" if message["status"] == "completed" => {
                // A provider compaction keeps only an opaque checkpoint, so the visible history stays in force.
                vec![json::string(&message["summary"]).map_or_else(
                    || Body::Meta(json!({"type": "compaction"})),
                    |summary| Body::Compaction(Compaction { summary }),
                )]
            }
            "model-switched" => {
                let model = &message["model"];
                let provider = model["providerID"].as_str().unwrap_or_default();
                let id = model["id"].as_str().unwrap_or_default();
                last_model = Some((provider.to_owned(), id.to_owned()));
                vec![Body::Meta(
                    json!({"type": "model", "model": format!("{provider}/{id}")}),
                )]
            }
            _ => Vec::new(),
        };
        for body in bodies {
            drafts.push(Draft {
                timestamp: timestamp.clone(),
                native_entry_id: json::string(&message["id"]),
                body,
            });
        }
    }
    let info = Info {
        cwd: json::string(&session["location"]["directory"]),
        title: json::string(&session["title"]),
        created,
    };
    Ok(NativeRead {
        info,
        drafts,
        continued: false,
        progress: Progress::default(),
    })
}

fn user_body(message: &Value, blobs: &Blobs) -> Result<Option<Body>> {
    let files = message["files"].as_array().map_or(&[][..], Vec::as_slice);
    let mut attached = Vec::new();
    for file in files {
        attached.extend(file_image(blobs, file)?);
    }
    Ok(normalize::user(Content {
        text: message["text"].as_str().unwrap_or_default().to_owned(),
        images: attached,
    }))
}

// Results follow the message whose calls produced them, where the model saw them.
fn assistant_bodies(
    message: &Value,
    blobs: &Blobs,
    last_model: &mut Option<(String, String)>,
) -> Result<Vec<Body>> {
    let content = message["content"].as_array().map_or(&[][..], Vec::as_slice);
    let mut bodies = Vec::new();
    let mut results = Vec::new();
    for block in content {
        match block["type"].as_str().unwrap_or_default() {
            "text" => bodies.extend(block["text"].as_str().and_then(normalize::assistant)),
            "reasoning" => {
                if let Some(text) = json::string(&block["text"]) {
                    bodies.push(Body::Thinking(Thinking {
                        text,
                        signature: None,
                    }));
                }
            }
            "tool" => {
                if tool_order::synthetic_call_id(&block["state"]).is_none() {
                    bodies.push(Body::ToolCall(ToolCall {
                        call_id: normalize::call_id(&block["id"])?,
                        name: block["name"].as_str().unwrap_or("unknown").to_owned(),
                        input: normalize::tool_input(block["state"]["input"].clone()),
                    }));
                }
                results.extend(tool_result(blobs, block)?);
            }
            _ => {}
        }
    }
    bodies.extend(results);
    let model = &message["model"];
    if !bodies.is_empty()
        && let (Some(provider), Some(id)) = (model["providerID"].as_str(), model["id"].as_str())
        && !provider.is_empty()
        && provider != LEGACY_PLACEHOLDER
        && !id.is_empty()
        && last_model
            .as_ref()
            .is_none_or(|(previous_provider, previous_id)| {
                previous_provider != provider || previous_id != id
            })
    {
        let name = format!("{provider}/{id}");
        bodies.insert(0, Body::Meta(json!({"type": "model", "model": name})));
        *last_model = Some((provider.to_owned(), id.to_owned()));
    }
    Ok(bodies)
}

// Running and streaming tools have no result yet.
fn tool_result(blobs: &Blobs, tool: &Value) -> Result<Option<Body>> {
    let state = &tool["state"];
    let blocks = state["content"].as_array().map_or(&[][..], Vec::as_slice);
    let mut attached = Vec::new();
    for block in blocks {
        if block["type"] == "file" {
            attached.extend(images::from_data_url(
                blobs,
                block["uri"].as_str().unwrap_or_default(),
            )?);
        }
    }
    let (text, is_error) = match state["status"].as_str().unwrap_or_default() {
        "completed" => (json::texts(blocks, &["text"]), false),
        "error" => (
            state["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            true,
        ),
        _ => return Ok(None),
    };
    Ok(Some(Body::ToolResult(ToolResult {
        call_id: tool_order::synthetic_call_id(state)
            .map_or_else(|| normalize::call_id(&tool["id"]), |id| Ok(id.to_owned()))?,
        text,
        images: attached,
        is_error,
    })))
}

// Inline files carry their bytes as base64, others refer to a URI that only a data URL makes portable.
fn file_image(blobs: &Blobs, file: &Value) -> Result<Option<Image>> {
    let Some(mime) = file["mime"]
        .as_str()
        .filter(|mime| mime.starts_with("image/"))
    else {
        return Ok(None);
    };
    if file["source"]["type"] == "uri" {
        return images::from_data_url(blobs, file["source"]["uri"].as_str().unwrap_or_default());
    }
    file["data"].as_str().and_then(images::decode).map_or_else(
        || Ok(None),
        |bytes| images::store(blobs, mime, &bytes).map(Some),
    )
}
