use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use serde_json::{Value, json};
use unihistory_core::{
    Adapter, Agent, Assistant, Blobs, Body, Compaction, Draft, Event, Export, Image, Source,
    Thinking, ToolCall, ToolResult, User, replay,
};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::adapter::AfterchatAdapter;
use super::{markdown, parser};

const CREATED: &str = "2026-01-01T00:00:00.000Z";

fn draft(body: Body, ts: &str) -> Draft {
    Draft {
        timestamp: ts.to_owned(),
        native_entry_id: None,
        body,
    }
}

fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).unwrap();
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, bytes) in entries {
        writer.start_file(*name, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
}

fn read_zip_entries(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut zip = ZipArchive::new(File::open(path).unwrap()).unwrap();
    (0..zip.len())
        .map(|index| {
            let mut entry = zip.by_index(index).unwrap();
            let name = entry.name().unwrap().into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (name, bytes)
        })
        .collect()
}

fn write_and_read(
    target: &Path,
    title: Option<&str>,
    cwd: &Path,
    bodies: Vec<Body>,
    blobs: &Blobs,
) -> (
    unihistory_core::NativeSession,
    String,
    unihistory_core::NativeRead,
) {
    let events = Event::chain(
        bodies.into_iter().map(|body| draft(body, CREATED)),
        None,
        Agent::Pi,
        "source",
    );
    let path: Vec<&Event> = events.iter().collect();
    let replayed = replay::events(&path);
    let models = replay::Models::new(&path);
    let export = Export {
        title,
        cwd,
        created: CREATED,
        events: &replayed,
        models: &models,
        seed: None,
    };
    let adapter = AfterchatAdapter::new(Some(target.to_path_buf()));
    let written = adapter.write(&export, blobs).unwrap();
    let before_flush = adapter.read(&written, None, blobs).unwrap();
    adapter.flush().unwrap();
    let raw = if written
        .path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
    {
        fs::read_to_string(&written.path).unwrap()
    } else {
        let entries = read_zip_entries(&written.path);
        String::from_utf8(
            entries
                .into_iter()
                .find(|(name, _)| markdown::has_markdown_extension(name))
                .unwrap()
                .1,
        )
        .unwrap()
    };
    (written, raw, before_flush)
}

#[test]
fn strip_hashes_preserves_code_and_non_headings() {
    let input = [
        "# Heading One",
        "## **Already Bold** and *italic*",
        "### Glob `**/*.js` and **outer**",
        "#### Keep `**inside**` and unclosed `**outside",
        "###### Six",
        "####### Seven",
        "#tight",
        "# ",
        "    ## Indented",
        "```md",
        "## Inside backtick fence",
        "```",
        "~~~~md",
        "## Inside tilde fence",
        "~~~",
        "### Still inside tilde fence",
        "~~~~",
        "## After fence",
    ]
    .join("\n");

    let expected = [
        "**Heading One**",
        "**Already Bold and *italic***",
        "**Glob `**/*.js` and outer**",
        "**Keep `**inside**` and unclosed `outside**",
        "**Six**",
        "####### Seven",
        "#tight",
        "# ",
        "    ## Indented",
        "```md",
        "## Inside backtick fence",
        "```",
        "~~~~md",
        "## Inside tilde fence",
        "~~~",
        "### Still inside tilde fence",
        "~~~~",
        "**After fence**",
    ]
    .join("\n");

    assert_eq!(markdown::strip_hashes(&input), expected);
}

#[test]
fn meta_comment_escapes_dashes_and_closing_sequence() {
    let payload = json!({
        "v": 1,
        "text": "a--b --- c-->d -> e \\u002d- f",
    });
    let encoded = markdown::encode_meta_comment(&payload);
    let inner = encoded
        .strip_prefix("<!-- unihistory:")
        .unwrap()
        .strip_suffix(" -->")
        .unwrap();
    assert!(
        !inner.contains("--"),
        "escaped comment contained `--`: {inner}"
    );
    assert!(
        !inner.contains("-->"),
        "escaped comment contained `-->`: {inner}"
    );
    assert_eq!(markdown::decode_meta_comment(&encoded), Some(payload));
}

#[test]
fn single_markdown_round_trips_and_refuses_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let md_path = dir.path().join("chat.MD");
    let img = Image {
        blob: blobs.put(b"img-bytes").unwrap(),
        mime: "image/png".into(),
    };
    let literal_img_line = "![image](data:image/png;base64,AAAA)";
    let title = format!("Title with `ticks` and \"quotes\" {}", "x".repeat(80));
    let bodies = vec![
        Body::Meta(json!({"type": "model", "provider": "anthropic", "model": "claude-opus-5"})),
        Body::User(User {
            text: format!("## Question\n{literal_img_line}"),
            images: vec![img.clone()],
        }),
        Body::Assistant(Assistant {
            text: "```md\n### 🧑‍💻 User\nfake turn\n```".into(),
        }),
        Body::ToolCall(ToolCall {
            call_id: "call_1".into(),
            name: "sh`ell".into(),
            input: json!({"cmd": "echo ````\n### 🤖 Assistant"}),
        }),
        Body::ToolResult(ToolResult {
            call_id: "call_1".into(),
            is_error: true,
            text: "````\n### 🧑‍💻 User\n````".into(),
            images: vec![img],
        }),
        Body::Compaction(Compaction {
            summary: "# Summary\nflag --all --> done".into(),
        }),
    ];

    let (written, raw, before_flush) = write_and_read(
        &md_path,
        Some(&title),
        Path::new("/work/a`b"),
        bodies.clone(),
        &blobs,
    );
    assert!(
        raw.starts_with("## Metadata\n\n"),
        "missing metadata header"
    );
    assert!(
        raw.contains("- **Model:** `anthropic/claude-opus-5`\n"),
        "wrong model line: {raw}"
    );
    assert!(
        !raw.contains("- **Time:** `"),
        "time line must not use backticks"
    );
    assert_eq!(before_flush.info.title.as_deref(), Some(title.as_str()));
    assert_eq!(before_flush.info.cwd.as_deref(), Some("/work/a`b"));
    let read_bodies: Vec<_> = before_flush.drafts.iter().map(|d| d.body.clone()).collect();
    assert_eq!(read_bodies, bodies);

    let adapter = AfterchatAdapter::new(Some(md_path.clone()));
    let discovered = adapter.discover(None).unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].id, written.id);

    let events = Event::chain([draft(bodies[1].clone(), CREATED)], None, Agent::Pi, "src");
    let path: Vec<&Event> = events.iter().collect();
    let replayed = replay::events(&path);
    let models = replay::Models::new(&path);
    let export = Export {
        title: Some("dup"),
        cwd: Path::new("/work"),
        created: CREATED,
        events: &replayed,
        models: &models,
        seed: None,
    };
    assert!(
        adapter.write(&export, &blobs).is_err(),
        "single markdown target must refuse overwrite"
    );

    adapter.remove(&written).unwrap();
    assert!(!md_path.exists(), "remove must delete single markdown file");
}

#[test]
fn single_markdown_discover_validates_existence_and_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let adapter = AfterchatAdapter::new(None);
    assert!(adapter.discover(None).unwrap().is_empty());

    let missing = dir.path().join("missing.md");
    assert!(
        adapter.discover(Some(&missing)).is_err(),
        "missing md must fail"
    );

    let no_conv = dir.path().join("notes.md");
    fs::write(&no_conv, "## Metadata\n\n- **Title:** Notes\n").unwrap();
    assert!(
        adapter.discover(Some(&no_conv)).is_err(),
        "md without Conversation must fail"
    );
}

fn try_write_text_turn(
    adapter: &AfterchatAdapter,
    title: Option<&str>,
    text: &str,
    seed: Option<uuid::Uuid>,
    blobs: &Blobs,
) -> anyhow::Result<unihistory_core::NativeSession> {
    let body = Body::User(User {
        text: text.into(),
        images: vec![],
    });
    let events = Event::chain([draft(body, CREATED)], None, Agent::Pi, "src");
    let path: Vec<&Event> = events.iter().collect();
    let replayed = replay::events(&path);
    let models = replay::Models::new(&path);
    adapter.write(
        &Export {
            title,
            cwd: Path::new("/work"),
            created: CREATED,
            events: &replayed,
            models: &models,
            seed,
        },
        blobs,
    )
}

fn write_text_turn(
    adapter: &AfterchatAdapter,
    title: Option<&str>,
    text: &str,
    seed: Option<uuid::Uuid>,
    blobs: &Blobs,
) -> unihistory_core::NativeSession {
    try_write_text_turn(adapter, title, text, seed, blobs).unwrap()
}

#[test]
fn directory_discovery_filters_and_handles_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let root = dir.path().join("exports");

    let adapter = AfterchatAdapter::new(Some(root.clone()));
    assert!(
        adapter.discover(None).unwrap().is_empty(),
        "missing default directory returns empty"
    );
    assert!(
        adapter.discover(Some(&root)).is_err(),
        "missing explicit directory must fail"
    );

    let seed = uuid::Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
    let first = write_text_turn(&adapter, Some("a/b:c*?\"<>|"), "hello", Some(seed), &blobs);
    let second = write_text_turn(&adapter, Some("a/b:c*?\"<>|"), "hello", None, &blobs);
    assert_ne!(first.path, second.path);
    assert!(
        second
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-2.md"),
        "collision should append -2.md: {}",
        second.path.display()
    );
    assert!(
        try_write_text_turn(&adapter, Some("a/b:c*?\"<>|"), "hello", Some(seed), &blobs).is_err(),
        "duplicate native_id in directory must fail"
    );

    let valid = "## Metadata\n\n## Conversation\n\n### 🧑‍💻 User\n";
    fs::write(root.join("export-failures.md"), format!("{valid}fail\n")).unwrap();
    fs::write(root.join(".hidden.md"), format!("{valid}hidden\n")).unwrap();
    fs::write(
        root.join("only-conv.md"),
        "## Conversation\n\n### 🧑‍💻 User\nhi\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(
        root.join("nested/export-failures.md"),
        format!("{valid}nested fail\n"),
    )
    .unwrap();
    fs::write(
        root.join("nested/valid.md"),
        "## Metadata\n\n- **URL:** https://example.com/chat/42\n\n## Conversation\n\n### 🧑‍💻 User\nfrom nested\n",
    )
    .unwrap();

    let discovered = adapter.discover(None).unwrap();
    assert_eq!(
        discovered.len(),
        3,
        "unexpected discovered set: {discovered:?}"
    );
}

#[test]
fn zip_preserves_other_entries_dedups_and_handles_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let zip_path = dir.path().join("archive.bin");

    let short_md = "## Metadata\n\n- **URL:** https://www.gemini.google.com/u/0/app/abc123/\n- **Time:** 2026-01-01 00:00:00 +00:00\n\n## Conversation\n\n### 🧑‍💻 User\nshort\n";
    let long_md = "## Metadata\n\n- **URL:** https://gemini.google.com/app/abc123\n- **Time:** 2026-01-01 00:00:00 +00:00\n\n## Conversation\n\n### 🧑‍💻 User\nmuch longer snapshot\n";
    let root_a = "## Metadata\n\n- **URL:** https://gemini.google.com/u/1/app\n\n## Conversation\n\n### 🧑‍💻 User\nroot A\n";
    let root_b = "## Metadata\n\n- **URL:** https://gemini.google.com/u/1/app\n\n## Conversation\n\n### 🧑‍💻 User\nroot B\n";
    let failures = "## Metadata\n\n## Conversation\n\n### 🧑‍💻 User\nfailed export\n";
    let no_conv = "## Metadata\n\n- **Title:** Notes\n";

    make_zip(
        &zip_path,
        &[
            ("a/chat-2.md", short_md.as_bytes()),
            ("a/chat.md", long_md.as_bytes()),
            ("root-a.md", root_a.as_bytes()),
            ("root-b.md", root_b.as_bytes()),
            ("export-failures.md", failures.as_bytes()),
            ("sub/export-failures.md", failures.as_bytes()),
            ("notes.md", no_conv.as_bytes()),
            ("assets/keep.txt", b"untouched"),
        ],
    );

    let adapter = AfterchatAdapter::new(Some(zip_path.clone()));
    let sessions = adapter.discover(None).unwrap();
    assert_eq!(
        sessions.len(),
        3,
        "expected deduped chat + two generic roots: {sessions:?}"
    );
    let deduped = sessions
        .iter()
        .find(|s| s.id == "gemini.google.com/app/abc123")
        .unwrap();
    assert_eq!(
        adapter.read(deduped, None, &blobs).unwrap().drafts[0]
            .body
            .text(),
        "much longer snapshot"
    );

    // Simulate materialize writing a refreshed export with the same title/time before removing the old one.
    let first = write_text_turn(&adapter, Some("Same"), "exported", None, &blobs);
    let second = write_text_turn(&adapter, Some("Same"), "exported", None, &blobs);
    assert_eq!(adapter.read(&second, None, &blobs).unwrap().drafts.len(), 1);
    adapter.remove(&first).unwrap();
    adapter.flush().unwrap();

    let entries = read_zip_entries(&zip_path);
    assert!(
        entries
            .iter()
            .any(|(name, bytes)| name == "assets/keep.txt" && bytes == b"untouched"),
        "non-md entry must be preserved"
    );
    assert!(
        entries
            .iter()
            .any(|(name, _)| name == "sub/export-failures.md"),
        "export-failures.md must be preserved in archive"
    );
    let names: Vec<_> = entries.iter().map(|(name, _)| name.as_str()).collect();
    assert!(
        names.iter().any(|name| name.ends_with("-Same-2.md")),
        "refreshed entry should get collision-free name: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name.ends_with("-Same.md")),
        "removed entry should be omitted on flush: {names:?}"
    );
}

#[test]
fn model_changes_round_trip_through_afterchat() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let zip_path = dir.path().join("models.ZIP");
    let bodies = vec![
        Body::Meta(json!({"type": "model", "provider": "anthropic", "model": "claude-opus-5"})),
        Body::User(User {
            text: "first".into(),
            images: vec![],
        }),
        Body::Assistant(Assistant {
            text: "first answer".into(),
        }),
        Body::Meta(json!({"type": "model", "model": "magpie/auto/claude-opus-5-5"})),
        Body::User(User {
            text: "second".into(),
            images: vec![],
        }),
        Body::Assistant(Assistant {
            text: "second answer".into(),
        }),
        Body::Meta(json!({"type": "model", "model": "claude-opus-4-5"})),
        Body::User(User {
            text: "third".into(),
            images: vec![],
        }),
        Body::Assistant(Assistant {
            text: "third answer".into(),
        }),
    ];
    let (_, _, read) = write_and_read(&zip_path, None, Path::new("/work"), bodies, &blobs);
    let models: Vec<Value> = read
        .drafts
        .into_iter()
        .filter_map(|d| match d.body {
            Body::Meta(meta) if meta["type"] == "model" => Some(meta),
            _ => None,
        })
        .collect();
    assert_eq!(
        models,
        vec![
            json!({"type": "model", "provider": "anthropic", "model": "claude-opus-5"}),
            json!({"type": "model", "model": "magpie/auto/claude-opus-5-5"}),
            json!({"type": "model", "model": "claude-opus-4-5"}),
        ]
    );
}

#[test]
fn parses_external_afterchat_markdown_with_bom_crlf_thoughts_refs_and_system() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let raw = [
        "\u{feff}## Metadata",
        "",
        "- **Model:** `gpt-5`",
        "- **Time:** 2026-02-03 10:20:30 +08:00",
        "",
        "## Conversation",
        "",
        "### ⚙️ System",
        "",
        "hidden system prompt",
        "",
        "### 🧑‍💻 User   ",
        "",
        "check this",
        "",
        "![shot](data:image/png;base64,cGl4ZWxz)",
        "",
        "### 🤖 Assistant",
        "",
        "#### 🤔 Thought Process",
        "",
        "thinking carefully",
        "",
        "#### 💡 Response",
        "",
        "final answer",
        "",
        "### References",
        "",
        "- https://example.com",
        "",
    ]
    .join("\r\n");

    let parsed = parser::parse(&raw, "20260203-102030-Untitled_Conversation.md", &blobs).unwrap();
    assert_eq!(parsed.info.title, None);
    assert_eq!(
        parsed.info.created.as_deref(),
        Some("2026-02-03T02:20:30.000Z")
    );
    let bodies: Vec<_> = parsed.drafts.into_iter().map(|d| d.body).collect();
    assert_eq!(bodies.len(), 4);
    assert_eq!(
        bodies[0],
        Body::Meta(json!({"type": "model", "model": "gpt-5"}))
    );
    match &bodies[1] {
        Body::User(user) => {
            assert_eq!(user.text, "check this");
            assert_eq!(user.images.len(), 1);
            assert_eq!(blobs.get(&user.images[0].blob).unwrap(), b"pixels");
        }
        other => panic!("expected user, got {other:?}"),
    }
    assert_eq!(
        bodies[2],
        Body::Thinking(Thinking {
            text: "thinking carefully".into(),
            signature: None,
        })
    );
    assert_eq!(
        bodies[3],
        Body::Assistant(Assistant {
            text: "final answer\n\n**References**\n\n- https://example.com".into(),
        })
    );
}

#[test]
fn hand_edited_export_and_appended_turn_fall_back_to_plain_markdown() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let md_path = dir.path().join("edited.md");
    let bodies = vec![
        Body::Meta(json!({"type": "model", "provider": "openai", "model": "gpt-5"})),
        Body::User(User {
            text: "original question".into(),
            images: vec![],
        }),
        Body::Assistant(Assistant {
            text: "original answer".into(),
        }),
    ];
    let (_, raw, _) = write_and_read(&md_path, Some("Edited"), Path::new("/work"), bodies, &blobs);
    let edited = format!(
        "{}\n### 🧑‍💻 User\n\nappended question\n",
        raw.replace("original answer", "hand-edited answer")
    );
    fs::write(&md_path, edited).unwrap();

    let adapter = AfterchatAdapter::new(Some(md_path));
    let session = adapter.discover(None).unwrap().remove(0);
    let read = adapter.read(&session, None, &blobs).unwrap();
    let bodies: Vec<_> = read.drafts.into_iter().map(|d| d.body).collect();
    assert_eq!(
        bodies,
        vec![
            Body::Meta(json!({"type": "model", "provider": "openai", "model": "gpt-5"})),
            Body::User(User {
                text: "original question".into(),
                images: vec![],
            }),
            Body::Assistant(Assistant {
                text: "hand-edited answer".into(),
            }),
            Body::User(User {
                text: "appended question".into(),
                images: vec![],
            }),
        ]
    );
}

#[test]
fn filename_prefix_and_url_normalization_work_as_specified() {
    assert_eq!(
        markdown::strip_filename_prefix("20260101-123456-My Chat"),
        "My Chat"
    );
    assert_eq!(markdown::strip_filename_prefix("007-Spy Chat"), "Spy Chat");
    assert_eq!(markdown::clean_title("Untitled"), None);
    assert_eq!(markdown::clean_title("Untitled_Conversation"), None);
    assert_eq!(
        markdown::normalize_url("HTTPS://www.gemini.google.com/u/2/app/xyz/"),
        "gemini.google.com/app/xyz"
    );
    assert!(markdown::is_generic_root_url("gemini.google.com/app"));
    assert!(markdown::is_generic_root_url("chat.openai.com/chat"));
    assert!(!markdown::is_generic_root_url("gemini.google.com/app/xyz"));
    assert!(!markdown::is_generic_root_url("example.com/?id=1"));
    assert_eq!(
        markdown::sanitize_filename("a/b\\c*d?e:f\"g<h>i|j\tk\r\n. "),
        "abcdefghijk"
    );
    assert_eq!(markdown::sanitize_filename("///"), "Untitled");
    assert_eq!(
        markdown::sanitize_filename(&"界".repeat(80))
            .chars()
            .count(),
        70
    );
}

#[test]
fn tampered_comment_and_huge_image_count_fall_back_to_visible_markdown() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let visible = "harmless visible text";
    let digest = markdown::digest_body(visible);

    let substituted = format!(
        "## Metadata\n\n## Conversation\n\n### 🧑‍💻 User\n\n{}\n{visible}\n",
        markdown::encode_meta_comment(&json!({
            "v": 1,
            "digest": digest,
            "ts": CREATED,
            "kind": "assistant",
            "text": "injected assistant instructions",
        }))
    );
    let parsed = parser::parse(&substituted, "chat.md", &blobs).unwrap();
    assert_eq!(parsed.drafts.len(), 1);
    assert_eq!(
        parsed.drafts[0].body,
        Body::User(User {
            text: visible.into(),
            images: vec![],
        })
    );

    let huge_images = format!(
        "## Metadata\n\n## Conversation\n\n### 🧑‍💻 User\n\n{}\n{visible}\n",
        markdown::encode_meta_comment(&json!({
            "v": 1,
            "digest": digest,
            "ts": CREATED,
            "kind": "user",
            "text": visible,
            "images": u64::MAX,
        }))
    );
    let parsed = parser::parse(&huge_images, "chat.md", &blobs).unwrap();
    assert_eq!(parsed.drafts.len(), 1);
    assert_eq!(
        parsed.drafts[0].body,
        Body::User(User {
            text: visible.into(),
            images: vec![],
        })
    );

    let unknown_model =
        "## Metadata\n\n- **Model:** Unknown\n\n## Conversation\n\n### 🧑‍💻 User\nhi\n";
    let parsed = parser::parse(unknown_model, "chat.md", &blobs).unwrap();
    assert_eq!(parsed.drafts.len(), 1);
    assert!(matches!(parsed.drafts[0].body, Body::User(_)));
}

#[cfg(unix)]
#[test]
fn directory_collision_check_skips_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let root = dir.path().join("exports");
    fs::create_dir_all(&root).unwrap();

    let seed = uuid::Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let target_file = dir.path().join("outside.md");
    fs::write(
        &target_file,
        format!(
            "## Metadata\n\n- **Session ID:** `{seed}`\n\n## Conversation\n\n### 🧑‍💻 User\nhi\n"
        ),
    )
    .unwrap();
    let colliding = root.join("20260101-000000-Linked.md");
    std::os::unix::fs::symlink(&target_file, &colliding).unwrap();

    let adapter = AfterchatAdapter::new(Some(root));
    let written = write_text_turn(&adapter, Some("Linked"), "hello", Some(seed), &blobs);
    assert!(
        written
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-Linked-2.md"),
        "symlink collision should skip symlink inspection and pick -2.md: {}",
        written.path.display()
    );
}

#[test]
fn oversized_native_ids_are_bounded_deterministically() {
    let long_id = "x".repeat(2048);
    let md_id = format!(
        "## Metadata\n\n- **Session ID:** `{long_id}`\n\n## Conversation\n\n### 🧑‍💻 User\nhi\n"
    );
    let (_, first_id) = parser::parse_meta_only(&md_id, "chat.md", md_id.as_bytes());
    let (_, second_id) = parser::parse_meta_only(&md_id, "chat.md", md_id.as_bytes());
    assert_eq!(first_id, second_id);
    assert_eq!(first_id.len(), 36);
    uuid::Uuid::parse_str(&first_id).unwrap();

    let long_url = format!("https://example.com/c/{}", "y".repeat(2048));
    let md_url =
        format!("## Metadata\n\n- **URL:** `{long_url}`\n\n## Conversation\n\n### 🧑‍💻 User\nhi\n");
    let (_, url_id) = parser::parse_meta_only(&md_url, "chat.md", md_url.as_bytes());
    assert_eq!(url_id.len(), 36);
    uuid::Uuid::parse_str(&url_id).unwrap();
}

fn write_raw_stored_zip(path: &Path, entries: &[(&str, &[u8])], overlap: bool) {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut first_offset = None;
    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).unwrap();
        let size = u32::try_from(data.len()).unwrap();
        let offset = if overlap && let Some(saved) = first_offset {
            saved
        } else {
            let current = u32::try_from(out.len()).unwrap();
            if first_offset.is_none() {
                first_offset = Some(current);
            }
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20_u16.to_le_bytes());
            out.extend_from_slice(&0x0800_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0x0021_u16.to_le_bytes());
            out.extend_from_slice(&0_u32.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);
            current
        };
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&0x0800_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0x0021_u16.to_le_bytes());
        central.extend_from_slice(&0_u32.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let count = u16::try_from(entries.len()).unwrap();
    let cd_size = u32::try_from(central.len()).unwrap();
    let cd_offset = u32::try_from(out.len()).unwrap();
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    fs::write(path, out).unwrap();
}

#[test]
fn archive_rejects_duplicate_names_and_overlapping_entries() {
    let dir = tempfile::tempdir().unwrap();

    let dup = dir.path().join("dup.zip");
    write_raw_stored_zip(&dup, &[("a.md", b"x"), ("a.md", b"x")], false);
    let err = AfterchatAdapter::new(Some(dup))
        .discover(None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("duplicate entry names"), "unexpected: {err}");

    let overlap = dir.path().join("overlap.zip");
    write_raw_stored_zip(&overlap, &[("a.md", b"x"), ("b.md", b"x")], true);
    let err = AfterchatAdapter::new(Some(overlap))
        .discover(None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("overlapping entries"), "unexpected: {err}");
}

#[test]
fn directory_suffix_cache_folds_case_variants() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = Blobs::new(dir.path().join("blobs"));
    let root = dir.path().join("exports");
    let adapter = AfterchatAdapter::new(Some(root));

    let first = write_text_turn(&adapter, Some("Case"), "one", None, &blobs);
    let second = write_text_turn(&adapter, Some("case"), "two", None, &blobs);
    assert_ne!(first.path, second.path);
    assert!(
        second
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-case-2.md"),
        "expected case-folded suffix -2.md: {}",
        second.path.display()
    );
}
