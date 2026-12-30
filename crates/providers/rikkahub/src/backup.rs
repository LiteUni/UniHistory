use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde_json::{Map, Value};
use unihistory_adapter_support::sqlite;
use unihistory_core::{Blobs, Stamp};
use uuid::Uuid;
use zip::result::ZipResult;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::writer::Upload;

const DATABASE: &str = "rikka_hub.db";
const GROK_WEB_BACKEND: &str = "prod-grok-backend.json";
// Older app versions packed the write-ahead log beside the database.
const WAL: &str = "rikka_hub-wal";
const SHM: &str = "rikka_hub-shm";
const SETTINGS: &str = "settings.json";
// The built-in assistant, which the app adds back to settings that lack it.
const DEFAULT_ASSISTANT: &str = "0950e2dc-9bd5-4801-afa3-aa887aa36b4e";
const SCHEMA: &str = include_str!("schema.sql");
// The schema version SCHEMA creates, the only one whose rows unihistory knows.
const SCHEMA_VERSION: i64 = 32;

const MAX_ARCHIVE_ENTRIES: usize = 50_000;
const MAX_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;
const EOCD_SEARCH_BYTES: u64 = 22 + 65_535;
const ZIP64_LOCATOR_LEN: usize = 20;
const ZIP64_EOCD_MIN_LEN: usize = 56;

/// What kind of archive a `.zip` file appears to be based on its central directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZipKind {
    /// A `RikkaHub` backup containing `rikka_hub.db`, or an incomplete backup containing `settings.json`.
    Rikkahub,
    /// A Grok official data export containing `prod-grok-backend.json`.
    GrokWeb,
    /// An `AfterChat`-style archive containing Markdown files, or an empty archive.
    Markdown,
    /// A `.zip` archive matching none of the supported archive formats.
    Other,
}

pub(super) fn classify_zip(path: &Path) -> Result<ZipKind> {
    let archive = open_checked_zip(path)?;
    if archive.index_for_name(DATABASE).is_some() {
        return Ok(ZipKind::Rikkahub);
    }
    let mut has_markdown = false;
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name()?;
        if name.split('/').rfind(|segment| !segment.is_empty()) == Some(GROK_WEB_BACKEND) {
            return Ok(ZipKind::GrokWeb);
        }
        if Path::new(&*name).extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
        }) {
            has_markdown = true;
        }
    }
    if has_markdown {
        return Ok(ZipKind::Markdown);
    }
    if archive.index_for_name(SETTINGS).is_some() {
        return Ok(ZipKind::Rikkahub);
    }
    if archive.is_empty() {
        return Ok(ZipKind::Markdown);
    }
    Ok(ZipKind::Other)
}

fn open_checked_zip(path: &Path) -> Result<ZipArchive<File>> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    check_zip_limits(&mut file, path)?;
    file.rewind()
        .with_context(|| format!("rewinding {}", path.display()))?;
    let archive = ZipArchive::new(file).with_context(|| format!("reading {}", path.display()))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!(
            "archive {} has {} entries, exceeding the {MAX_ARCHIVE_ENTRIES} entry limit",
            path.display(),
            archive.len()
        );
    }
    Ok(archive)
}

fn check_zip_limits(file: &mut File, path: &Path) -> Result<()> {
    let len = file
        .metadata()
        .with_context(|| format!("inspecting {}", path.display()))?
        .len();
    let tail_len = len.min(EOCD_SEARCH_BYTES);
    let tail_start = len - tail_len;
    file.seek(SeekFrom::Start(tail_start))
        .with_context(|| format!("seeking {}", path.display()))?;
    let mut tail = Vec::with_capacity(usize::try_from(tail_len).unwrap_or(0));
    Read::by_ref(file)
        .take(tail_len)
        .read_to_end(&mut tail)
        .with_context(|| format!("reading footer of {}", path.display()))?;
    let Some(pos) = tail
        .windows(4)
        .rposition(|window| window == b"PK\x05\x06")
        .filter(|&pos| pos + 22 <= tail.len())
    else {
        return Ok(());
    };
    let entries = u16::from_le_bytes([tail[pos + 10], tail[pos + 11]]);
    let cd_size = u32::from_le_bytes([
        tail[pos + 12],
        tail[pos + 13],
        tail[pos + 14],
        tail[pos + 15],
    ]);
    if entries != u16::MAX && usize::from(entries) > MAX_ARCHIVE_ENTRIES {
        bail!(
            "archive {} declares {entries} entries, exceeding the {MAX_ARCHIVE_ENTRIES} entry limit",
            path.display()
        );
    }
    if cd_size != u32::MAX && u64::from(cd_size) > MAX_CENTRAL_DIR_BYTES {
        bail!(
            "archive {} central directory is {cd_size} bytes, exceeding the {MAX_CENTRAL_DIR_BYTES} byte limit",
            path.display()
        );
    }
    if entries == u16::MAX || cd_size == u32::MAX {
        let Some(locator_pos) = pos.checked_sub(ZIP64_LOCATOR_LEN) else {
            bail!(
                "archive {} uses ZIP64 sentinel counts without a ZIP64 locator",
                path.display()
            );
        };
        let locator = &tail[locator_pos..pos];
        if &locator[0..4] != b"PK\x06\x07" {
            bail!(
                "archive {} uses ZIP64 sentinel counts without a valid ZIP64 locator",
                path.display()
            );
        }
        let eocd64_offset = u64::from_le_bytes([
            locator[8],
            locator[9],
            locator[10],
            locator[11],
            locator[12],
            locator[13],
            locator[14],
            locator[15],
        ]);
        file.seek(SeekFrom::Start(eocd64_offset))
            .with_context(|| format!("seeking ZIP64 footer of {}", path.display()))?;
        let mut eocd64 = [0_u8; ZIP64_EOCD_MIN_LEN];
        file.read_exact(&mut eocd64)
            .with_context(|| format!("reading ZIP64 footer of {}", path.display()))?;
        if &eocd64[0..4] != b"PK\x06\x06" {
            bail!(
                "archive {} has an invalid ZIP64 end-of-central-directory record",
                path.display()
            );
        }
        let entries64 = u64::from_le_bytes([
            eocd64[32], eocd64[33], eocd64[34], eocd64[35], eocd64[36], eocd64[37], eocd64[38],
            eocd64[39],
        ]);
        let cd_size64 = u64::from_le_bytes([
            eocd64[40], eocd64[41], eocd64[42], eocd64[43], eocd64[44], eocd64[45], eocd64[46],
            eocd64[47],
        ]);
        if entries64 > MAX_ARCHIVE_ENTRIES as u64 {
            bail!(
                "archive {} declares {entries64} entries, exceeding the {MAX_ARCHIVE_ENTRIES} entry limit",
                path.display()
            );
        }
        if cd_size64 > MAX_CENTRAL_DIR_BYTES {
            bail!(
                "archive {} central directory is {cd_size64} bytes, exceeding the {MAX_CENTRAL_DIR_BYTES} byte limit",
                path.display()
            );
        }
    }
    Ok(())
}

// A backup unpacked into a temporary directory, whose database writes edit in place until `pack` puts it back.
#[derive(Debug)]
pub(super) struct Unpacked {
    path: PathBuf,
    dir: tempfile::TempDir,
    // The assistant the app had selected, which lists the conversations written into the backup.
    assistant: String,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    // The entries the backup holds once packed.
    entries: HashSet<String>,
    // Uploads added since the last pack.
    added: Vec<String>,
    // Entries of the backup file that packing leaves out.
    removed: HashSet<String>,
    changed: bool,
    // The backup file as it was unpacked or last packed, or none while it does not exist yet.
    stamp: Option<Stamp>,
}

impl Unpacked {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let stamp = Stamp::of(path)?;
        let mut archive = open_checked_zip(path)?;
        let Some(database) = archive.index_for_name(DATABASE) else {
            bail!(
                "{} holds no {DATABASE}; include the database when exporting the backup from RikkaHub",
                path.display()
            );
        };
        let dir = tempfile::tempdir()?;
        let db = dir.path().join(DATABASE);
        io::copy(&mut archive.by_index(database)?, &mut File::create(&db)?)?;
        if let Some(wal) = archive.index_for_name(WAL) {
            io::copy(
                &mut archive.by_index(wal)?,
                &mut File::create(dir.path().join(format!("{DATABASE}-wal")))?,
            )?;
        }
        let connection = sqlite::open_read_write(&db)?;
        // Writes then land in the database file itself, so packing that file alone keeps them.
        connection.pragma_update_and_check(None, "journal_mode", "DELETE", |_| Ok(()))?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version < SCHEMA_VERSION {
            bail!(
                "{} holds a RikkaHub database of schema version {version}, while unihistory needs version {SCHEMA_VERSION} or newer",
                path.display()
            );
        }
        let assistant = match archive.index_for_name(SETTINGS) {
            Some(index) => {
                let settings: Map<String, Value> =
                    serde_json::from_reader(archive.by_index(index)?)
                        .with_context(|| format!("reading {SETTINGS} in {}", path.display()))?;
                match settings.get("assistantId") {
                    None => DEFAULT_ASSISTANT.to_owned(),
                    Some(Value::String(id)) if Uuid::parse_str(id).is_ok() => id.clone(),
                    Some(other) => bail!(
                        "{SETTINGS} in {} selects the assistant {other}, which is no assistant id",
                        path.display()
                    ),
                }
            }
            None => DEFAULT_ASSISTANT.to_owned(),
        };
        let entries: HashSet<String> = archive
            .file_names()
            .map(|name| name.map(Cow::into_owned))
            .collect::<ZipResult<_>>()?;

        Ok(Self::staged(path, dir, assistant, entries, Some(stamp)))
    }

    // A new backup holding only what is written into it, without settings, so restoring it keeps the app's own.
    pub(super) fn create(path: &Path) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        sqlite::open_or_create(&dir.path().join(DATABASE))?.execute_batch(SCHEMA)?;

        Ok(Self::staged(
            path,
            dir,
            DEFAULT_ASSISTANT.to_owned(),
            HashSet::new(),
            None,
        ))
    }

    fn staged(
        path: &Path,
        dir: tempfile::TempDir,
        assistant: String,
        entries: HashSet<String>,
        stamp: Option<Stamp>,
    ) -> Self {
        Self {
            path: path.to_path_buf(),
            dir,
            assistant,
            state: Mutex::new(State {
                entries,
                added: Vec::new(),
                removed: HashSet::new(),
                changed: false,
                stamp,
            }),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn database(&self) -> PathBuf {
        self.dir.path().join(DATABASE)
    }

    pub(super) fn assistant(&self) -> &str {
        &self.assistant
    }

    // The bytes of the attachment `upload/<name>`, as added by this process or else packed in the backup.
    // Reusing `archive` avoids reopening the zip and reparsing its central directory per attachment.
    pub(super) fn upload(
        &self,
        name: &str,
        archive: &mut Option<ZipArchive<File>>,
    ) -> Result<Option<Vec<u8>>> {
        let staged = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .added
            .iter()
            .any(|added| added == name);
        if staged {
            return Ok(Some(fs::read(self.dir.path().join("upload").join(name))?));
        }
        let archive = if let Some(archive) = archive {
            archive
        } else {
            let file = File::open(&self.path)
                .with_context(|| format!("opening {}", self.path.display()))?;
            archive.insert(ZipArchive::new(file)?)
        };
        let Some(index) = archive.index_for_name(&format!("upload/{name}")) else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        archive.by_index(index)?.read_to_end(&mut bytes)?;

        Ok(Some(bytes))
    }

    // Writers take turns, as they share the database and what is left to pack; uploads the backup already holds are not added twice.
    pub(super) fn add(
        &self,
        uploads: &[Upload],
        blobs: &Blobs,
        rows: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        fs::create_dir_all(self.dir.path().join("upload"))?;
        let mut added = Vec::new();
        for upload in uploads {
            let entry = format!("upload/{}", upload.name);
            if state.entries.contains(&entry) || added.contains(&upload.name) {
                continue;
            }
            fs::write(self.dir.path().join(&entry), blobs.get(&upload.blob)?)?;
            added.push(upload.name.clone());
        }
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        rows(&transaction)?;
        transaction.commit()?;
        drop(connection);
        for name in added {
            state.entries.insert(format!("upload/{name}"));
            state.added.push(name);
        }
        state.changed = true;
        drop(state);

        Ok(())
    }

    // Deletes a conversation the way the app does, then the uploads it referred to that no conversation left refers to; the other entries are not unihistory's to judge.
    pub(super) fn remove(&self, conversation: &str) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let unused = {
            let mut connection = self.connection()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut referred = HashSet::new();
            {
                let mut statement = transaction
                    .prepare("SELECT messages FROM message_node WHERE conversation_id = ?1")?;
                for messages in
                    statement.query_map([conversation], |row| row.get::<_, String>(0))?
                {
                    let messages: Value = serde_json::from_str(&messages?)?;
                    for message in messages.as_array().into_iter().flatten() {
                        uploads(&message["parts"], &mut referred);
                    }
                }
            }
            // Favorites keep no key to their conversation, so the app deletes those of its nodes along with it.
            // Use literal prefix matching so `%` or `_` in a conversation id cannot match unrelated favorites.
            let favorite_prefix = format!("node:{conversation}:");
            transaction.execute(
                "DELETE FROM favorites WHERE substr(ref_key, 1, length(?1)) = ?1",
                [favorite_prefix],
            )?;
            transaction.execute(
                "DELETE FROM ConversationEntity WHERE id = ?1",
                [conversation],
            )?;
            // Scan remaining message rows once rather than once per referenced upload.
            let mut candidates: Vec<(String, String)> = referred
                .into_iter()
                .map(|name| {
                    let quoted = serde_json::to_string(&format!("/files/upload/{name}"))?;
                    Ok((name, quoted[1..].to_owned()))
                })
                .collect::<Result<_>>()?;
            if !candidates.is_empty() {
                let mut statement = transaction.prepare("SELECT messages FROM message_node")?;
                let mut rows = statement.query([])?;
                while !candidates.is_empty()
                    && let Some(row) = rows.next()?
                {
                    let messages: String = row.get(0)?;
                    candidates.retain(|(_, needle)| !messages.contains(needle.as_str()));
                }
            }
            let mut unused = Vec::with_capacity(candidates.len());
            for (name, _) in candidates {
                transaction.execute(
                    "DELETE FROM managed_files WHERE relative_path = ?1",
                    [format!("upload/{name}")],
                )?;
                unused.push(name);
            }
            transaction.commit()?;
            unused
        };
        for name in unused {
            let entry = format!("upload/{name}");
            state.added.retain(|added| *added != name);
            if state.entries.remove(&entry) {
                state.removed.insert(entry);
            }
        }
        state.changed = true;
        drop(state);

        Ok(())
    }

    // Deleting a conversation then deletes its rows in the other tables, as the app's schema declares.
    fn connection(&self) -> Result<Connection> {
        let connection = sqlite::open_read_write(&self.database())?;
        connection.pragma_update(None, "foreign_keys", true)?;

        Ok(connection)
    }

    // Replaces the backup with one holding the edited database and the added uploads, unless someone else replaced or created it since unihistory read it.
    pub(super) fn pack(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.changed {
            return Ok(());
        }
        let folder = self.path.parent().expect("backup paths are resolved files");
        let target = tempfile::NamedTempFile::new_in(folder)?;
        let mut writer = ZipWriter::new(target.as_file());
        if state.stamp.is_some() {
            // Closed again before the backup is replaced, which Windows needs.
            let mut archive = ZipArchive::new(File::open(&self.path)?)?;
            for index in 0..archive.len() {
                let entry = archive.by_index_raw(index)?;
                let replaced = {
                    let name = entry.name()?;
                    matches!(&*name, DATABASE | WAL | SHM) || state.removed.contains(&*name)
                };
                if !replaced {
                    writer.raw_copy_file(entry)?;
                }
            }
        }
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer.start_file(DATABASE, options)?;
        io::copy(&mut File::open(self.database())?, &mut writer)?;
        for name in &state.added {
            let entry = format!("upload/{name}");
            writer.start_file(&entry, options)?;
            io::copy(&mut File::open(self.dir.path().join(&entry))?, &mut writer)?;
        }
        writer.finish()?;
        let packed = Stamp::of(target.path())?;
        match state.stamp {
            Some(read) => {
                let current = Stamp::of(&self.path)?;
                if current != read {
                    bail!(
                        "{} changed after unihistory read it; run unihistory again to add to the backup as it is now",
                        self.path.display()
                    );
                }
                target
                    .persist(&self.path)
                    .with_context(|| format!("replacing {}", self.path.display()))?;
            }
            // A backup created meanwhile is kept, as persisting refuses to replace one.
            None => {
                target
                    .persist_noclobber(&self.path)
                    .with_context(|| format!("creating {}", self.path.display()))?;
            }
        }
        state.added.clear();
        state.removed.clear();
        state.changed = false;
        state.stamp = Some(packed);
        drop(state);

        Ok(())
    }
}

// The upload a URL points to, in the app's private upload folder on the phone.
pub(super) fn upload_name(url: &str) -> Option<&str> {
    url.strip_prefix("file://")
        .and_then(|path| path.rsplit_once("/files/upload/"))
        .map(|(_, name)| name)
        .filter(|name| {
            !name.is_empty() && !matches!(*name, "." | "..") && !name.contains(['/', '\\'])
        })
}

// The uploads parts refer to, including those inside tool results, the way the app collects the files of a conversation.
fn uploads(parts: &Value, names: &mut HashSet<String>) {
    for part in parts.as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("image" | "document" | "video" | "audio") => {
                names.extend(
                    part["url"]
                        .as_str()
                        .and_then(upload_name)
                        .map(str::to_owned),
                );
            }
            Some("tool") => uploads(&part["output"], names),
            _ => {}
        }
    }
}
