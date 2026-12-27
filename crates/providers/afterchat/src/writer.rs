use std::fmt::Write as _;

use anyhow::Result;
use serde_json::{Map, Value};
use unihistory_adapter_support::images;
use unihistory_adapter_support::model::UNKNOWN;
use unihistory_core::replay::Model;
use unihistory_core::{Blobs, Body, Export};

use super::markdown;

const USER_HEADER: &str = "### 🧑‍💻 User";
const ASSISTANT_HEADER: &str = "### 🤖 Assistant";

struct EventBlock {
    header: &'static str,
    visible: String,
    fields: Map<String, Value>,
}

/// Returns the expected `AfterChat` role header and visible Markdown body (without trailing image lines) for `body`.
pub(super) fn expected_visible(body: &Body) -> Result<Option<(&'static str, String)>> {
    match body {
        Body::User(user) => Ok(Some((USER_HEADER, markdown::strip_hashes(&user.text)))),
        Body::Assistant(assistant) => Ok(Some((
            ASSISTANT_HEADER,
            markdown::strip_hashes(&assistant.text),
        ))),
        Body::ToolCall(call) => {
            let pretty_input = serde_json::to_string_pretty(&call.input)?;
            let visible = format!(
                "**Tool Call:** {} ({})\n\n{}",
                markdown::inline_code(&call.name),
                markdown::inline_code(&call.call_id),
                markdown::code_fence(&pretty_input, "json")
            );
            Ok(Some((ASSISTANT_HEADER, visible)))
        }
        Body::ToolResult(result) => {
            let label = if result.is_error {
                "Tool Error"
            } else {
                "Tool Result"
            };
            let mut visible = format!("**{label}:** {}", markdown::inline_code(&result.call_id));
            if !result.text.is_empty() || result.images.is_empty() {
                visible.push_str("\n\n");
                visible.push_str(&markdown::code_fence(&result.text, "text"));
            }
            Ok(Some((USER_HEADER, visible)))
        }
        Body::Compaction(compaction) => Ok(Some((
            ASSISTANT_HEADER,
            format!(
                "**Context Summary**\n\n{}",
                markdown::strip_hashes(&compaction.summary)
            ),
        ))),
        Body::Thinking(_) | Body::Meta(_) => Ok(None),
    }
}

pub(super) fn render(export: &Export<'_>, native_id: &str, blobs: &Blobs) -> Result<String> {
    let mut out = String::from("## Metadata\n\n");
    let model_label = export
        .models
        .last()
        .map_or_else(|| UNKNOWN.to_owned(), format_model_label);
    writeln!(
        out,
        "- **Model:** {}",
        markdown::format_meta_value(&model_label)
    )
    .expect("writing to a string cannot fail");
    writeln!(
        out,
        "- **Time:** {}",
        markdown::format_afterchat_time(export.created)
    )
    .expect("writing to a string cannot fail");
    writeln!(
        out,
        "- **Session ID:** {}",
        markdown::format_meta_value(native_id)
    )
    .expect("writing to a string cannot fail");
    if let Some(title) = export.title.filter(|title| !title.trim().is_empty()) {
        writeln!(out, "- **Title:** {}", markdown::format_meta_value(title))
            .expect("writing to a string cannot fail");
    }
    writeln!(
        out,
        "- **Working Directory:** {}",
        markdown::format_meta_value(&export.cwd.to_string_lossy())
    )
    .expect("writing to a string cannot fail");

    out.push_str("\n## Conversation\n");

    let mut last_model: Option<(Option<String>, String)> = None;
    for event in export.events {
        let Some(block) = render_event_block(&event.body, blobs)? else {
            continue;
        };

        let mut meta = Map::new();
        meta.insert("v".to_owned(), Value::from(1));
        meta.insert(
            "digest".to_owned(),
            Value::String(markdown::digest_body(&block.visible)),
        );
        meta.insert("ts".to_owned(), Value::String(event.timestamp.clone()));
        if let Some(model) = export.models.at(event) {
            let key = (model.provider.map(str::to_owned), model.id.to_owned());
            if last_model.as_ref() != Some(&key) {
                let mut model_obj = Map::new();
                if let Some(provider) = model.provider {
                    model_obj.insert("provider".to_owned(), Value::String(provider.to_owned()));
                }
                model_obj.insert("model".to_owned(), Value::String(model.id.to_owned()));
                meta.insert("model".to_owned(), Value::Object(model_obj));
                last_model = Some(key);
            }
        }
        meta.extend(block.fields);
        let comment_line = markdown::encode_meta_comment(&Value::Object(meta));
        writeln!(
            out,
            "\n{}\n\n{comment_line}\n{}",
            block.header, block.visible
        )
        .expect("writing to a string cannot fail");
    }

    Ok(out)
}

fn render_event_block(body: &Body, blobs: &Blobs) -> Result<Option<EventBlock>> {
    match body {
        Body::User(user) => {
            if user.text.is_empty() && user.images.is_empty() {
                return Ok(None);
            }
            let Some((header, mut visible)) = expected_visible(body)? else {
                return Ok(None);
            };
            if !user.images.is_empty() {
                if !visible.is_empty() {
                    visible.push_str("\n\n");
                }
                push_images(&mut visible, &user.images, blobs)?;
            }
            let mut fields = Map::new();
            fields.insert("kind".to_owned(), Value::String("user".to_owned()));
            fields.insert("text".to_owned(), Value::String(user.text.clone()));
            if !user.images.is_empty() {
                fields.insert("images".to_owned(), Value::from(user.images.len()));
            }
            Ok(Some(EventBlock {
                header,
                visible,
                fields,
            }))
        }
        Body::Assistant(assistant) => {
            let Some((header, visible)) = expected_visible(body)? else {
                return Ok(None);
            };
            let mut fields = Map::new();
            fields.insert("kind".to_owned(), Value::String("assistant".to_owned()));
            fields.insert("text".to_owned(), Value::String(assistant.text.clone()));
            Ok(Some(EventBlock {
                header,
                visible,
                fields,
            }))
        }
        Body::ToolCall(call) => {
            let Some((header, visible)) = expected_visible(body)? else {
                return Ok(None);
            };
            let mut fields = Map::new();
            fields.insert("kind".to_owned(), Value::String("tool_call".to_owned()));
            fields.insert("call_id".to_owned(), Value::String(call.call_id.clone()));
            fields.insert("name".to_owned(), Value::String(call.name.clone()));
            fields.insert("input".to_owned(), call.input.clone());
            Ok(Some(EventBlock {
                header,
                visible,
                fields,
            }))
        }
        Body::ToolResult(result) => {
            let Some((header, mut visible)) = expected_visible(body)? else {
                return Ok(None);
            };
            if !result.images.is_empty() {
                visible.push_str("\n\n");
                push_images(&mut visible, &result.images, blobs)?;
            }
            let mut fields = Map::new();
            fields.insert("kind".to_owned(), Value::String("tool_result".to_owned()));
            fields.insert("call_id".to_owned(), Value::String(result.call_id.clone()));
            fields.insert("is_error".to_owned(), Value::Bool(result.is_error));
            fields.insert("text".to_owned(), Value::String(result.text.clone()));
            if !result.images.is_empty() {
                fields.insert("images".to_owned(), Value::from(result.images.len()));
            }
            Ok(Some(EventBlock {
                header,
                visible,
                fields,
            }))
        }
        Body::Compaction(compaction) => {
            let Some((header, visible)) = expected_visible(body)? else {
                return Ok(None);
            };
            let mut fields = Map::new();
            fields.insert("kind".to_owned(), Value::String("compaction".to_owned()));
            fields.insert(
                "summary".to_owned(),
                Value::String(compaction.summary.clone()),
            );
            Ok(Some(EventBlock {
                header,
                visible,
                fields,
            }))
        }
        Body::Thinking(_) | Body::Meta(_) => Ok(None),
    }
}

fn format_model_label(model: Model<'_>) -> String {
    model.provider.map_or_else(
        || model.id.to_owned(),
        |provider| {
            let prefix = format!("{provider}/");
            if model.id.starts_with(&prefix) {
                model.id.to_owned()
            } else {
                format!("{prefix}{}", model.id)
            }
        },
    )
}

fn push_images(out: &mut String, list: &[unihistory_core::Image], blobs: &Blobs) -> Result<()> {
    for (index, image) in list.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let url = images::data_url(blobs, image)?;
        write!(out, "![image]({url})").expect("writing to a string cannot fail");
    }
    Ok(())
}
