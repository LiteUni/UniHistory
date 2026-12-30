use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use serde_json::{Value, json};
use unihistory_core::{Assistant, Blobs, Body, Draft, Source};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::{GrokAdapter, GrokWebAdapter};

const EXPORT_UUID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const IMAGE_UUID: &str = "11111111-1111-4111-8111-111111111111";
const TEXT_ASSET_UUID: &str = "22222222-2222-4222-8222-222222222222";
const CONV_BRANCH_LEAF: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const CONV_BRANCH_LATEST: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const CONV_RICH: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";

// Minimal valid 1x1 JPEG header + EOI bytes for magic detection.
const JPEG_BYTES: &[u8] =
    b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9";

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).unwrap();
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for &(name, data) in entries {
        writer.start_file(name, options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
}

fn mongo_time(millis: i64) -> Value {
    json!({"$date": {"$numberLong": millis.to_string()}})
}

fn branch_conversations() -> Vec<Value> {
    vec![
        json!({
            "conversation": {
                "id": CONV_BRANCH_LEAF,
                "title": "Explicit leaf branch",
                "create_time": "2026-02-01T10:00:00.123456Z",
                "modify_time": "2026-02-01T10:05:00.000Z",
                "leaf_response_id": "r-leaf-old"
            },
            "responses": [
                {"response": {"_id": "r-root-1", "parent_response_id": null, "create_time": mongo_time(1_769_940_000_000), "sender": "human", "message": "first root", "file_attachments": [IMAGE_UUID, TEXT_ASSET_UUID]}},
                {"response": {"_id": "r-root-2", "parent_response_id": "missing-parent", "create_time": mongo_time(1_769_940_005_000), "sender": "human", "message": "second root"}},
                {"response": {"_id": "r-leaf-old", "parent_response_id": "r-root-1", "create_time": mongo_time(1_769_940_010_000), "sender": "assistant", "model": "grok-4", "message": "selected older branch"}},
                {"response": {"_id": "r-leaf-new", "parent_response_id": "r-root-2", "create_time": mongo_time(1_769_940_020_000), "sender": "ASSISTANT", "model": "grok-3", "message": "unselected newer branch"}}
            ]
        }),
        json!({
            "conversation": {
                "id": CONV_BRANCH_LATEST,
                "title": "Null leaf picks latest",
                "create_time": "2026-02-02T10:00:00Z",
                "modify_time": "2026-02-02T10:01:00Z",
                "leaf_response_id": null
            },
            "responses": [
                {"response": {"_id": "u1", "create_time": mongo_time(1_770_026_400_000), "sender": "human", "message": "prompt", "metadata": {"requestModelDetails": {"modelId": "grok-parent-fallback"}}}},
                {"response": {"_id": "a-early", "parent_response_id": "u1", "create_time": mongo_time(1_770_026_401_000), "sender": "assistant", "message": "early reply"}},
                {"response": {"_id": "a-late", "parent_response_id": "u1", "create_time": mongo_time(1_770_026_405_000), "sender": "ASSISTANT", "message": "latest reply"}}
            ]
        }),
    ]
}

fn rich_conversation() -> Value {
    json!({
        "conversation": {
            "id": CONV_RICH,
            "title": "Rich features",
            "create_time": "2026-02-03T10:00:00Z",
            "modify_time": "2026-02-03T10:05:00Z",
            "leaf_response_id": "a-partial"
        },
        "responses": [
            {"response": {"_id": "u-rich", "create_time": mongo_time(1_770_112_800_000), "sender": "human", "message": "search please"}},
            {"response": {"_id": "a-moderated", "parent_response_id": "u-rich", "create_time": mongo_time(1_770_112_801_000), "sender": "ASSISTANT", "message": "", "metadata": {"request_metadata": {"resolved_model": "grok-resolved"}}}},
            {
                "response": {
                    "_id": "a-trace",
                    "parent_response_id": "a-moderated",
                    "create_time": mongo_time(1_770_112_802_000),
                    "thinking_start_time": mongo_time(1_770_112_801_500),
                    "sender": "assistant",
                    "thinking_trace": "primary thought",
                    "agent_thinking_traces": [{"thinking_trace": "ignored secondary"}],
                    "model": "grok-3",
                    "steps": [{
                        "tool_usage_cards": [
                            {"tool_usage_card_id": "card-1", "tool": {"WebSearch": {"args": {"query": "rust"}}}},
                            {"tool_usage_card_id": "card-1", "tool": {"WebSearch": {"args": {"query": "dup"}}}},
                            {"tool_usage_card_id": "card-only", "tool": {"InitTerminalSession": {"preview_url": null}}}
                        ],
                        "tool_usage_results": [
                            {"tool_usage_card_id": "card-1", "result": {"WebSearchResults": [{"title": "Rust"}]}},
                            {"tool_usage_card_id": "card-1", "result": {"WebSearchResults": [{"title": "dup"}]}},
                            {"tool_usage_card_id": "orphan-res", "result": "orphan output"}
                        ],
                        "tagged_text": {"assistant": "intermediate sub-draft must be ignored"}
                    }],
                    "card_attachments_json": ["{\"id\":\"cite-a\",\"url\":\"https://example.com/a(1) b\"}"],
                    "message": "See <grok:render card_id=\"cite-a\" card_type=\"citation_card\" type=\"render_inline_citation\"><argument name=\"citation_id\">1</argument></grok:render> and <grok:render card_id=\"missing\"><argument name=\"citation_id\">2</argument></grok:render>\n<xaiArtifact artifact_id=\"x1\" title=\"note\" contentType=\"text/markdown\">artifact body</xaiArtifact>"
                }
            },
            {"response": {"_id": "a-agent-think", "parent_response_id": "a-trace", "create_time": mongo_time(1_770_112_803_000), "sender": "assistant", "model": "grok-3", "agent_thinking_traces": [{"thinking_trace": "step one"}, {"thinking_trace": "step two"}], "message": "agent trace reply"}},
            {
                "response": {
                    "_id": "a-partial",
                    "parent_response_id": "a-agent-think",
                    "create_time": mongo_time(1_770_112_804_000),
                    "sender": "ASSISTANT",
                    "model": "grok-4",
                    "partial": true,
                    "message": "",
                    "steps": [
                        {"tagged_text": {"decision": "step decision", "summary": "step summary", "assistant": "first partial chunk"}},
                        {"tagged_text": {"assistant": "final partial chunk"}}
                    ]
                }
            }
        ]
    })
}

fn sample_backend() -> Value {
    let mut conversations = branch_conversations();
    conversations.push(rich_conversation());
    json!({
        "conversations": conversations,
        "projects": [],
        "tasks": [],
        "media_posts": []
    })
}

fn write_sample_zip(path: &Path) {
    let backend_entry = format!("ttl/30d/export_data/{EXPORT_UUID}/prod-grok-backend.json");
    let image_entry =
        format!("ttl/30d/export_data/{EXPORT_UUID}/prod-mc-asset-server//{IMAGE_UUID}/content");
    let text_entry = format!(
        "ttl/30d/export_data/{EXPORT_UUID}/prod-mc-asset-server//{TEXT_ASSET_UUID}/content"
    );
    let webp_entry = format!(
        "ttl/30d/export_data/{EXPORT_UUID}/prod-mc-asset-server//0123456789abcdef0123456789abcdef.webp"
    );
    let backend_bytes = serde_json::to_vec(&sample_backend()).unwrap();

    write_zip(
        path,
        &[
            (&backend_entry, &backend_bytes),
            (&image_entry, JPEG_BYTES),
            (&text_entry, b"# uploaded markdown note\n"),
            (&webp_entry, b"RIFF\x10\x00\x00\x00WEBPxxxx"),
        ],
    );
}

fn find_drafts(adapter: &GrokWebAdapter, path: &Path, blobs: &Blobs, id: &str) -> Vec<Draft> {
    let session = adapter
        .discover(Some(path))
        .unwrap()
        .into_iter()
        .find(|session| session.id == id)
        .unwrap_or_else(|| panic!("conversation {id} missing"));
    adapter.read(&session, None, blobs).unwrap().drafts
}

#[test]
fn reads_zip_branch_selection_and_attachments() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let zip_path = dir.path().join("grok.zip");
    write_sample_zip(&zip_path);

    let adapter = GrokWebAdapter::new(None);
    let sessions = adapter.discover(Some(&zip_path)).unwrap();
    assert_eq!(sessions.len(), 3, "expected all 3 conversations in export");

    let explicit = find_drafts(&adapter, &zip_path, &blobs, CONV_BRANCH_LEAF);
    match &explicit[0].body {
        Body::User(user) => {
            assert_eq!(
                user.text, "first root",
                "explicit leaf should follow root 1"
            );
            assert_eq!(
                user.images.len(),
                1,
                "JPEG asset should attach and text asset should be skipped"
            );
            assert_eq!(
                user.images[0].mime, "image/jpeg",
                "extensionless asset MIME should come from magic bytes"
            );
            assert_eq!(
                blobs.get(&user.images[0].blob).unwrap(),
                JPEG_BYTES,
                "stored image bytes should match archive entry"
            );
        }
        other => panic!("expected user message, got {other:?}"),
    }
    assert_eq!(
        explicit[1].body,
        Body::Meta(json!({"type": "model", "provider": "xai", "model": "grok-4"})),
        "explicit leaf assistant should emit its model"
    );
    assert_eq!(
        explicit[2].body,
        Body::Assistant(Assistant {
            text: "selected older branch".to_owned(),
        }),
        "explicit leaf_response_id must override newer timestamps"
    );

    let latest = find_drafts(&adapter, &zip_path, &blobs, CONV_BRANCH_LATEST);
    assert_eq!(
        latest[1].body,
        Body::Meta(json!({"type": "model", "provider": "xai", "model": "grok-parent-fallback"})),
        "missing assistant model should fall back to parent human metadata"
    );
    assert_eq!(
        latest[2].body,
        Body::Assistant(Assistant {
            text: "latest reply".to_owned(),
        }),
        "null leaf_response_id should pick the latest response"
    );
}

#[test]
fn reads_zip_models_thinking_tools_and_citations() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let zip_path = dir.path().join("grok.zip");
    write_sample_zip(&zip_path);

    let adapter = GrokWebAdapter::new(None);
    let rich = find_drafts(&adapter, &zip_path, &blobs, CONV_RICH);
    let kinds: Vec<&str> = rich.iter().map(|draft| draft.body.kind()).collect();
    assert_eq!(
        kinds,
        vec![
            "user",
            "meta",
            "meta",
            "thinking",
            "tool_call",
            "tool_call",
            "tool_result",
            "tool_result",
            "assistant",
            "thinking",
            "assistant",
            "meta",
            "thinking",
            "assistant",
        ],
        "rich conversation should emit expected sequence of events"
    );
    assert_eq!(
        rich[1].body,
        Body::Meta(json!({"type": "model", "provider": "xai", "model": "grok-resolved"})),
        "empty moderated response should still resolve model metadata"
    );
    assert_eq!(
        rich[3].timestamp, "2026-02-03T10:00:01.500Z",
        "thinking event should use thinking_start_time"
    );
    assert_eq!(
        rich[3].body.text().as_ref(),
        "primary thought",
        "thinking_trace should win over agent_thinking_traces"
    );
    assert_eq!(
        rich[4].body,
        Body::ToolCall(unihistory_core::ToolCall {
            call_id: "card-1".to_owned(),
            name: "WebSearch".to_owned(),
            input: json!({"query": "rust"}),
        }),
        "first tool call should unwrap args into input"
    );
    assert_eq!(
        rich[5].body,
        Body::ToolCall(unihistory_core::ToolCall {
            call_id: "card-only".to_owned(),
            name: "InitTerminalSession".to_owned(),
            input: json!({"preview_url": null}),
        }),
        "call-only tool without args should use payload as input"
    );
    assert!(
        rich[6].body.text().contains("WebSearchResults") && !rich[6].body.text().contains("dup"),
        "duplicate tool result should be skipped"
    );
    assert_eq!(
        rich[7].body.text().as_ref(),
        "orphan output",
        "orphan tool result should preserve string output"
    );
    assert_eq!(
        rich[8].body.text().as_ref(),
        "See [[1]](https://example.com/a%281%29%20b) and [2]\n<xaiArtifact artifact_id=\"x1\" title=\"note\" contentType=\"text/markdown\">artifact body</xaiArtifact>",
        "citations should render as escaped markdown links while preserving xaiArtifact"
    );
    assert_eq!(
        rich[9].body.text().as_ref(),
        "step one\n\nstep two",
        "agent_thinking_traces should join with blank lines"
    );
    assert_eq!(
        rich[12].body.text().as_ref(),
        "step decision\n\nstep summary",
        "step decision and summary should provide fallback thinking"
    );
    assert_eq!(
        rich[13].body.text().as_ref(),
        "final partial chunk",
        "partial empty message should fall back to last non-empty step assistant text"
    );
}

#[test]
fn reads_unpacked_directory_and_standalone_json() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let export_dir = dir.path().join("ttl/30d/export_data").join(EXPORT_UUID);
    let asset_dir = export_dir.join("prod-mc-asset-server").join(IMAGE_UUID);
    fs::create_dir_all(&asset_dir).unwrap();
    fs::write(asset_dir.join("content"), JPEG_BYTES).unwrap();
    let backend_path = export_dir.join("prod-grok-backend.json");
    fs::write(
        &backend_path,
        serde_json::to_vec(&sample_backend()).unwrap(),
    )
    .unwrap();

    let adapter = GrokWebAdapter::new(None);
    let dir_drafts = find_drafts(&adapter, dir.path(), &blobs, CONV_BRANCH_LEAF);
    let json_drafts = find_drafts(&adapter, &backend_path, &blobs, CONV_BRANCH_LEAF);
    assert_eq!(
        dir_drafts, json_drafts,
        "directory root and standalone prod-grok-backend.json should read identically"
    );
    match &dir_drafts[0].body {
        Body::User(user) => {
            assert_eq!(
                user.images.len(),
                1,
                "unpacked directory should resolve sibling prod-mc-asset-server asset"
            );
        }
        other => panic!("expected user message, got {other:?}"),
    }
}

#[test]
fn grok_build_adapter_rejects_web_export_with_actionable_error() {
    let dir = tempfile::tempdir().unwrap();
    let zip_path = dir.path().join("grok-export.zip");
    let backend_bytes = serde_json::to_vec(&sample_backend()).unwrap();
    write_zip(
        &zip_path,
        &[(
            &format!("ttl/30d/export_data/{EXPORT_UUID}/prod-grok-backend.json"),
            &backend_bytes,
        )],
    );

    let cli_adapter = GrokAdapter::new(dir.path().join(".grok"));
    let error = cli_adapter.discover(Some(&zip_path)).unwrap_err();
    assert!(
        error.to_string().contains("--agent grok-web"),
        "expected error to suggest --agent grok-web, got: {error}"
    );
}

#[test]
fn detects_same_size_zip_asset_replacement_and_reused_dir_asset_updates() {
    let dir = tempfile::tempdir().unwrap();
    let backend_bytes = serde_json::to_vec(&sample_backend()).unwrap();
    let backend_entry = format!("ttl/30d/export_data/{EXPORT_UUID}/prod-grok-backend.json");
    let image_entry =
        format!("ttl/30d/export_data/{EXPORT_UUID}/prod-mc-asset-server//{IMAGE_UUID}/content");

    let zip_path = dir.path().join("grok.zip");
    let mut replaced_jpeg = JPEG_BYTES.to_vec();
    let last_payload = replaced_jpeg.len() - 3;
    replaced_jpeg[last_payload] ^= 0x01;

    write_zip(
        &zip_path,
        &[(&backend_entry, &backend_bytes), (&image_entry, JPEG_BYTES)],
    );
    let zip_adapter = GrokWebAdapter::new(None);
    let first_stamp = zip_adapter
        .discover(Some(&zip_path))
        .unwrap()
        .into_iter()
        .find(|session| session.id == CONV_BRANCH_LEAF)
        .unwrap()
        .stamp;
    write_zip(
        &zip_path,
        &[
            (&backend_entry, &backend_bytes),
            (&image_entry, &replaced_jpeg),
        ],
    );
    let second_stamp = zip_adapter
        .discover(Some(&zip_path))
        .unwrap()
        .into_iter()
        .find(|session| session.id == CONV_BRANCH_LEAF)
        .unwrap()
        .stamp;
    assert_ne!(
        first_stamp, second_stamp,
        "replacing a ZIP image with same-size bytes must change the conversation stamp"
    );

    let export_dir = dir.path().join("unpacked");
    fs::create_dir_all(&export_dir).unwrap();
    let backend_path = export_dir.join("prod-grok-backend.json");
    fs::write(&backend_path, &backend_bytes).unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let dir_adapter = GrokWebAdapter::new(None);
    let before = find_drafts(&dir_adapter, &export_dir, &blobs, CONV_BRANCH_LEAF);
    match &before[0].body {
        Body::User(user) => {
            assert!(
                user.images.is_empty(),
                "missing attachment before creation should leave no image"
            );
        }
        other => panic!("expected user message, got {other:?}"),
    }

    let asset_dir = export_dir.join("prod-mc-asset-server").join(IMAGE_UUID);
    fs::create_dir_all(&asset_dir).unwrap();
    fs::write(asset_dir.join("content"), JPEG_BYTES).unwrap();
    let after = find_drafts(&dir_adapter, &export_dir, &blobs, CONV_BRANCH_LEAF);
    match &after[0].body {
        Body::User(user) => {
            assert_eq!(
                user.images.len(),
                1,
                "adding an asset to an unpacked export must invalidate the reused adapter cache"
            );
        }
        other => panic!("expected user message, got {other:?}"),
    }
}
