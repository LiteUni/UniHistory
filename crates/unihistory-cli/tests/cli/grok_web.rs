//! End-to-end checks for `grok-web` import, lookup, read-only enforcement, and export to `grok`.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use super::support::Home;

const EXPORT_UUID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const CONV_UUID: &str = "11111111-1111-4111-8111-111111111111";

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

// Writes a stored-method ZIP archive without requiring a zip dev-dependency.
fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut archive = Vec::new();
    let mut central = Vec::new();
    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).unwrap();
        let size = u32::try_from(data.len()).unwrap();
        let crc = crc32(data);
        let offset = u32::try_from(archive.len()).unwrap();

        archive.extend_from_slice(b"PK\x03\x04");
        archive.extend_from_slice(&20_u16.to_le_bytes());
        archive.extend_from_slice(&0x0800_u16.to_le_bytes());
        archive.extend_from_slice(&0_u16.to_le_bytes());
        archive.extend_from_slice(&0_u16.to_le_bytes());
        archive.extend_from_slice(&0x0021_u16.to_le_bytes());
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0_u16.to_le_bytes());
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(data);

        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&0x0800_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0x0021_u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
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
    let cd_offset = u32::try_from(archive.len()).unwrap();
    archive.extend_from_slice(&central);
    archive.extend_from_slice(b"PK\x05\x06");
    archive.extend_from_slice(&0_u16.to_le_bytes());
    archive.extend_from_slice(&0_u16.to_le_bytes());
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0_u16.to_le_bytes());
    fs::write(path, archive).unwrap();
}

fn export_json(responses: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "conversations": [
            {
                "conversation": {
                    "id": CONV_UUID,
                    "title": "Grok Web Chat",
                    "create_time": "2026-02-01T10:00:00Z",
                    "modify_time": "2026-02-01T10:05:00Z",
                    "leaf_response_id": null
                },
                "responses": responses
            }
        ],
        "projects": [],
        "tasks": [],
        "media_posts": []
    }))
    .unwrap()
}

fn base_responses() -> Vec<Value> {
    vec![
        json!({
            "response": {
                "_id": "r1",
                "create_time": {"$date": {"$numberLong": "1769940000000"}},
                "sender": "human",
                "message": "hello grok web"
            }
        }),
        json!({
            "response": {
                "_id": "r2",
                "parent_response_id": "r1",
                "create_time": {"$date": {"$numberLong": "1769940001000"}},
                "sender": "assistant",
                "model": "grok-4",
                "message": "hi from grok web"
            }
        }),
    ]
}

#[test]
fn imports_autodetected_grok_web_zip_updates_idempotently_and_enforces_read_only() {
    let home = Home::new();
    let zip_path = home.path("grok.zip");
    let entry_name = format!("ttl/30d/export_data/{EXPORT_UUID}/prod-grok-backend.json");

    let mut responses = base_responses();
    write_zip(&zip_path, &[(&entry_name, &export_json(&responses))]);

    let zip_str = zip_path.to_str().unwrap();
    let first = home.unihistory(&["import", "--path", zip_str]);
    assert!(
        first.contains("1 new, 0 updated, 0 forked, 0 unchanged"),
        "auto-detected grok.zip import should create 1 session: {first}"
    );
    let second = home.unihistory(&["import", "--path", zip_str]);
    assert!(
        second.contains("0 new, 0 updated, 0 forked, 1 unchanged"),
        "re-importing unchanged grok.zip should be idempotent: {second}"
    );

    responses.push(json!({
        "response": {
            "_id": "r3",
            "parent_response_id": "r2",
            "create_time": {"$date": {"$numberLong": "1769940002000"}},
            "sender": "human",
            "message": "follow up"
        }
    }));
    write_zip(&zip_path, &[(&entry_name, &export_json(&responses))]);
    let third = home.unihistory(&["import", "--path", zip_str]);
    assert!(
        third.contains("0 new, 1 updated, 0 forked, 0 unchanged"),
        "re-importing grown grok.zip should append events: {third}"
    );

    let sessions = home.sessions(&["--agent", "grok-web"]);
    assert_eq!(
        sessions.len(),
        1,
        "list --agent grok-web should return session"
    );
    let shown = home.unihistory(&["show", &format!("grok-web:{CONV_UUID}")]);
    assert!(
        shown.contains("hello grok web") && shown.contains("follow up"),
        "show grok-web:<uuid> should display imported turns: {shown}"
    );

    let exported = home.export(&sessions[0], "grok");
    assert!(
        !exported.is_empty(),
        "grok-web session should export into grok CLI"
    );

    for args in [
        &["export", &sessions[0], "--to", "grok-web"][..],
        &["resume", &sessions[0], "--in", "grok-web"][..],
        &["materialize", "--in", "grok-web"][..],
    ] {
        let output = home.run(args);
        assert!(
            !output.status.success(),
            "read-only grok-web should reject {args:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("only read grok-web"),
            "expected read-only error for {args:?}, got: {stderr}"
        );
    }

    let wrong_agent = home.run(&["import", "--agent", "grok", "--path", zip_str]);
    assert!(
        !wrong_agent.status.success(),
        "--agent grok on a grok web export zip should fail"
    );
    let wrong_stderr = String::from_utf8_lossy(&wrong_agent.stderr);
    assert!(
        wrong_stderr.contains("--agent grok-web"),
        "expected actionable hint for --agent grok, got: {wrong_stderr}"
    );
}
