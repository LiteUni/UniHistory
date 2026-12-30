use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, IntoInnerError, Read, Write};
use std::path::{Path, PathBuf};
use std::slice;

use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Map, Value};
use unihistory_adapter_support::{files, sqlite};
use unihistory_core::{Agent, Link, NativeSession, Progress, Stamp, UniHistory, journal};
use unihistory_provider_vibe as vibe;

use crate::registry;

const LEGACY_SYNTHETIC_PREFIX: &str = "baton-synthetic-";
const SYNTHETIC_PREFIX: &str = "unihistory-synthetic-";
const LEGACY_KEY: &str = "baton";
const KEY: &str = "unihistory";

/// Rewrites legacy `baton` markers in active exported native sessions created on this host.
///
/// Updates file-based and SQLite stores idempotently and refreshes cursors for rewritten files whose stamps change.
///
/// # Errors
///
/// Returns an error if reading host export links, rewriting a native store, or updating a cursor fails.
pub fn migrate_exports(history: &UniHistory) -> Result<usize> {
    let links = history.host_export_links()?;
    let mut sqlite_groups: BTreeMap<(&'static str, PathBuf), (Agent, Vec<String>)> =
        BTreeMap::new();
    let mut file_links = Vec::new();
    for (_session_id, link) in links {
        let path = PathBuf::from(&link.path);
        match link.agent {
            Agent::Zcode
            | Agent::Devin
            | Agent::Hermes
            | Agent::Mastracode
            | Agent::Opencode
            | Agent::Kilo => {
                if is_regular_file(&path) {
                    sqlite_groups
                        .entry((link.agent.name(), path))
                        .or_insert_with(|| (link.agent, Vec::new()))
                        .1
                        .push(link.native_id);
                }
            }
            Agent::Openhands
            | Agent::Codex
            | Agent::Copilot
            | Agent::Dsh
            | Agent::Grok
            | Agent::Muse
            | Agent::Vibe => file_links.push(link),
            Agent::Pi
            | Agent::Omp
            | Agent::Claude
            | Agent::Antigravity
            | Agent::AntigravityDesktop
            | Agent::AntigravityIde
            | Agent::Cursor
            | Agent::CursorIde
            | Agent::GrokWeb
            | Agent::Qwen
            | Agent::Kimi
            | Agent::Paseo
            | Agent::Rikkahub
            | Agent::Afterchat => {}
        }
    }

    let mut migrated = 0;
    for ((_name, db_path), (agent, native_ids)) in sqlite_groups {
        let changed_ids = migrate_sqlite_db(agent, &db_path, &native_ids)?;
        migrated += changed_ids.len();
        if !changed_ids.is_empty() && matches!(agent, Agent::Devin | Agent::Hermes) {
            let stamp = sqlite::stamp(&db_path)?;
            let progress = Progress::default();
            for native_id in &native_ids {
                history.refresh_cursor(agent, native_id, &db_path, stamp, &progress)?;
            }
        }
    }
    for link in file_links {
        if migrate_file_export(history, &link)? {
            migrated += 1;
        }
    }

    Ok(migrated)
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn migrate_sqlite_db(agent: Agent, db_path: &Path, native_ids: &[String]) -> Result<Vec<String>> {
    let mut connection = sqlite::open_read_write(db_path)?;
    let mut changed = Vec::new();
    let unique_ids: HashSet<&str> = native_ids.iter().map(String::as_str).collect();
    let mut sorted_ids: Vec<&str> = unique_ids.into_iter().collect();
    sorted_ids.sort_unstable();
    match agent {
        Agent::Zcode | Agent::Opencode | Agent::Kilo if table_exists(&connection, "part")? => {
            for id in sorted_ids {
                if migrate_part_session(&mut connection, id)? {
                    changed.push(id.to_owned());
                }
            }
        }
        Agent::Devin if table_exists(&connection, "message_nodes")? => {
            for id in sorted_ids {
                if migrate_devin_session(&mut connection, id)? {
                    changed.push(id.to_owned());
                }
            }
        }
        Agent::Hermes if table_exists(&connection, "sessions")? => {
            for id in sorted_ids {
                if migrate_hermes_session(&mut connection, id)? {
                    changed.push(id.to_owned());
                }
            }
        }
        Agent::Mastracode if table_exists(&connection, "mastra_messages")? => {
            for id in sorted_ids {
                if migrate_mastracode_session(&mut connection, id)? {
                    changed.push(id.to_owned());
                }
            }
        }
        _ => {}
    }

    Ok(changed)
}

fn table_exists(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

fn migrate_part_session(connection: &mut Connection, session_id: &str) -> Result<bool> {
    let mut updates = Vec::new();
    {
        let mut select = connection.prepare_cached(
            "SELECT id, data FROM part WHERE session_id = ?1 AND instr(data, 'baton') > 0",
        )?;
        let rows = select.query_map([session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, raw) = row?;
            let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let mut modified = false;
            if let Some(call_id) = value.get_mut("callID") {
                modified |= replace_synthetic_prefix(call_id);
            }
            if let Some(metadata) = value
                .pointer_mut("/state/metadata")
                .and_then(Value::as_object_mut)
            {
                modified |= rename_key(metadata, LEGACY_KEY, KEY);
            }
            if modified {
                updates.push((id, serde_json::to_string(&value)?));
            }
        }
    }
    if updates.is_empty() {
        return Ok(false);
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut update = transaction.prepare_cached("UPDATE part SET data = ?1 WHERE id = ?2")?;
        for (id, data) in &updates {
            update.execute(params![data, id])?;
        }
    }
    transaction.commit()?;

    Ok(true)
}

fn migrate_devin_session(connection: &mut Connection, session_id: &str) -> Result<bool> {
    let mut updates = Vec::new();
    {
        let mut select = connection.prepare_cached(
            "SELECT row_id, chat_message FROM message_nodes WHERE session_id = ?1 AND instr(chat_message, 'baton') > 0",
        )?;
        let rows = select.query_map([session_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (row_id, raw) = row?;
            let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if let Some(extensions) = value
                .pointer_mut("/metadata/extensions")
                .and_then(Value::as_object_mut)
                && rename_key(extensions, "baton/compaction", "unihistory/compaction")
            {
                updates.push((row_id, serde_json::to_string(&value)?));
            }
        }
    }
    if updates.is_empty() {
        return Ok(false);
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut update = transaction
            .prepare_cached("UPDATE message_nodes SET chat_message = ?1 WHERE row_id = ?2")?;
        for (row_id, data) in &updates {
            update.execute(params![data, row_id])?;
        }
    }
    transaction.commit()?;

    Ok(true)
}

fn migrate_hermes_session(connection: &mut Connection, session_id: &str) -> Result<bool> {
    let updated = {
        let mut select = connection.prepare_cached(
            "SELECT model_config FROM sessions WHERE id = ?1 AND instr(model_config, 'baton') > 0",
        )?;
        let mut rows = select.query([session_id])?;
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        let raw: String = row.get(0)?;
        let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
            return Ok(false);
        };
        let Some(map) = value.as_object_mut() else {
            return Ok(false);
        };
        if !rename_key(
            map,
            "_baton_compacted_through",
            "_unihistory_compacted_through",
        ) {
            return Ok(false);
        }
        serde_json::to_string(&value)?
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "UPDATE sessions SET model_config = ?1 WHERE id = ?2",
        params![updated, session_id],
    )?;
    transaction.commit()?;

    Ok(true)
}

fn migrate_mastracode_session(connection: &mut Connection, session_id: &str) -> Result<bool> {
    let mut updates = Vec::new();
    {
        let mut select = connection.prepare_cached(
            "SELECT id, content FROM mastra_messages WHERE thread_id = ?1 AND instr(content, 'baton') > 0",
        )?;
        let rows = select.query_map([session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, raw) = row?;
            let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if let Some(metadata) = value.get_mut("metadata").and_then(Value::as_object_mut)
                && rename_key(metadata, LEGACY_KEY, KEY)
            {
                updates.push((id, serde_json::to_string(&value)?));
            }
        }
    }
    if updates.is_empty() {
        return Ok(false);
    }
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut update =
            transaction.prepare_cached("UPDATE mastra_messages SET content = ?1 WHERE id = ?2")?;
        for (id, data) in &updates {
            update.execute(params![data, id])?;
        }
    }
    transaction.commit()?;

    Ok(true)
}

fn open_session_reader(path: &Path, compressed: bool) -> Result<BufReader<Box<dyn Read>>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let reader: Box<dyn Read> = if compressed {
        Box::new(
            zstd::Decoder::new(file)
                .with_context(|| format!("initializing decoder for {}", path.display()))?,
        )
    } else {
        Box::new(file)
    };
    Ok(BufReader::new(reader))
}

fn file_needs_marker_rewrite(agent: Agent, path: &Path, compressed: bool) -> Result<bool> {
    let mut reader = open_session_reader(path, compressed)?;
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        if reader
            .read_until(b'\n', &mut buffer)
            .with_context(|| format!("reading {}", path.display()))?
            == 0
        {
            return Ok(false);
        }
        let Ok(entry) = str::from_utf8(&buffer) else {
            return Ok(false);
        };
        if !entry.contains("baton") {
            continue;
        }
        let trimmed = entry.strip_suffix('\n').unwrap_or(entry);
        let Ok(mut value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if rewrite_line(agent, &mut value) {
            return Ok(true);
        }
    }
}

fn migrate_file_export(history: &UniHistory, link: &Link) -> Result<bool> {
    let path = Path::new(&link.path);
    if link.agent == Agent::Openhands {
        let dir = if path.is_dir() {
            path
        } else if let Some(parent) = path.parent() {
            parent
        } else {
            return Ok(false);
        };
        let legacy = dir.join("baton_times.json");
        let current = dir.join("unihistory_times.json");
        if is_regular_file(&legacy) && !current.exists() {
            fs::rename(&legacy, &current)
                .with_context(|| format!("moving {} to {}", legacy.display(), current.display()))?;
            return Ok(true);
        }
        return Ok(false);
    }
    if !is_regular_file(path) {
        return Ok(false);
    }
    if link.agent == Agent::Vibe
        && (path.file_name() != Some(OsStr::new("messages.jsonl"))
            || !is_regular_file(&path.with_file_name("meta.json")))
    {
        return Ok(false);
    }

    let compressed = journal::is_compressed(path);
    if !file_needs_marker_rewrite(link.agent, path, compressed)? {
        return Ok(false);
    }

    let mut reader = open_session_reader(path, compressed)?;
    let scratch = files::temp_preserving_mode(path)?;
    let mut buffer = Vec::new();
    let mut last_value = None;
    let scratch = if compressed {
        let mut encoder = zstd::Encoder::new(BufWriter::new(scratch), 1)
            .with_context(|| format!("initializing encoder for {}", path.display()))?;
        rewrite_stream(
            link.agent,
            path,
            &mut reader,
            &mut encoder,
            &mut buffer,
            &mut last_value,
        )?;
        encoder
            .finish()
            .with_context(|| format!("finishing compression for {}", path.display()))?
            .into_inner()
            .map_err(IntoInnerError::into_error)
            .with_context(|| format!("flushing {}", path.display()))?
    } else {
        let mut writer = BufWriter::new(scratch);
        rewrite_stream(
            link.agent,
            path,
            &mut reader,
            &mut writer,
            &mut buffer,
            &mut last_value,
        )?;
        writer
            .into_inner()
            .map_err(IntoInnerError::into_error)
            .with_context(|| format!("flushing {}", path.display()))?
    };
    scratch
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("replacing {}", path.display()))?;
    if link.agent == Agent::Vibe
        && let Some(last) = last_value.as_ref()
    {
        update_vibe_fingerprint(&path.with_file_name("meta.json"), last)?;
    }

    let stamp = Stamp::of(path)?;
    refresh_group_cursors(
        history,
        link.agent,
        path,
        stamp,
        slice::from_ref(&link.native_id),
    )?;
    Ok(true)
}

fn rewrite_stream(
    agent: Agent,
    path: &Path,
    reader: &mut BufReader<Box<dyn Read>>,
    writer: &mut impl Write,
    buffer: &mut Vec<u8>,
    last_value: &mut Option<Value>,
) -> Result<()> {
    loop {
        buffer.clear();
        if reader
            .read_until(b'\n', buffer)
            .with_context(|| format!("reading {}", path.display()))?
            == 0
        {
            return Ok(());
        }
        let Ok(chunk) = str::from_utf8(buffer) else {
            writer.write_all(buffer)?;
            continue;
        };
        let (entry, ending) = chunk
            .strip_suffix('\n')
            .map_or((chunk, ""), |stripped| (stripped, "\n"));
        if entry.is_empty() {
            writer.write_all(ending.as_bytes())?;
            continue;
        }
        let Ok(mut value) = serde_json::from_str::<Value>(entry) else {
            writer.write_all(buffer)?;
            continue;
        };
        if rewrite_line(agent, &mut value) {
            serde_json::to_writer(&mut *writer, &value)?;
            writer.write_all(ending.as_bytes())?;
        } else {
            writer.write_all(buffer)?;
        }
        *last_value = Some(value);
    }
}

fn rewrite_line(agent: Agent, value: &mut Value) -> bool {
    match agent {
        Agent::Codex => {
            if value["type"] == "session_meta"
                && let Some(originator) = value.pointer_mut("/payload/originator")
                && originator.as_str() == Some(LEGACY_KEY)
            {
                *originator = Value::String(KEY.to_owned());
                return true;
            }
            false
        }
        Agent::Copilot => {
            if value["type"] == "session.start"
                && let Some(producer) = value.pointer_mut("/data/producer")
                && producer.as_str() == Some(LEGACY_KEY)
            {
                *producer = Value::String(KEY.to_owned());
                return true;
            }
            false
        }
        Agent::Dsh => {
            let mut changed = false;
            if let Some(id) = value.pointer_mut("/data/message/id") {
                changed |= replace_synthetic_prefix(id);
            }
            if let Some(id) = value.pointer_mut("/data/message/toolCallId") {
                changed |= replace_synthetic_prefix(id);
            }
            if let Some(id) = value.pointer_mut("/data/message/source/callId") {
                changed |= replace_synthetic_prefix(id);
            }
            if let Some(content) = value
                .pointer_mut("/data/message/content")
                .and_then(Value::as_array_mut)
            {
                for part in content {
                    if let Some(id) = part.get_mut("id") {
                        changed |= replace_synthetic_prefix(id);
                    }
                }
            }
            changed
        }
        Agent::Grok => {
            let mut changed = false;
            if let Some(id) = value.pointer_mut("/update/toolCallId") {
                changed |= replace_synthetic_prefix(id);
            }
            if let Some(meta) = value
                .pointer_mut("/update/_meta")
                .and_then(Value::as_object_mut)
            {
                changed |= rename_key(meta, LEGACY_KEY, KEY);
            }
            changed
        }
        Agent::Muse => rewrite_muse_value(value),
        Agent::Vibe => {
            let mut changed = false;
            if let Some(id) = value.get_mut("tool_call_id") {
                changed |= replace_synthetic_prefix(id);
            }
            if let Some(calls) = value.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls {
                    if let Some(id) = call.get_mut("id") {
                        changed |= replace_synthetic_prefix(id);
                    }
                }
            }
            if let Some(output) = value
                .pointer_mut("/tool_result/output")
                .and_then(Value::as_object_mut)
            {
                changed |= rename_key(output, LEGACY_KEY, KEY);
            }
            changed
        }
        _ => false,
    }
}

fn rewrite_muse_value(value: &mut Value) -> bool {
    match value {
        Value::String(text) => rewrite_muse_tags(text).is_some_and(|updated| {
            *text = updated;
            true
        }),
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= rewrite_muse_value(item);
            }
            changed
        }
        Value::Object(map) => {
            let mut changed = false;
            for item in map.values_mut() {
                changed |= rewrite_muse_value(item);
            }
            changed
        }
        _ => false,
    }
}

fn rewrite_muse_tags(text: &str) -> Option<String> {
    let mut updated = text
        .replace("<baton-continuation/>", "<unihistory-continuation/>")
        .replace("<baton-tool-error/>", "<unihistory-tool-error/>");
    if let Some(rest) = updated.strip_prefix("<baton-compaction-summary>\n")
        && let Some(summary) = rest.strip_suffix("\n</baton-compaction-summary>")
    {
        updated =
            format!("<unihistory-compaction-summary>\n{summary}\n</unihistory-compaction-summary>");
    }
    let mut lines = Vec::new();
    let mut image_changed = false;
    for line in updated.split('\n') {
        if let Some(rest) = line.strip_prefix("<baton-image sha256=\"")
            && let Some((blob, suffix)) = rest.split_at_checked(64)
            && blob
                .chars()
                .all(|char| char.is_ascii_digit() || ('a'..='f').contains(&char))
            && let Some(mime) = suffix
                .strip_prefix("\" mime=\"")
                .and_then(|s| s.strip_suffix("\"/>"))
            && !mime.is_empty()
            && !mime.contains('"')
        {
            lines.push(format!(
                "<unihistory-image sha256=\"{blob}\" mime=\"{mime}\"/>"
            ));
            image_changed = true;
        } else {
            lines.push(line.to_owned());
        }
    }
    if image_changed {
        updated = lines.join("\n");
    }
    (updated != text).then_some(updated)
}

fn update_vibe_fingerprint(meta_path: &Path, last_message: &Value) -> Result<()> {
    let raw = fs::read(meta_path).with_context(|| format!("reading {}", meta_path.display()))?;
    let mut meta: Value =
        serde_json::from_slice(&raw).with_context(|| format!("parsing {}", meta_path.display()))?;
    meta["last_message_fingerprint"] = Value::String(vibe::fingerprint(last_message));
    files::replace_preserving_mode(meta_path, &serde_json::to_vec_pretty(&meta)?)
}

fn refresh_group_cursors(
    history: &UniHistory,
    agent: Agent,
    path: &Path,
    stamp: Stamp,
    native_ids: &[String],
) -> Result<()> {
    let Ok(adapter) = registry::adapter(agent) else {
        return Ok(());
    };
    let blobs = history.store.blobs();
    for native_id in native_ids {
        let native = NativeSession {
            id: native_id.clone(),
            path: path.to_path_buf(),
            stamp,
            title: None,
        };
        if let Ok(read) = adapter.read(&native, None, &blobs) {
            history.refresh_cursor(agent, native_id, path, stamp, &read.progress)?;
        }
    }
    Ok(())
}

fn rename_key(map: &mut Map<String, Value>, old: &str, new: &str) -> bool {
    if map.contains_key(new) {
        return false;
    }
    if let Some(value) = map.remove(old) {
        map.insert(new.to_owned(), value);
        return true;
    }
    false
}

fn replace_synthetic_prefix(value: &mut Value) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    let Some(rest) = text.strip_prefix(LEGACY_SYNTHETIC_PREFIX) else {
        return false;
    };
    *value = Value::String(format!("{SYNTHETIC_PREFIX}{rest}"));
    true
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn zcode_migration_rewrites_legacy_markers_and_keeps_session_timestamp() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../tests/fixtures/zcode-db.sql"))
            .unwrap();
        connection
            .execute(
                "INSERT INTO session (id, project_id, slug, directory, title, version, time_created, time_updated)
                 VALUES ('ses_1', 'proj', 'slug', '/work', 'title', '1', 100, 200)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message (id, session_id, time_created, time_updated, data)
                 VALUES ('msg_1', 'ses_1', 100, 100, '{}')",
                [],
            )
            .unwrap();
        let legacy_part = json!({
            "type": "tool",
            "callID": "baton-synthetic-abc",
            "state": {
                "status": "error",
                "metadata": {
                    "baton": {
                        "synthetic": true,
                        "call_id": "orig_call",
                        "images": ["data:image/png;base64,AA=="]
                    }
                }
            }
        });
        connection
            .execute(
                "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data)
                 VALUES ('part_1', 'msg_1', 'ses_1', 100, 100, ?1)",
                [serde_json::to_string(&legacy_part).unwrap()],
            )
            .unwrap();

        assert!(migrate_part_session(&mut connection, "ses_1").unwrap());
        assert!(!migrate_part_session(&mut connection, "ses_1").unwrap());

        let updated_raw: String = connection
            .query_row("SELECT data FROM part WHERE id = 'part_1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let updated: Value = serde_json::from_str(&updated_raw).unwrap();
        assert_eq!(updated["callID"], "unihistory-synthetic-abc");
        assert!(updated["state"]["metadata"].get("baton").is_none());
        assert_eq!(
            updated["state"]["metadata"]["unihistory"]["call_id"],
            "orig_call"
        );
        let time_updated: i64 = connection
            .query_row(
                "SELECT time_updated FROM session WHERE id = 'ses_1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(time_updated, 200);
    }

    #[test]
    fn muse_tag_migration_rewrites_only_legacy_markers() {
        let text = "<baton-compaction-summary>\nkeep baton prose\n</baton-compaction-summary>";
        assert_eq!(
            rewrite_muse_tags(text).as_deref(),
            Some(
                "<unihistory-compaction-summary>\nkeep baton prose\n</unihistory-compaction-summary>"
            )
        );
        let result = "err\n<baton-tool-error/>\n<baton-image sha256=\"6ec9c2b0eb14010746c8bce8939303b382344b296206612eb8a907a37b2b2f37\" mime=\"image/png\"/>";
        assert_eq!(
            rewrite_muse_tags(result).as_deref(),
            Some(
                "err\n<unihistory-tool-error/>\n<unihistory-image sha256=\"6ec9c2b0eb14010746c8bce8939303b382344b296206612eb8a907a37b2b2f37\" mime=\"image/png\"/>"
            )
        );
        assert_eq!(rewrite_muse_tags("ordinary baton text"), None);
    }
}
