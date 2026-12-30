use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use unihistory_adapter_support::{files, json, sqlite};
use unihistory_core::{Agent, journal};
use unihistory_provider_rikkahub::ZipKind;

use crate::RikkahubAdapter;
use crate::registry::is_enabled;

const MAGIC_BYTES: u64 = 16;
const MAX_HEAD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SUMMARY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_ZSTD_WINDOW_LOG: u32 = 23;
const HEAD_LINES: usize = 8;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";
const SQLITE_EXTENSIONS: [&str; 4] = ["db", "sqlite", "sqlite3", "vscdb"];
const DISABLED_AFTERCHAT: &str =
    "afterchat support is disabled in this build; rebuild with the `afterchat` Cargo feature";

enum AntigravityKind {
    Cli,
    Desktop,
}

/// Returns the enabled agents that should inspect `path` when `--agent` is omitted.
///
/// Files, archives, and databases are matched to their owning agent by layout, magic bytes, or header structure. Directories return directory-capable agents, excluding `RikkaHub` backups and gating `Paseo` on an `agents` subdirectory.
///
/// # Errors
///
/// Returns an error if `path` cannot be read, matches no supported agent, or is ambiguous between agents that share a format.
pub fn agents_for_path(path: &Path) -> Result<Vec<Agent>> {
    let metadata = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if metadata.is_dir() {
        return agents_for_dir(path);
    }
    if metadata.is_file() {
        return agents_for_file(path);
    }
    bail!("{} is not a regular file or directory", path.display())
}

fn agents_for_dir(path: &Path) -> Result<Vec<Agent>> {
    if unihistory_provider_grok::has_web_export_in_dir(path)? {
        return Ok(vec![Agent::GrokWeb]);
    }
    let antigravity = has_uuid_db(&path.join("conversations"))?
        .then(|| antigravity_kind(path, path))
        .transpose()?;
    let has_paseo_agents = path.join("agents").is_dir();
    let agents = Agent::ALL
        .into_iter()
        .filter(|&agent| is_enabled(agent))
        .filter(|&agent| match agent {
            Agent::Rikkahub | Agent::GrokWeb => false,
            Agent::Paseo => has_paseo_agents,
            Agent::Antigravity => !matches!(antigravity, Some(AntigravityKind::Desktop)),
            Agent::AntigravityDesktop => !matches!(antigravity, Some(AntigravityKind::Cli)),
            _ => true,
        })
        .collect();
    Ok(agents)
}

fn agents_for_file(path: &Path) -> Result<Vec<Agent>> {
    let magic = read_magic(path)?;
    if is_vibe_file(path) {
        return Ok(vec![Agent::Vibe]);
    }
    if is_zip(path, &magic) {
        return agent_for_zip(path);
    }
    if is_sqlite(path, &magic) {
        return agent_for_sqlite(path);
    }
    if ext_eq(path, "md") || ext_eq(path, "markdown") {
        return afterchat_if_enabled();
    }
    if ext_eq(path, "json") && unihistory_provider_grok::is_web_export_json(path)? {
        return Ok(vec![Agent::GrokWeb]);
    }
    if is_jsonl_candidate(path, &magic) {
        return agent_for_jsonl(path, &magic);
    }
    bail!(
        "no supported agent recognizes {}; pass --agent <agent> to read it with a specific agent",
        path.display()
    )
}

fn afterchat_if_enabled() -> Result<Vec<Agent>> {
    if is_enabled(Agent::Afterchat) {
        Ok(vec![Agent::Afterchat])
    } else {
        bail!("{DISABLED_AFTERCHAT}")
    }
}

fn agent_for_zip(path: &Path) -> Result<Vec<Agent>> {
    match RikkahubAdapter::classify_zip(path)? {
        ZipKind::Rikkahub => Ok(vec![Agent::Rikkahub]),
        ZipKind::GrokWeb => Ok(vec![Agent::GrokWeb]),
        ZipKind::Markdown => afterchat_if_enabled(),
        ZipKind::Other => bail!(
            "{} holds none of a RikkaHub database (rikka_hub.db), a Grok web export (prod-grok-backend.json), or AfterChat Markdown files",
            path.display()
        ),
    }
}

fn agent_for_sqlite(path: &Path) -> Result<Vec<Agent>> {
    let connection = sqlite::open_read_only(path)?;
    let mut statement = connection.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN (
            'mastra_threads', 'composerHeaders', 'message_nodes', 'messages',
            'sessions', 'session_purge', 'session', 'session_v2',
            'blobs', 'meta', 'trajectory_metadata_blob', 'steps', 'ConversationEntity'
        )",
    )?;
    let tables: HashSet<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if tables.contains("mastra_threads") {
        return Ok(vec![Agent::Mastracode]);
    }
    if tables.contains("composerHeaders") {
        return Ok(vec![Agent::CursorIde]);
    }
    if tables.contains("sessions") && tables.contains("message_nodes") {
        return Ok(vec![Agent::Devin]);
    }
    if tables.contains("sessions") && tables.contains("messages") {
        return Ok(vec![Agent::Hermes]);
    }
    if tables.contains("session") && tables.contains("session_purge") {
        return Ok(vec![Agent::Zcode]);
    }
    if tables.contains("blobs") && tables.contains("meta") {
        return Ok(vec![Agent::Cursor]);
    }
    if tables.contains("trajectory_metadata_blob") || tables.contains("steps") {
        let root = path.parent().and_then(Path::parent);
        let kind = root.map_or_else(
            || {
                bail!(
                    "cannot tell whether {} belongs to antigravity or antigravity-desktop; pass --agent antigravity or --agent antigravity-desktop",
                    path.display()
                )
            },
            |root| antigravity_kind(root, path),
        )?;
        return Ok(vec![match kind {
            AntigravityKind::Cli => Agent::Antigravity,
            AntigravityKind::Desktop => Agent::AntigravityDesktop,
        }]);
    }
    if tables.contains("session") || tables.contains("session_v2") {
        return opencode_or_kilo(path);
    }
    if tables.contains("ConversationEntity") {
        bail!(
            "{} is an unpacked RikkaHub database; pass the backup .zip archive instead",
            path.display()
        );
    }
    bail!(
        "no supported agent recognizes SQLite database {}; pass --agent <agent> to read it with a specific agent",
        path.display()
    )
}

fn agent_for_jsonl(path: &Path, magic: &[u8]) -> Result<Vec<Agent>> {
    let name = file_name_str(path);
    let parent = path.parent();
    let grandparent = parent.and_then(Path::parent);
    let great_grandparent = grandparent.and_then(Path::parent);

    if matches!(name, Some("transcript.jsonl" | "transcript_full.jsonl"))
        && parent.and_then(file_name_str) == Some("logs")
        && grandparent.and_then(file_name_str) == Some(".system_generated")
        && great_grandparent
            .and_then(file_name_str)
            .is_some_and(files::is_uuid)
    {
        return Ok(vec![Agent::AntigravityIde]);
    }
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "Codex rollout files use lowercase .jsonl and .jsonl.zst extensions."
    )]
    let is_codex = name.is_some_and(|name| {
        name.starts_with("rollout-") && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
    });
    if is_codex {
        return Ok(vec![Agent::Codex]);
    }
    if name == Some("wire.jsonl")
        && parent.and_then(file_name_str) == Some("main")
        && grandparent.and_then(file_name_str) == Some("agents")
        && great_grandparent.is_some_and(|dir| dir.join("state.json").is_file())
    {
        return Ok(vec![Agent::Kimi]);
    }
    if name == Some("updates.jsonl") && is_grok_summary(parent) {
        return Ok(vec![Agent::Grok]);
    }

    let mut head = Vec::with_capacity(HEAD_LINES);
    let mut lines = open_jsonl_lines(path, magic, MAX_HEAD_BYTES)?;
    for _ in 0..HEAD_LINES {
        let Some(line) = lines.next() else {
            break;
        };
        let line = line.with_context(|| format!("reading {}", path.display()))?;
        head.push(serde_json::from_str(&line).unwrap_or(Value::Null));
        if let Some(first) = head.first() {
            if first["type"] == "title"
                && let Some(second) = head.get(1)
                && second["type"] == "session"
                && second["id"].is_string()
            {
                return Ok(vec![Agent::Omp]);
            }
            if head.len() == 1 {
                if first["type"] == "session" && first["id"].is_string() {
                    return Ok(vec![if first["createdAt"].is_number() {
                        Agent::Dsh
                    } else {
                        Agent::Pi
                    }]);
                }
                if first["type"] == "session.start"
                    && parent.and_then(file_name_str).is_some_and(files::is_uuid)
                {
                    return Ok(vec![Agent::Copilot]);
                }
                if first["type"] != "title" && files::uuid_jsonl_session(path)?.is_none() {
                    break;
                }
            }
        }
    }
    if files::uuid_jsonl_session(path)?.is_some() {
        return claude_or_qwen(path, &head);
    }
    if name == Some("session.jsonl") && parent.and_then(file_name_str).is_some_and(files::is_uuid) {
        return Ok(vec![Agent::Muse]);
    }
    bail!(
        "no supported agent recognizes {}; pass --agent <agent> to read it with a specific agent",
        path.display()
    )
}

fn claude_or_qwen(path: &Path, head: &[Value]) -> Result<Vec<Agent>> {
    if head.iter().any(|record| {
        record.get("provenance").is_some()
            || record["message"]["parts"].is_array()
            || record.get("systemPayload").is_some()
            || record.get("toolCallResult").is_some()
    }) {
        return Ok(vec![Agent::Qwen]);
    }
    if head.iter().any(|record| {
        record["message"].get("content").is_some()
            || record["isSidechain"].is_boolean()
            || matches!(
                record["type"].as_str(),
                Some(
                    "custom-title"
                        | "last-prompt"
                        | "summary"
                        | "queue-operation"
                        | "file-history-snapshot"
                )
            )
    }) {
        return Ok(vec![Agent::Claude]);
    }
    let parent = path.parent();
    if parent.and_then(file_name_str) == Some("chats") {
        return Ok(vec![Agent::Qwen]);
    }
    if parent.and_then(Path::parent).and_then(file_name_str) == Some("projects") {
        return Ok(vec![Agent::Claude]);
    }
    bail!(
        "cannot tell whether {} belongs to claude or qwen; pass --agent claude or --agent qwen",
        path.display()
    )
}

fn opencode_or_kilo(path: &Path) -> Result<Vec<Agent>> {
    let name = file_name_str(path);
    if name.is_some_and(|name| name.eq_ignore_ascii_case("kilo.db")) {
        return Ok(vec![Agent::Kilo]);
    }
    if name.is_some_and(|name| name.eq_ignore_ascii_case("opencode.db")) {
        return Ok(vec![Agent::Opencode]);
    }
    let parent = path.parent().and_then(file_name_str);
    if parent.is_some_and(|name| name.eq_ignore_ascii_case("kilo")) {
        return Ok(vec![Agent::Kilo]);
    }
    if parent.is_some_and(|name| name.eq_ignore_ascii_case("opencode")) {
        return Ok(vec![Agent::Opencode]);
    }
    bail!(
        "cannot tell whether {} belongs to opencode or kilo; pass --agent opencode or --agent kilo",
        path.display()
    )
}

fn antigravity_kind(root: &Path, target: &Path) -> Result<AntigravityKind> {
    if root.join("conversation_summaries.db").is_file()
        || file_name_str(root) == Some("antigravity-cli")
    {
        return Ok(AntigravityKind::Cli);
    }
    if root.join("agyhub_summaries_proto.pb").is_file()
        || root.join("annotations").is_dir()
        || file_name_str(root) == Some("antigravity")
    {
        return Ok(AntigravityKind::Desktop);
    }
    bail!(
        "cannot tell whether {} belongs to antigravity or antigravity-desktop; pass --agent antigravity or --agent antigravity-desktop",
        target.display()
    )
}

fn has_uuid_db(dir: &Path) -> Result<bool> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(false);
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    for entry in entries {
        let path = entry?.path();
        if ext_eq(&path, "db")
            && path.is_file()
            && path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(files::is_uuid)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_vibe_file(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    match file_name_str(path) {
        Some("CURRENT") => parent.parent().and_then(file_name_str) == Some("unified"),
        Some("meta.json") => parent.join("messages.jsonl").is_file(),
        Some("messages.jsonl") => parent.join("meta.json").is_file(),
        _ => false,
    }
}

fn is_zip(path: &Path, magic: &[u8]) -> bool {
    magic.starts_with(b"PK\x03\x04")
        || magic.starts_with(b"PK\x05\x06")
        || magic.starts_with(b"PK\x07\x08")
        || ext_eq(path, "zip")
}

fn is_sqlite(path: &Path, magic: &[u8]) -> bool {
    magic.starts_with(SQLITE_MAGIC) || SQLITE_EXTENSIONS.iter().any(|ext| ext_eq(path, ext))
}

fn is_jsonl_candidate(path: &Path, magic: &[u8]) -> bool {
    ext_eq(path, "jsonl")
        || journal::is_compressed(path)
        || magic.starts_with(&ZSTD_MAGIC)
        || magic.iter().copied().find(|b| !b.is_ascii_whitespace()) == Some(b'{')
}

fn read_magic(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut magic = Vec::with_capacity(16);
    file.take(MAGIC_BYTES)
        .read_to_end(&mut magic)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(magic)
}

fn is_grok_summary(parent: Option<&Path>) -> bool {
    let Some(summary_path) = parent.map(|dir| dir.join("summary.json")) else {
        return false;
    };
    let Ok(file) = File::open(&summary_path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    if !metadata.is_file() || metadata.len() > MAX_SUMMARY_BYTES {
        return false;
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_SUMMARY_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
        || u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_SUMMARY_BYTES
    {
        return false;
    }
    let Ok(summary) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    json::string(&summary["info"]["id"]).is_some()
}

fn open_jsonl_lines(
    path: &Path,
    magic: &[u8],
    max_bytes: u64,
) -> Result<impl Iterator<Item = io::Result<String>> + use<>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let reader: Box<dyn Read> = if journal::is_compressed(path) || magic.starts_with(&ZSTD_MAGIC) {
        let mut decoder = zstd::Decoder::new(file)?;
        decoder.window_log_max(MAX_ZSTD_WINDOW_LOG)?;
        Box::new(decoder)
    } else {
        Box::new(file)
    };
    Ok(BufReader::new(reader.take(max_bytes)).lines())
}

fn ext_eq(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

fn file_name_str(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::Path;

    use rusqlite::Connection;
    use serde_json::{Value, json};
    use unihistory_core::{Agent, Source};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use crate::{DshAdapter, OpenhandsAdapter, PiAdapter, VibeAdapter};

    const UUID: &str = "11111111-1111-4111-8111-111111111111";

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

    fn write_jsonl(path: &Path, records: &[Value]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut body = String::new();
        for record in records {
            body.push_str(&record.to_string());
            body.push('\n');
        }
        fs::write(path, body).unwrap();
    }

    fn write_sqlite(path: &Path, schema: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        Connection::open(path)
            .unwrap()
            .execute_batch(schema)
            .unwrap();
    }

    #[test]
    fn detects_zip_archives() {
        let dir = tempfile::tempdir().unwrap();

        let rikkahub = dir.path().join("backup.zip");
        write_zip(&rikkahub, &[("rikka_hub.db", b"placeholder")]);
        assert_eq!(
            super::agents_for_path(&rikkahub).unwrap(),
            [Agent::Rikkahub],
            "zip with rikka_hub.db should route to rikkahub"
        );

        let incomplete_rikkahub = dir.path().join("settings-only.zip");
        write_zip(&incomplete_rikkahub, &[("settings.json", b"{}")]);
        assert_eq!(
            super::agents_for_path(&incomplete_rikkahub).unwrap(),
            [Agent::Rikkahub],
            "zip with settings.json should route to rikkahub for its actionable error"
        );

        let markdown = dir.path().join("export.zip");
        write_zip(&markdown, &[("chat.md", b"## Conversation\n")]);
        let empty = dir.path().join("empty.zip");
        write_zip(&empty, &[]);
        if cfg!(feature = "afterchat") {
            assert_eq!(
                super::agents_for_path(&markdown).unwrap(),
                [Agent::Afterchat],
                "zip with markdown entry should route to afterchat"
            );
            assert_eq!(
                super::agents_for_path(&empty).unwrap(),
                [Agent::Afterchat],
                "empty zip should route to afterchat"
            );
        } else {
            assert!(
                super::agents_for_path(&markdown)
                    .unwrap_err()
                    .to_string()
                    .contains("afterchat support is disabled"),
                "markdown zip should explain afterchat is disabled"
            );
            assert!(
                super::agents_for_path(&empty)
                    .unwrap_err()
                    .to_string()
                    .contains("afterchat support is disabled"),
                "empty zip should explain afterchat is disabled"
            );
        }

        let other = dir.path().join("other.zip");
        write_zip(&other, &[("notes.txt", b"hello")]);
        assert!(
            super::agents_for_path(&other)
                .unwrap_err()
                .to_string()
                .contains("rikka_hub.db"),
            "unrecognized zip should mention missing rikka_hub.db and Markdown files"
        );

        let grok_zip = dir.path().join("grok-export.zip");
        write_zip(
            &grok_zip,
            &[
                (
                    "ttl/30d/export_data/11111111-1111-4111-8111-111111111111/prod-grok-backend.json",
                    br#"{"conversations":[]}"#,
                ),
                ("notes/unrelated.md", b"# readme\n"),
            ],
        );
        assert_eq!(
            super::agents_for_path(&grok_zip).unwrap(),
            [Agent::GrokWeb],
            "grok export zip should route to grok-web even when unrelated markdown files exist"
        );

        let grok_dir = dir
            .path()
            .join("grok-unpacked/ttl/30d/export_data/11111111-1111-4111-8111-111111111111");
        fs::create_dir_all(&grok_dir).unwrap();
        let grok_json = grok_dir.join("prod-grok-backend.json");
        fs::write(&grok_json, br#"{"conversations":[]}"#).unwrap();
        assert_eq!(
            super::agents_for_path(&dir.path().join("grok-unpacked")).unwrap(),
            [Agent::GrokWeb],
            "unpacked grok export directory should route to grok-web"
        );
        assert_eq!(
            super::agents_for_path(&grok_json).unwrap(),
            [Agent::GrokWeb],
            "standalone prod-grok-backend.json should route to grok-web"
        );

        let oversized_eocd = dir.path().join("too-many-entries.zip");
        let mut eocd = [0_u8; 22];
        eocd[0..4].copy_from_slice(b"PK\x05\x06");
        eocd[10..12].copy_from_slice(&60_000_u16.to_le_bytes());
        fs::write(&oversized_eocd, eocd).unwrap();
        assert!(
            super::agents_for_path(&oversized_eocd)
                .unwrap_err()
                .to_string()
                .contains("exceeding the 50000 entry limit"),
            "oversized ZIP entry count should fail before parsing the central directory"
        );
    }

    #[test]
    fn distinguishes_pi_omp_and_dsh_headers() {
        let dir = tempfile::tempdir().unwrap();

        let pi = dir.path().join("pi.jsonl");
        write_jsonl(
            &pi,
            &[
                json!({"type": "session", "version": 3, "id": "pi-1", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/work"}),
            ],
        );
        let omp = dir.path().join("omp.jsonl");
        write_jsonl(
            &omp,
            &[
                json!({"type": "title", "v": 1, "title": "Title"}),
                json!({"type": "session", "version": 3, "id": "omp-1", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/work"}),
            ],
        );
        let dsh = dir.path().join("dsh.jsonl");
        write_jsonl(
            &dsh,
            &[
                json!({"type": "session", "version": 4, "id": "dsh-1", "createdAt": 1_767_225_600_000_i64, "cwd": "/work"}),
            ],
        );
        let dsh_zstd = dir.path().join("dsh.jsonl.zst");
        fs::write(
            &dsh_zstd,
            zstd::encode_all(fs::read(&dsh).unwrap().as_slice(), 1).unwrap(),
        )
        .unwrap();

        assert_eq!(
            super::agents_for_path(&pi).unwrap(),
            [Agent::Pi],
            "pi header"
        );
        assert_eq!(
            super::agents_for_path(&omp).unwrap(),
            [Agent::Omp],
            "omp header"
        );
        assert_eq!(
            super::agents_for_path(&dsh).unwrap(),
            [Agent::Dsh],
            "dsh header"
        );
        assert_eq!(
            super::agents_for_path(&dsh_zstd).unwrap(),
            [Agent::Dsh],
            "compressed dsh header"
        );

        let pi_adapter = PiAdapter::new(Agent::Pi, dir.path().to_path_buf());
        let dsh_adapter = DshAdapter::new(dir.path().to_path_buf());
        assert_eq!(
            pi_adapter.discover(Some(&pi)).unwrap().len(),
            1,
            "pi adapter should accept pi header"
        );
        assert!(
            pi_adapter.discover(Some(&dsh)).unwrap().is_empty(),
            "pi adapter should ignore dsh header"
        );
        assert_eq!(
            dsh_adapter.discover(Some(&dsh)).unwrap().len(),
            1,
            "dsh adapter should accept dsh header"
        );
        assert!(
            dsh_adapter.discover(Some(&pi)).unwrap().is_empty(),
            "dsh adapter should ignore pi header"
        );

        let pi_beside_summary = dir.path().join("with-summary");
        fs::create_dir_all(&pi_beside_summary).unwrap();
        fs::write(pi_beside_summary.join("summary.json"), "{}").unwrap();
        let pi_same_dir = pi_beside_summary.join("pi.jsonl");
        write_jsonl(
            &pi_same_dir,
            &[
                json!({"type": "session", "version": 3, "id": "pi-2", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/work"}),
            ],
        );
        assert_eq!(
            super::agents_for_path(&pi_same_dir).unwrap(),
            [Agent::Pi],
            "unrelated summary.json beside a pi journal must not hijack detection to grok"
        );
        let grok_dir = dir.path().join("grok-session");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(grok_dir.join("summary.json"), r#"{"info":{"id":"grok-1"}}"#).unwrap();
        let grok_updates = grok_dir.join("updates.jsonl");
        fs::write(&grok_updates, "{}\n").unwrap();
        assert_eq!(
            super::agents_for_path(&grok_updates).unwrap(),
            [Agent::Grok],
            "updates.jsonl beside a valid grok summary.json should route to grok"
        );
    }

    #[test]
    fn distinguishes_claude_and_qwen_uuid_jsonl() {
        let dir = tempfile::tempdir().unwrap();

        let claude_by_content = dir.path().join(format!("{UUID}.jsonl"));
        write_jsonl(
            &claude_by_content,
            &[json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hi"}})],
        );
        assert_eq!(
            super::agents_for_path(&claude_by_content).unwrap(),
            [Agent::Claude],
            "claude message content marker should select claude"
        );

        let qwen_dir = dir.path().join("qwen");
        let qwen_by_content = qwen_dir.join(format!("{UUID}.jsonl"));
        write_jsonl(
            &qwen_by_content,
            &[
                json!({"type": "user", "uuid": "u1", "provenance": "user", "message": {"role": "user", "parts": [{"text": "hi"}]}}),
            ],
        );
        assert_eq!(
            super::agents_for_path(&qwen_by_content).unwrap(),
            [Agent::Qwen],
            "qwen provenance/parts marker should select qwen"
        );

        let claude_by_path = dir
            .path()
            .join("projects/demo")
            .join(format!("{UUID}.jsonl"));
        write_jsonl(&claude_by_path, &[json!({"type": "noop"})]);
        assert_eq!(
            super::agents_for_path(&claude_by_path).unwrap(),
            [Agent::Claude],
            "projects ancestor should select claude"
        );

        let qwen_by_path = dir.path().join("chats").join(format!("{UUID}.jsonl"));
        write_jsonl(&qwen_by_path, &[json!({"type": "noop"})]);
        assert_eq!(
            super::agents_for_path(&qwen_by_path).unwrap(),
            [Agent::Qwen],
            "chats parent should select qwen"
        );

        let ambiguous = dir.path().join("elsewhere").join(format!("{UUID}.jsonl"));
        write_jsonl(&ambiguous, &[json!({"type": "noop"})]);
        assert!(
            super::agents_for_path(&ambiguous)
                .unwrap_err()
                .to_string()
                .contains("claude or qwen"),
            "ambiguous uuid jsonl should report claude or qwen"
        );
    }

    #[test]
    fn detects_sqlite_databases_and_ambiguity() {
        let dir = tempfile::tempdir().unwrap();

        let cases = [
            (
                "hermes/state.db",
                "CREATE TABLE sessions (id TEXT); CREATE TABLE messages (id INTEGER);",
                Agent::Hermes,
            ),
            (
                "zcode/db.sqlite",
                "CREATE TABLE session (id TEXT); CREATE TABLE session_purge (session_id TEXT);",
                Agent::Zcode,
            ),
            (
                "mastra/mastra.db",
                "CREATE TABLE mastra_threads (id TEXT);",
                Agent::Mastracode,
            ),
            (
                "devin/sessions.db",
                "CREATE TABLE sessions (id TEXT); CREATE TABLE message_nodes (id INTEGER);",
                Agent::Devin,
            ),
            (
                "cursor/store.db",
                "CREATE TABLE blobs (id TEXT); CREATE TABLE meta (key TEXT);",
                Agent::Cursor,
            ),
            (
                "cursor-ide/state.vscdb",
                "CREATE TABLE composerHeaders (composerId TEXT);",
                Agent::CursorIde,
            ),
            (
                "opencode/opencode.db",
                "CREATE TABLE session (id TEXT);",
                Agent::Opencode,
            ),
            (
                "kilo/kilo.db",
                "CREATE TABLE session_v2 (id TEXT);",
                Agent::Kilo,
            ),
            (
                "opencode/renamed.db",
                "CREATE TABLE session (id TEXT);",
                Agent::Opencode,
            ),
            (
                "kilo/renamed.db",
                "CREATE TABLE session (id TEXT);",
                Agent::Kilo,
            ),
            (
                "antigravity-cli/conversations/a.db",
                "CREATE TABLE trajectory_metadata_blob (id TEXT); CREATE TABLE steps (idx INTEGER);",
                Agent::Antigravity,
            ),
            (
                "antigravity/conversations/a.db",
                "CREATE TABLE trajectory_metadata_blob (id TEXT); CREATE TABLE steps (idx INTEGER);",
                Agent::AntigravityDesktop,
            ),
        ];
        for (rel, schema, expected) in cases {
            let db = dir.path().join(rel);
            write_sqlite(&db, schema);
            assert_eq!(super::agents_for_path(&db).unwrap(), [expected], "{rel}");
        }

        let ambiguous_opencode = dir.path().join("other/renamed.db");
        write_sqlite(&ambiguous_opencode, "CREATE TABLE session (id TEXT);");
        assert!(
            super::agents_for_path(&ambiguous_opencode)
                .unwrap_err()
                .to_string()
                .contains("opencode or kilo"),
            "renamed opencode/kilo database should report ambiguity"
        );

        let rikkahub_db = dir.path().join("rikka_hub.db");
        write_sqlite(&rikkahub_db, "CREATE TABLE ConversationEntity (id TEXT);");
        assert!(
            super::agents_for_path(&rikkahub_db)
                .unwrap_err()
                .to_string()
                .contains("unpacked RikkaHub database"),
            "unpacked rikkahub database should tell user to pass the backup zip"
        );
    }

    #[test]
    fn detects_vibe_files_and_ignores_unrelated_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("session_legacy");
        fs::create_dir_all(&legacy).unwrap();
        let meta = legacy.join("meta.json");
        let messages = legacy.join("messages.jsonl");
        let stray = legacy.join("notes.txt");
        fs::write(&meta, r#"{"session_id":"vibe-1"}"#).unwrap();
        fs::write(&messages, "{}\n").unwrap();
        fs::write(&stray, "not vibe").unwrap();

        assert_eq!(
            super::agents_for_path(&messages).unwrap(),
            [Agent::Vibe],
            "vibe messages.jsonl should route to vibe"
        );
        assert_eq!(
            super::agents_for_path(&meta).unwrap(),
            [Agent::Vibe],
            "vibe meta.json should route to vibe"
        );

        let adapter = VibeAdapter::new(dir.path().to_path_buf());
        assert_eq!(
            adapter.discover(Some(&messages)).unwrap().len(),
            1,
            "vibe adapter should discover messages.jsonl"
        );
        assert!(
            adapter.discover(Some(&stray)).unwrap().is_empty(),
            "vibe adapter should ignore unrelated sibling file"
        );

        let current = dir.path().join("unified/session-1/CURRENT");
        fs::create_dir_all(current.parent().unwrap()).unwrap();
        fs::write(&current, "1").unwrap();
        assert_eq!(
            super::agents_for_path(&current).unwrap(),
            [Agent::Vibe],
            "vibe unified CURRENT should route to vibe"
        );
    }

    #[test]
    fn detects_directory_candidates_and_skips_non_dir_openhands_entries() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        let agents = super::agents_for_path(&plain).unwrap();
        assert!(
            !agents.contains(&Agent::Rikkahub),
            "directories should exclude rikkahub"
        );
        assert!(
            !agents.contains(&Agent::GrokWeb),
            "plain directories should exclude grok-web"
        );
        assert!(
            !agents.contains(&Agent::Paseo),
            "directories without agents/ should exclude paseo"
        );

        fs::create_dir_all(plain.join("agents")).unwrap();
        assert!(
            super::agents_for_path(&plain)
                .unwrap()
                .contains(&Agent::Paseo),
            "directories with agents/ should include paseo"
        );

        let hex_file = plain.join("0123456789abcdef0123456789abcdef");
        fs::write(&hex_file, "not a directory").unwrap();
        let openhands = OpenhandsAdapter::new(plain);
        assert!(
            openhands.discover(None).unwrap().is_empty(),
            "openhands should ignore regular files with 32-hex-char names"
        );

        let agy_cli = dir.path().join("agy-cli");
        fs::create_dir_all(agy_cli.join("conversations")).unwrap();
        fs::write(agy_cli.join("conversations").join(format!("{UUID}.db")), "").unwrap();
        fs::write(agy_cli.join("conversation_summaries.db"), "").unwrap();
        let cli_agents = super::agents_for_path(&agy_cli).unwrap();
        assert!(
            cli_agents.contains(&Agent::Antigravity),
            "antigravity cli directory should include antigravity"
        );
        assert!(
            !cli_agents.contains(&Agent::AntigravityDesktop),
            "antigravity cli directory should exclude antigravity-desktop"
        );

        let agy_desktop = dir.path().join("agy-desktop");
        fs::create_dir_all(agy_desktop.join("conversations")).unwrap();
        fs::write(
            agy_desktop.join("conversations").join(format!("{UUID}.db")),
            "",
        )
        .unwrap();
        fs::create_dir_all(agy_desktop.join("annotations")).unwrap();
        let desktop_agents = super::agents_for_path(&agy_desktop).unwrap();
        assert!(
            desktop_agents.contains(&Agent::AntigravityDesktop),
            "antigravity desktop directory should include antigravity-desktop"
        );
        assert!(
            !desktop_agents.contains(&Agent::Antigravity),
            "antigravity desktop directory should exclude antigravity"
        );

        let agy_ambiguous = dir.path().join("agy-ambiguous");
        fs::create_dir_all(agy_ambiguous.join("conversations")).unwrap();
        fs::write(
            agy_ambiguous
                .join("conversations")
                .join(format!("{UUID}.db")),
            "",
        )
        .unwrap();
        assert!(
            super::agents_for_path(&agy_ambiguous)
                .unwrap_err()
                .to_string()
                .contains("antigravity or antigravity-desktop"),
            "ambiguous antigravity directory should report ambiguity"
        );
    }
}
