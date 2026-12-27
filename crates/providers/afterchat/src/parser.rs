use std::borrow::Cow;
use std::path::Path;

use anyhow::Result;
use serde_json::{Map, Value};
use unihistory_adapter_support::model::UNKNOWN;
use unihistory_adapter_support::normalize::{self, Content};
use unihistory_adapter_support::{identifiers, images};
use unihistory_core::{
    Assistant, Blobs, Body, Compaction, Draft, Image, Info, Thinking, ToolCall, ToolResult, time,
};
use uuid::Uuid;

use super::{markdown, writer};

const UNKNOWN_MODEL: &str = "Unknown";
const MAX_NATIVE_ID_BYTES: usize = 512;

const USER_HEADER: &str = "### 🧑‍💻 User";
const ASSISTANT_HEADER: &str = "### 🤖 Assistant";
const SYSTEM_HEADER: &str = "### ⚙️ System";
const REFERENCES_HEADER: &str = "### References";
const THOUGHT_HEADER: &str = "#### 🤔 Thought Process";
const RESPONSE_HEADER: &str = "#### 💡 Response";

#[derive(Clone, Debug, Default)]
pub(super) struct ParsedMeta {
    pub(super) session_id: Option<String>,
    pub(super) url: Option<String>,
    pub(super) title: Option<String>,
    pub(super) model: Option<String>,
    pub(super) created: Option<String>,
    pub(super) cwd: Option<String>,
}

#[derive(Debug)]
pub(super) struct ParsedConversation {
    pub(super) info: Info,
    pub(super) drafts: Vec<Draft>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
    System,
    References,
}

#[derive(Debug)]
struct Block<'a> {
    role: Role,
    body: &'a str,
}

pub(super) fn has_conversation_section(raw: &str) -> bool {
    has_sections(raw, false)
}

pub(super) fn has_metadata_and_conversation(raw: &str) -> bool {
    has_sections(raw, true)
}

fn has_sections(raw: &str, require_metadata: bool) -> bool {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut found_meta = !require_metadata;
    let mut found_conversation = false;
    let mut open_fence = None;

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(fence) = open_fence {
            if markdown::fence_close(line, fence) {
                open_fence = None;
            }
            continue;
        }
        if let Some(fence) = markdown::fence_open(line) {
            open_fence = Some(fence);
            continue;
        }
        let trimmed = line.trim_end_matches([' ', '\t']);
        if trimmed == "## Metadata" {
            found_meta = true;
        } else if trimmed == "## Conversation" {
            found_conversation = true;
        }
        if found_meta && found_conversation {
            return true;
        }
    }

    false
}

/// Parses only metadata and resolves the native session id without decoding attached images.
pub(super) fn parse_meta_only(raw: &str, filename: &str, bytes: &[u8]) -> (ParsedMeta, String) {
    let text = normalize_input(raw);
    let (meta_section, _) = split_sections(&text);
    let mut meta = meta_section.map_or_else(ParsedMeta::default, parse_metadata);
    apply_filename_fallbacks(&mut meta, filename);
    let native_id = resolve_native_id(&meta, filename, bytes);
    (meta, native_id)
}

pub(super) fn resolve_native_id(meta: &ParsedMeta, filename: &str, bytes: &[u8]) -> String {
    if let Some(id) = meta.session_id.as_deref().map(str::trim)
        && !id.is_empty()
    {
        return bound_native_id(id.to_owned());
    }
    if let Some(url) = meta.url.as_deref() {
        let normalized = markdown::normalize_url(url);
        if !normalized.is_empty() {
            if markdown::is_generic_root_url(&normalized) {
                let suffix = &identifiers::sha256_hex(bytes)[..12];
                return bound_native_id(format!("{normalized}#{suffix}"));
            }
            return bound_native_id(normalized);
        }
    }
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let stem_title = meta
        .title
        .as_deref()
        .unwrap_or_else(|| markdown::strip_filename_prefix(stem))
        .trim();
    let disambiguator = meta
        .created
        .clone()
        .unwrap_or_else(|| identifiers::sha256_hex(bytes));
    let seed = format!("afterchat:{stem_title}\0{disambiguator}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, seed.as_bytes()).to_string()
}

fn bound_native_id(value: String) -> String {
    if value.len() <= MAX_NATIVE_ID_BYTES {
        value
    } else {
        let seed = format!("afterchat:id\0{value}");
        Uuid::new_v5(&Uuid::NAMESPACE_URL, seed.as_bytes()).to_string()
    }
}

pub(super) fn parse(raw: &str, filename: &str, blobs: &Blobs) -> Result<ParsedConversation> {
    let text = normalize_input(raw);
    let (meta_section, conversation_section) = split_sections(&text);
    let mut meta = meta_section.map_or_else(ParsedMeta::default, parse_metadata);
    apply_filename_fallbacks(&mut meta, filename);
    let fallback_ts = meta.created.clone().unwrap_or_else(time::now);
    let blocks = conversation_section.map_or_else(Vec::new, split_blocks);

    let mut drafts = Vec::new();
    let mut last_model: Option<(Option<String>, String)> = None;
    let mut emitted_any_model = false;

    let block_count = blocks.len();
    for (index, block) in blocks.into_iter().enumerate() {
        match block.role {
            Role::System => {}
            Role::References => {
                if index + 1 == block_count {
                    let trimmed = block.body.trim();
                    if !trimmed.is_empty() {
                        append_references(
                            &mut drafts,
                            trimmed,
                            &fallback_ts,
                            meta.model.as_deref(),
                            &mut emitted_any_model,
                        );
                    }
                }
            }
            Role::User | Role::Assistant => {
                parse_turn_block(
                    &block,
                    blobs,
                    &fallback_ts,
                    meta.model.as_deref(),
                    &mut last_model,
                    &mut emitted_any_model,
                    &mut drafts,
                )?;
            }
        }
    }

    Ok(ParsedConversation {
        info: Info {
            cwd: meta.cwd,
            title: meta.title,
            created: meta.created,
        },
        drafts,
    })
}

fn normalize_input(raw: &str) -> Cow<'_, str> {
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    if stripped.contains('\r') {
        Cow::Owned(stripped.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(stripped)
    }
}

fn apply_filename_fallbacks(meta: &mut ParsedMeta, filename: &str) {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if meta.title.is_none() {
        meta.title = markdown::clean_title(markdown::strip_filename_prefix(stem));
    }
    if meta.created.is_none() {
        meta.created = markdown::parse_filename_timestamp(stem);
    }
}

fn split_sections(text: &str) -> (Option<&str>, Option<&str>) {
    let mut meta_start = None;
    let mut meta_end = None;
    let mut conv_start = None;
    let mut open_fence = None;
    let mut offset = 0;

    for raw_line in text.split('\n') {
        let line_end = offset + raw_line.len();
        let next_offset = (line_end + 1).min(text.len());
        if let Some(fence) = open_fence {
            if markdown::fence_close(raw_line, fence) {
                open_fence = None;
            }
            offset = next_offset;
            continue;
        }
        if let Some(fence) = markdown::fence_open(raw_line) {
            open_fence = Some(fence);
            offset = next_offset;
            continue;
        }
        let trimmed = raw_line.trim_end_matches([' ', '\t']);
        if trimmed == "## Conversation" && conv_start.is_none() {
            if meta_start.is_some() && meta_end.is_none() {
                meta_end = Some(offset);
            }
            conv_start = Some(next_offset);
            break;
        }
        if trimmed == "## Metadata" && meta_start.is_none() {
            meta_start = Some(next_offset);
        } else if trimmed.starts_with("## ") && meta_start.is_some() && meta_end.is_none() {
            meta_end = Some(offset);
        }
        offset = next_offset;
    }

    let meta = meta_start.map(|start| &text[start..meta_end.unwrap_or(text.len())]);
    let conv = conv_start.map(|start| &text[start..]);
    (meta, conv)
}

fn parse_metadata(section: &str) -> ParsedMeta {
    let mut meta = ParsedMeta::default();
    for line in section.lines() {
        let Some(rest) = line.trim_start().strip_prefix("- **") else {
            continue;
        };
        let (key, value) = match (rest.split_once(":**"), rest.split_once("**:")) {
            (Some(a), Some(b)) => {
                if a.0.len() <= b.0.len() {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => continue,
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "model" => {
                let parsed = markdown::parse_meta_value(value);
                if !parsed.trim().is_empty() {
                    meta.model = Some(parsed);
                }
            }
            "time" => {
                if let Some(parsed) = markdown::parse_afterchat_time(value) {
                    meta.created = Some(parsed);
                }
            }
            "url" => {
                let parsed = markdown::parse_meta_value(value);
                if !parsed.trim().is_empty() {
                    meta.url = Some(parsed);
                }
            }
            "session id" => {
                let parsed = markdown::parse_meta_value(value);
                if !parsed.trim().is_empty() {
                    meta.session_id = Some(parsed);
                }
            }
            "title" => {
                meta.title = markdown::clean_title(&markdown::parse_meta_value(value));
            }
            "working directory" => {
                let parsed = markdown::parse_meta_value(value);
                if !parsed.is_empty() {
                    meta.cwd = Some(parsed);
                }
            }
            _ => {}
        }
    }
    meta
}

fn split_blocks(section: &str) -> Vec<Block<'_>> {
    let mut blocks = Vec::new();
    let mut current_role: Option<Role> = None;
    let mut current_start = 0;
    let mut open_fence = None;
    let mut offset = 0;

    for raw_line in section.split('\n') {
        let line_end = offset + raw_line.len();
        let next_offset = (line_end + 1).min(section.len());
        if let Some(fence) = open_fence {
            if markdown::fence_close(raw_line, fence) {
                open_fence = None;
            }
            offset = next_offset;
            continue;
        }
        if let Some(fence) = markdown::fence_open(raw_line) {
            open_fence = Some(fence);
            offset = next_offset;
            continue;
        }
        let trimmed = raw_line.trim_end_matches([' ', '\t']);
        let role = match trimmed {
            USER_HEADER => Some(Role::User),
            ASSISTANT_HEADER => Some(Role::Assistant),
            SYSTEM_HEADER => Some(Role::System),
            REFERENCES_HEADER => Some(Role::References),
            _ => None,
        };
        if let Some(next_role) = role {
            if let Some(prev_role) = current_role.replace(next_role) {
                blocks.push(Block {
                    role: prev_role,
                    body: &section[current_start..offset],
                });
            }
            current_start = next_offset;
        }
        offset = next_offset;
    }
    if let Some(prev_role) = current_role {
        blocks.push(Block {
            role: prev_role,
            body: &section[current_start..],
        });
    }

    blocks
}

fn parse_turn_block(
    block: &Block<'_>,
    blobs: &Blobs,
    fallback_ts: &str,
    meta_model: Option<&str>,
    last_model: &mut Option<(Option<String>, String)>,
    emitted_any_model: &mut bool,
    drafts: &mut Vec<Draft>,
) -> Result<()> {
    let trimmed_leading = block.body.trim_start_matches('\n');
    let (first_line, rest) = trimmed_leading
        .split_once('\n')
        .unwrap_or((trimmed_leading, ""));

    if let Some(comment) = markdown::decode_meta_comment(first_line) {
        if let Some(reconstructed) =
            try_decode_lossless(block.role, &comment, rest, blobs, fallback_ts, last_model)?
        {
            if reconstructed.emitted_model {
                *emitted_any_model = true;
            }
            drafts.extend(reconstructed.drafts);
            return Ok(());
        }
        // Strip the stale comment before falling back so it does not leak into visible prose.
        parse_fallback_block(
            block.role,
            rest,
            blobs,
            fallback_ts,
            meta_model,
            emitted_any_model,
            drafts,
        )?;
        return Ok(());
    }

    parse_fallback_block(
        block.role,
        trimmed_leading,
        blobs,
        fallback_ts,
        meta_model,
        emitted_any_model,
        drafts,
    )
}

struct Reconstructed {
    emitted_model: bool,
    drafts: Vec<Draft>,
}

fn try_decode_lossless(
    role: Role,
    comment: &Value,
    visible_body: &str,
    blobs: &Blobs,
    fallback_ts: &str,
    last_model: &mut Option<(Option<String>, String)>,
) -> Result<Option<Reconstructed>> {
    if comment.get("v").and_then(Value::as_u64) != Some(1) {
        return Ok(None);
    }
    let Some(expected_digest) = comment.get("digest").and_then(Value::as_str) else {
        return Ok(None);
    };
    if markdown::digest_body(visible_body) != expected_digest {
        return Ok(None);
    }

    let ts = comment
        .get("ts")
        .and_then(Value::as_str)
        .and_then(time::normalize)
        .unwrap_or_else(|| fallback_ts.to_owned());

    let image_count = comment
        .get("images")
        .and_then(Value::as_u64)
        .map_or(0, |count| usize::try_from(count).unwrap_or(usize::MAX));
    let Some((visible_text, body)) =
        decode_lossless_body(comment, visible_body, image_count, blobs)?
    else {
        return Ok(None);
    };
    let actual_header = match role {
        Role::User => USER_HEADER,
        Role::Assistant => ASSISTANT_HEADER,
        Role::System | Role::References => return Ok(None),
    };
    let Some((expected_header, expected_text)) = writer::expected_visible(&body)? else {
        return Ok(None);
    };
    // Verify the hidden comment matches the visible header and text before trusting it.
    if actual_header != expected_header
        || expected_text.trim_end_matches('\n') != visible_text.trim_end_matches('\n')
    {
        return Ok(None);
    }

    let mut drafts = Vec::with_capacity(2);
    let mut emitted_model = false;
    if let Some(model_obj) = comment.get("model").and_then(Value::as_object)
        && let Some(model_id) = model_obj.get("model").and_then(Value::as_str)
    {
        let provider = model_obj
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let key = (provider.clone(), model_id.to_owned());
        if last_model.as_ref() != Some(&key) {
            let mut meta = Map::new();
            meta.insert("type".to_owned(), Value::String("model".to_owned()));
            if let Some(provider) = provider {
                meta.insert("provider".to_owned(), Value::String(provider));
            }
            meta.insert("model".to_owned(), Value::String(model_id.to_owned()));
            drafts.push(Draft {
                timestamp: ts.clone(),
                native_entry_id: None,
                body: Body::Meta(Value::Object(meta)),
            });
            *last_model = Some(key);
            emitted_model = true;
        }
    }
    drafts.push(Draft {
        timestamp: ts,
        native_entry_id: None,
        body,
    });

    Ok(Some(Reconstructed {
        emitted_model,
        drafts,
    }))
}

fn decode_lossless_body<'a>(
    comment: &Value,
    visible_body: &'a str,
    image_count: usize,
    blobs: &Blobs,
) -> Result<Option<(&'a str, Body)>> {
    let result = match comment.get("kind").and_then(Value::as_str) {
        Some("user") => {
            let Some(text) = comment.get("text").and_then(Value::as_str) else {
                return Ok(None);
            };
            let Some((prefix, attached)) =
                extract_trailing_images(visible_body, image_count, blobs)?
            else {
                return Ok(None);
            };
            (
                prefix,
                Body::User(unihistory_core::User {
                    text: text.to_owned(),
                    images: attached,
                }),
            )
        }
        Some("assistant") => {
            let Some(text) = comment.get("text").and_then(Value::as_str) else {
                return Ok(None);
            };
            (
                visible_body,
                Body::Assistant(Assistant {
                    text: text.to_owned(),
                }),
            )
        }
        Some("tool_call") => {
            let (Some(call_id), Some(name), Some(input)) = (
                comment.get("call_id").and_then(Value::as_str),
                comment.get("name").and_then(Value::as_str),
                comment.get("input"),
            ) else {
                return Ok(None);
            };
            (
                visible_body,
                Body::ToolCall(ToolCall {
                    call_id: call_id.to_owned(),
                    name: name.to_owned(),
                    input: input.clone(),
                }),
            )
        }
        Some("tool_result") => {
            let (Some(call_id), Some(is_error), Some(text)) = (
                comment.get("call_id").and_then(Value::as_str),
                comment.get("is_error").and_then(Value::as_bool),
                comment.get("text").and_then(Value::as_str),
            ) else {
                return Ok(None);
            };
            let Some((prefix, attached)) =
                extract_trailing_images(visible_body, image_count, blobs)?
            else {
                return Ok(None);
            };
            (
                prefix,
                Body::ToolResult(ToolResult {
                    call_id: call_id.to_owned(),
                    is_error,
                    text: text.to_owned(),
                    images: attached,
                }),
            )
        }
        Some("compaction") => {
            let Some(summary) = comment.get("summary").and_then(Value::as_str) else {
                return Ok(None);
            };
            (
                visible_body,
                Body::Compaction(Compaction {
                    summary: summary.to_owned(),
                }),
            )
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}

fn extract_trailing_images<'a>(
    visible_body: &'a str,
    expected: usize,
    blobs: &Blobs,
) -> Result<Option<(&'a str, Vec<Image>)>> {
    if expected == 0 {
        return Ok(Some((visible_body, Vec::new())));
    }
    let mut rest = visible_body.trim_end_matches('\n');
    let mut attached = Vec::new();
    while attached.len() < expected {
        if rest.is_empty() {
            return Ok(None);
        }
        let (before, line) = rest.rsplit_once('\n').unwrap_or(("", rest));
        let Some(url) = standalone_image_data_url(line) else {
            return Ok(None);
        };
        let Some(image) = images::from_data_url(blobs, url)? else {
            return Ok(None);
        };
        attached.push(image);
        rest = before;
    }
    attached.reverse();
    Ok(Some((rest, attached)))
}

fn parse_fallback_block(
    role: Role,
    body: &str,
    blobs: &Blobs,
    fallback_ts: &str,
    meta_model: Option<&str>,
    emitted_any_model: &mut bool,
    drafts: &mut Vec<Draft>,
) -> Result<()> {
    match role {
        Role::User => {
            let content = extract_user_content(body, blobs)?;
            if let Some(user_body) = normalize::user(content) {
                maybe_emit_initial_model(drafts, fallback_ts, meta_model, emitted_any_model);
                drafts.push(Draft {
                    timestamp: fallback_ts.to_owned(),
                    native_entry_id: None,
                    body: user_body,
                });
            }
        }
        Role::Assistant => {
            let parts = parse_assistant_sections(body);
            if !parts.is_empty() {
                maybe_emit_initial_model(drafts, fallback_ts, meta_model, emitted_any_model);
                for part in parts {
                    drafts.push(Draft {
                        timestamp: fallback_ts.to_owned(),
                        native_entry_id: None,
                        body: part,
                    });
                }
            }
        }
        Role::System | Role::References => {}
    }
    Ok(())
}

fn maybe_emit_initial_model(
    drafts: &mut Vec<Draft>,
    fallback_ts: &str,
    meta_model: Option<&str>,
    emitted_any_model: &mut bool,
) {
    if *emitted_any_model {
        return;
    }
    if let Some(model) = meta_model.map(str::trim)
        && !model.is_empty()
        && model != UNKNOWN
        && model != UNKNOWN_MODEL
    {
        let mut meta = Map::new();
        meta.insert("type".to_owned(), Value::String("model".to_owned()));
        meta.insert("model".to_owned(), Value::String(model.to_owned()));
        drafts.push(Draft {
            timestamp: fallback_ts.to_owned(),
            native_entry_id: None,
            body: Body::Meta(Value::Object(meta)),
        });
        *emitted_any_model = true;
    }
}

fn extract_user_content(body: &str, blobs: &Blobs) -> Result<Content> {
    let mut text = String::new();
    let mut attached = Vec::new();
    let mut open_fence = None;
    let mut has_line = false;

    for line in body.split('\n') {
        if let Some(fence) = open_fence {
            if markdown::fence_close(line, fence) {
                open_fence = None;
            }
            push_line(&mut text, &mut has_line, line);
            continue;
        }
        if let Some(fence) = markdown::fence_open(line) {
            open_fence = Some(fence);
            push_line(&mut text, &mut has_line, line);
            continue;
        }
        if let Some(url) = standalone_image_data_url(line)
            && let Some(image) = images::from_data_url(blobs, url)?
        {
            attached.push(image);
            continue;
        }
        push_line(&mut text, &mut has_line, line);
    }

    Ok(Content {
        text: text.trim().to_owned(),
        images: attached,
    })
}

fn push_line(out: &mut String, has_line: &mut bool, line: &str) {
    if *has_line {
        out.push('\n');
    }
    out.push_str(line);
    *has_line = true;
}

fn standalone_image_data_url(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("![")?;
    let (alt, url_part) = rest.split_once("](")?;
    if alt.contains(']') {
        return None;
    }
    let url = url_part.strip_suffix(')')?;
    (url.starts_with("data:") && url.contains(";base64,") && !url.contains([')', ' ', '\t']))
        .then_some(url)
}

#[derive(Clone, Copy, Debug)]
enum AssistantPart {
    Plain,
    Thought,
    Response,
}

fn parse_assistant_sections(body: &str) -> Vec<Body> {
    let mut sections: Vec<(AssistantPart, &str)> = Vec::new();
    let mut current_kind = AssistantPart::Plain;
    let mut section_start = 0;
    let mut open_fence = None;
    let mut saw_subheading = false;
    let mut offset = 0;

    for line in body.split('\n') {
        let line_end = offset + line.len();
        let next_offset = (line_end + 1).min(body.len());
        if let Some(fence) = open_fence {
            if markdown::fence_close(line, fence) {
                open_fence = None;
            }
            offset = next_offset;
            continue;
        }
        if let Some(fence) = markdown::fence_open(line) {
            open_fence = Some(fence);
            offset = next_offset;
            continue;
        }
        let next_kind = match line.trim_end_matches([' ', '\t']) {
            THOUGHT_HEADER => Some(AssistantPart::Thought),
            RESPONSE_HEADER => Some(AssistantPart::Response),
            _ => None,
        };
        if let Some(kind) = next_kind {
            saw_subheading = true;
            if offset > section_start {
                sections.push((current_kind, &body[section_start..offset]));
            }
            section_start = next_offset;
            current_kind = kind;
        }
        offset = next_offset;
    }
    if section_start < body.len() {
        sections.push((current_kind, &body[section_start..]));
    }

    if !saw_subheading {
        return normalize::assistant(body.trim()).into_iter().collect();
    }

    let mut parts = Vec::new();
    for (kind, slice) in sections {
        let trimmed = slice.trim();
        if trimmed.is_empty() {
            continue;
        }
        match kind {
            AssistantPart::Thought => parts.push(Body::Thinking(Thinking {
                text: trimmed.to_owned(),
                signature: None,
            })),
            AssistantPart::Plain | AssistantPart::Response => {
                if let Some(assistant) = normalize::assistant(trimmed) {
                    parts.push(assistant);
                }
            }
        }
    }
    parts
}

fn append_references(
    drafts: &mut Vec<Draft>,
    refs: &str,
    fallback_ts: &str,
    meta_model: Option<&str>,
    emitted_any_model: &mut bool,
) {
    let formatted = format!("**References**\n\n{refs}");
    if let Some(Body::Assistant(assistant)) =
        drafts
            .iter_mut()
            .rev()
            .find_map(|draft| match &mut draft.body {
                body @ Body::Assistant(_) => Some(body),
                _ => None,
            })
    {
        assistant.text.push_str("\n\n");
        assistant.text.push_str(&formatted);
    } else {
        maybe_emit_initial_model(drafts, fallback_ts, meta_model, emitted_any_model);
        drafts.push(Draft {
            timestamp: fallback_ts.to_owned(),
            native_entry_id: None,
            body: Body::Assistant(Assistant { text: formatted }),
        });
    }
}
