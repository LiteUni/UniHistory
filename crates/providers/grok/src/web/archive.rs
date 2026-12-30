use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::str;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use unihistory_adapter_support::{files, identifiers, json};
use unihistory_core::{NativeSession, Stamp, time};
use zip::ZipArchive;

pub(super) const BACKEND_JSON: &str = "prod-grok-backend.json";
const ASSET_SERVER_DIR: &str = "prod-mc-asset-server";
const MAX_ARCHIVE_ENTRIES: usize = 50_000;
const MAX_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;
const MAX_BACKEND_JSON_BYTES: u64 = 512 * 1024 * 1024;
const MAX_JSON_PROBE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ASSET_BYTES: u64 = 64 * 1024 * 1024;
const MAX_POOLED_ZIP_READERS: usize = 8;
const MAX_NATIVE_ID_BYTES: usize = 512;
const EOCD_SEARCH_BYTES: u64 = 22 + 65_535;
const ZIP64_LOCATOR_LEN: usize = 20;
const ZIP64_EOCD_MIN_LEN: usize = 56;

#[derive(Debug)]
pub(super) struct ExportConversation {
    pub(super) native: NativeSession,
    pub(super) raw: Value,
    pub(super) created: Option<String>,
    pub(super) title: Option<String>,
    modify_time: Option<String>,
}

#[derive(Debug)]
pub(super) enum AssetIndex {
    Zip {
        archive_path: PathBuf,
        entries: HashMap<String, usize>,
        pool: Mutex<Vec<ZipArchive<File>>>,
    },
    Directory {
        asset_root: PathBuf,
        attachment_stamps: Vec<(String, Option<Stamp>)>,
    },
}

#[derive(Debug)]
pub(super) struct LoadedExport {
    pub(super) source_path: PathBuf,
    pub(super) source_stamp: Stamp,
    pub(super) conversations: HashMap<String, ExportConversation>,
    pub(super) order: Vec<String>,
    pub(super) assets: AssetIndex,
}

impl LoadedExport {
    pub(super) fn is_stale(&self) -> bool {
        if Stamp::of(&self.source_path).ok() != Some(self.source_stamp) {
            return true;
        }
        if let AssetIndex::Directory {
            asset_root,
            attachment_stamps,
        } = &self.assets
        {
            return attachment_stamps.iter().any(|(asset_id, expected)| {
                directory_asset_stamp(asset_root, asset_id).ok().flatten() != *expected
            });
        }
        false
    }

    pub(super) fn sessions(&self) -> Vec<NativeSession> {
        self.order
            .iter()
            .filter_map(|id| self.conversations.get(id).map(|entry| entry.native.clone()))
            .collect()
    }
}

pub(super) struct AssetReader<'a> {
    index: &'a AssetIndex,
    zip: Option<ZipArchive<File>>,
}

impl<'a> AssetReader<'a> {
    pub(super) const fn new(index: &'a AssetIndex) -> Self {
        Self { index, zip: None }
    }

    pub(super) fn read(&mut self, asset_id: &str) -> Result<Option<Vec<u8>>> {
        if !files::is_uuid(asset_id) {
            return Ok(None);
        }
        let lower = asset_id.to_ascii_lowercase();
        match self.index {
            AssetIndex::Zip {
                archive_path,
                entries,
                pool,
            } => {
                let Some(&entry_index) = entries.get(&lower) else {
                    return Ok(None);
                };
                if self.zip.is_none() {
                    let pooled = pool.lock().unwrap_or_else(PoisonError::into_inner).pop();
                    self.zip = Some(match pooled {
                        Some(archive) => archive,
                        None => open_checked_zip(archive_path)?,
                    });
                }
                let archive = self.zip.as_mut().expect("zip archive was checked out");
                let entry = archive.by_index(entry_index).with_context(|| {
                    format!("opening asset {asset_id} in {}", archive_path.display())
                })?;
                if entry.size() > MAX_ASSET_BYTES {
                    return Ok(None);
                }
                read_bounded_skip(entry, MAX_ASSET_BYTES)
            }
            AssetIndex::Directory { asset_root, .. } => {
                let Some(candidate) = resolve_directory_asset(asset_root, asset_id)? else {
                    return Ok(None);
                };
                let file = File::open(&candidate)
                    .with_context(|| format!("opening asset {}", candidate.display()))?;
                read_bounded_skip(file, MAX_ASSET_BYTES)
            }
        }
    }
}

impl Drop for AssetReader<'_> {
    fn drop(&mut self) {
        if let (Some(archive), AssetIndex::Zip { pool, .. }) = (self.zip.take(), self.index) {
            let mut pool = pool.lock().unwrap_or_else(PoisonError::into_inner);
            if pool.len() < MAX_POOLED_ZIP_READERS {
                pool.push(archive);
            }
        }
    }
}

/// Returns whether `path` points to an official Grok web data export (`.zip`, directory, or `.json`).
///
/// # Errors
///
/// Returns an error if inspecting `path` or reading its metadata fails.
pub fn is_web_export_target(path: &Path) -> Result<bool> {
    let metadata = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if metadata.is_dir() {
        return has_web_export_in_dir(path);
    }
    if !metadata.is_file() {
        return Ok(false);
    }
    if is_zip_file(path)? {
        return Ok(has_web_export_in_zip(path));
    }
    if ext_eq(path, "json") {
        return is_web_export_json(path);
    }
    Ok(false)
}

/// Returns whether `dir` contains `prod-grok-backend.json` in one of the known unpacked export layouts.
///
/// # Errors
///
/// Returns an error if reading candidate directories fails for reasons other than missing entries.
pub fn has_web_export_in_dir(dir: &Path) -> Result<bool> {
    Ok(find_backend_json_in_dir(dir)?.is_some())
}

/// Returns whether `path` is a `prod-grok-backend.json` file or a JSON file shaped like a Grok web export.
///
/// # Errors
///
/// Returns an error if opening or inspecting `path` fails.
pub fn is_web_export_json(path: &Path) -> Result<bool> {
    let metadata = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !metadata.is_file() {
        return Ok(false);
    }
    if file_name_str(path) == Some(BACKEND_JSON) {
        return Ok(true);
    }
    if metadata.len() > MAX_JSON_PROBE_BYTES {
        return Ok(false);
    }
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_JSON_PROBE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_JSON_PROBE_BYTES {
        return Ok(false);
    }
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(false);
    };
    Ok(looks_like_backend_json(&value))
}

pub(super) fn load(target: &Path) -> Result<LoadedExport> {
    let metadata = fs::metadata(target).with_context(|| format!("reading {}", target.display()))?;
    if metadata.is_dir() {
        let backend_path = find_backend_json_in_dir(target)?.with_context(|| {
            format!(
                "no {BACKEND_JSON} found in Grok web export directory {}",
                target.display()
            )
        })?;
        return load_json_file(&backend_path);
    }
    if is_zip_file(target)? {
        return load_zip(target);
    }
    load_json_file(target)
}

fn load_zip(path: &Path) -> Result<LoadedExport> {
    let canonical =
        fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    let source_stamp = Stamp::of(&canonical)?;
    let mut archive = open_checked_zip(&canonical)?;

    let mut backend_candidates: Vec<(usize, String, Vec<String>, usize)> = Vec::new();
    let mut asset_candidates: Vec<(usize, Vec<String>, u64, u32)> = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index_data(index)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name()?.into_owned();
        let parts = normalized_parts(&name);
        if parts.last() == Some(&BACKEND_JSON) {
            let prefix = parts[..parts.len() - 1]
                .iter()
                .map(|&segment| segment.to_owned())
                .collect();
            backend_candidates.push((parts.len(), parts.join("/"), prefix, index));
        } else if parts.len() >= 3
            && parts[parts.len() - 1] == "content"
            && parts[parts.len() - 3] == ASSET_SERVER_DIR
            && files::is_uuid(parts[parts.len() - 2])
        {
            asset_candidates.push((
                index,
                parts.into_iter().map(str::to_owned).collect(),
                entry.size(),
                entry.crc32(),
            ));
        }
    }
    backend_candidates
        .sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let Some((_, backend_name, export_prefix, backend_index)) =
        backend_candidates.into_iter().next()
    else {
        bail!(
            "{} contains no {BACKEND_JSON}; pass an official Grok data export archive",
            canonical.display()
        );
    };

    let mut asset_entries = HashMap::new();
    let mut zip_fingerprints = HashMap::new();
    for (index, parts, size, crc32) in asset_candidates {
        if parts.len() == export_prefix.len() + 3
            && parts[..export_prefix.len()] == export_prefix[..]
        {
            let uuid = parts[export_prefix.len() + 1].to_ascii_lowercase();
            asset_entries.entry(uuid).or_insert(index);
            zip_fingerprints.insert(index, (size, crc32));
        }
    }

    let raw_bytes = {
        let entry = archive
            .by_index(backend_index)
            .with_context(|| format!("opening {backend_name} in {}", canonical.display()))?;
        read_bounded(entry, MAX_BACKEND_JSON_BYTES, &backend_name, &canonical)?
    };
    let root: Value = serde_json::from_slice(&raw_bytes)
        .with_context(|| format!("parsing {backend_name} in {}", canonical.display()))?;
    ensure!(
        root.get("conversations").is_some_and(Value::is_array),
        "{backend_name} in {} has no `conversations` array",
        canonical.display()
    );
    let assets = AssetIndex::Zip {
        archive_path: canonical.clone(),
        entries: asset_entries,
        pool: Mutex::new(vec![archive]),
    };
    build_loaded_export(canonical, source_stamp, root, assets, &zip_fingerprints)
}

fn load_json_file(path: &Path) -> Result<LoadedExport> {
    let canonical =
        fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    let source_stamp = Stamp::of(&canonical)?;
    let file =
        File::open(&canonical).with_context(|| format!("opening {}", canonical.display()))?;
    let bytes = read_bounded(file, MAX_BACKEND_JSON_BYTES, BACKEND_JSON, &canonical)?;
    let root: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {}", canonical.display()))?;
    ensure!(
        looks_like_backend_json(&root),
        "{} is not a Grok web export (`conversations` array missing or invalid)",
        canonical.display()
    );
    let asset_root = canonical.parent().map_or_else(
        || PathBuf::from(ASSET_SERVER_DIR),
        |dir| dir.join(ASSET_SERVER_DIR),
    );
    let assets = AssetIndex::Directory {
        asset_root,
        attachment_stamps: Vec::new(),
    };
    build_loaded_export(canonical, source_stamp, root, assets, &HashMap::new())
}

fn build_loaded_export(
    source_path: PathBuf,
    source_stamp: Stamp,
    mut root: Value,
    mut assets: AssetIndex,
    zip_fingerprints: &HashMap<usize, (u64, u32)>,
) -> Result<LoadedExport> {
    let entries = root
        .get_mut("conversations")
        .and_then(Value::as_array_mut)
        .map_or_default(std::mem::take);

    let mut conversations: HashMap<String, ExportConversation> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut tracked_attachments: HashMap<String, Option<Stamp>> = HashMap::new();
    for entry in entries {
        let Some(conversation) = entry.get("conversation").filter(|value| value.is_object()) else {
            continue;
        };
        let Some(raw_id) = json::string(&conversation["id"]) else {
            continue;
        };
        let id = bound_native_id(raw_id);
        let title = json::string(&conversation["title"]);
        let created = conversation["create_time"]
            .as_str()
            .and_then(time::normalize);
        let modify_time = conversation["modify_time"]
            .as_str()
            .and_then(time::normalize);
        let stamp =
            conversation_stamp(&entry, &assets, zip_fingerprints, &mut tracked_attachments)?;
        let candidate = ExportConversation {
            native: NativeSession {
                id: id.clone(),
                path: source_path.clone(),
                stamp,
                title: title.clone(),
            },
            raw: entry,
            created,
            title,
            modify_time,
        };
        if let Some(existing) = conversations.get(&id) {
            let keep_candidate = match (&existing.modify_time, &candidate.modify_time) {
                (Some(old), Some(new)) => new >= old,
                (Some(_), None) => false,
                (None, _) => true,
            };
            if keep_candidate {
                conversations.insert(id, candidate);
            }
        } else {
            order.push(id.clone());
            conversations.insert(id, candidate);
        }
    }
    if let AssetIndex::Directory {
        attachment_stamps, ..
    } = &mut assets
    {
        let mut collected: Vec<(String, Option<Stamp>)> = tracked_attachments.into_iter().collect();
        collected.sort_by(|left, right| left.0.cmp(&right.0));
        *attachment_stamps = collected;
    }

    Ok(LoadedExport {
        source_path,
        source_stamp,
        conversations,
        order,
        assets,
    })
}

fn bound_native_id(value: String) -> String {
    if value.len() <= MAX_NATIVE_ID_BYTES {
        value
    } else {
        format!(
            "grok-web-{}",
            &identifiers::sha256_hex(value.as_bytes())[..32]
        )
    }
}

fn looks_like_backend_json(value: &Value) -> bool {
    let Some(conversations) = value.get("conversations").and_then(Value::as_array) else {
        return false;
    };
    let Some(first) = conversations.first() else {
        return value.get("media_posts").is_some()
            || value.get("projects").is_some()
            || value.get("tasks").is_some();
    };
    first.get("conversation").is_some_and(Value::is_object)
        && first.get("responses").is_some_and(Value::is_array)
}

fn conversation_stamp(
    entry: &Value,
    assets: &AssetIndex,
    zip_fingerprints: &HashMap<usize, (u64, u32)>,
    tracked_attachments: &mut HashMap<String, Option<Stamp>>,
) -> Result<Stamp> {
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, entry).context("hashing Grok web conversation")?;
    let mut attachments = Vec::new();
    if let Some(responses) = entry.get("responses").and_then(Value::as_array) {
        for wrapped in responses {
            let response = wrapped
                .get("response")
                .filter(|value| value.is_object())
                .unwrap_or(wrapped);
            if let Some(ids) = response.get("file_attachments").and_then(Value::as_array) {
                for id in ids.iter().filter_map(Value::as_str) {
                    if files::is_uuid(id) {
                        attachments.push(id.to_owned());
                    }
                }
            }
        }
    }
    attachments.sort_by_key(|id| id.to_ascii_lowercase());
    attachments.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    for id in attachments {
        let lower = id.to_ascii_lowercase();
        writer.0.update(b"\0asset:");
        writer.0.update(lower.as_bytes());
        match assets {
            AssetIndex::Zip { entries, .. } => {
                if let Some((size, crc32)) = entries
                    .get(&lower)
                    .and_then(|index| zip_fingerprints.get(index).copied())
                {
                    writer.0.update(size.to_le_bytes());
                    writer.0.update(crc32.to_le_bytes());
                }
            }
            AssetIndex::Directory { asset_root, .. } => {
                let stamp = directory_asset_stamp(asset_root, &id)?;
                if let Some(stamp) = stamp {
                    writer.0.update(stamp.size.to_le_bytes());
                    writer.0.update(stamp.mtime.to_le_bytes());
                }
                tracked_attachments.entry(id).or_insert(stamp);
            }
        }
    }
    let digest = writer.0.finalize();
    let mut size_bytes = [0_u8; 8];
    let mut mtime_bytes = [0_u8; 8];
    size_bytes.copy_from_slice(&digest[0..8]);
    mtime_bytes.copy_from_slice(&digest[8..16]);
    Ok(Stamp {
        size: u64::from_le_bytes(size_bytes),
        mtime: i64::from_le_bytes(mtime_bytes),
    })
}

struct HashWriter(Sha256);

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn has_web_export_in_zip(path: &Path) -> bool {
    let Ok(archive) = open_checked_zip(path) else {
        return false;
    };
    for index in 0..archive.len() {
        let Ok(entry) = archive.by_index_data(index) else {
            return false;
        };
        if entry.is_dir() {
            continue;
        }
        let Ok(name) = entry.name() else {
            continue;
        };
        if normalized_parts(&name).last() == Some(&BACKEND_JSON) {
            return true;
        }
    }
    false
}

fn find_backend_json_in_dir(dir: &Path) -> Result<Option<PathBuf>> {
    if let Some(found) = regular_file(dir.join(BACKEND_JSON))? {
        return Ok(Some(found));
    }
    let top_dirs = read_regular_subdirs(dir)?;
    for child in &top_dirs {
        if let Some(found) = regular_file(child.join(BACKEND_JSON))? {
            return Ok(Some(found));
        }
    }
    if let Some(found) = find_under_export_data(dir)? {
        return Ok(Some(found));
    }
    if let Some(found) = find_under_ttl(&dir.join("ttl"))? {
        return Ok(Some(found));
    }
    for child in &top_dirs {
        if let Some(found) = find_under_ttl(&child.join("ttl"))? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn find_under_ttl(ttl_dir: &Path) -> Result<Option<PathBuf>> {
    for window in read_regular_subdirs(ttl_dir)? {
        if let Some(found) = find_under_export_data(&window)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn find_under_export_data(parent: &Path) -> Result<Option<PathBuf>> {
    for export in read_regular_subdirs(&parent.join("export_data"))? {
        if let Some(found) = regular_file(export.join(BACKEND_JSON))? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn regular_file(path: PathBuf) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(Some(path)),
        Ok(_) => Ok(None),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("inspecting {}", path.display())),
    }
}

fn read_regular_subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error).with_context(|| format!("inspecting {}", dir.display())),
    }
    let mut dirs = Vec::new();
    for path in files::read_dir(dir)? {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_dir() => dirs.push(path),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspecting {}", path.display()));
            }
        }
    }
    Ok(dirs)
}

fn normalized_parts(name: &str) -> Vec<&str> {
    name.split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn is_zip_file(path: &Path) -> Result<bool> {
    if ext_eq(path, "zip") {
        return Ok(true);
    }
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut magic = Vec::with_capacity(4);
    file.take(4)
        .read_to_end(&mut magic)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(magic.starts_with(b"PK\x03\x04")
        || magic.starts_with(b"PK\x05\x06")
        || magic.starts_with(b"PK\x07\x08"))
}

fn ext_eq(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

fn file_name_str(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

fn directory_asset_stamp(asset_root: &Path, asset_id: &str) -> Result<Option<Stamp>> {
    let Some(candidate) = resolve_directory_asset(asset_root, asset_id)? else {
        return Ok(None);
    };
    Ok(Some(Stamp::of(&candidate)?))
}

fn resolve_directory_asset(asset_root: &Path, asset_id: &str) -> Result<Option<PathBuf>> {
    let exact = asset_root.join(asset_id).join("content");
    let lower = asset_id.to_ascii_lowercase();
    let candidate = if let Some(found) = regular_file(exact)? {
        found
    } else if asset_id != lower
        && let Some(found) = regular_file(asset_root.join(lower).join("content"))?
    {
        found
    } else {
        return Ok(None);
    };
    let metadata = fs::symlink_metadata(&candidate)
        .with_context(|| format!("inspecting asset {}", candidate.display()))?;
    if metadata.len() > MAX_ASSET_BYTES {
        return Ok(None);
    }
    Ok(Some(candidate))
}

fn read_bounded_skip(reader: impl Read, max_bytes: u64) -> Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn read_bounded(
    reader: impl Read,
    max_bytes: u64,
    entry_name: &str,
    archive_path: &Path,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {entry_name} in {}", archive_path.display()))?;
    ensure!(
        u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= max_bytes,
        "entry {entry_name} in {} exceeds the {max_bytes} byte limit",
        archive_path.display()
    );
    Ok(bytes)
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

/// Detects an image media type from raw file bytes for extensionless Grok export assets.
pub(super) fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if is_bmp(bytes) {
        return Some("image/bmp");
    }
    if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        return Some("image/tiff");
    }
    if bytes.len() >= 6
        && bytes.starts_with(b"\x00\x00\x01\x00")
        && u16::from_le_bytes([bytes[4], bytes[5]]) > 0
    {
        return Some("image/vnd.microsoft.icon");
    }
    if bytes.starts_with(b"\x00\x00\x00\x0cJXL \r\n\x87\n") {
        return Some("image/jxl");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return match &bytes[8..12] {
            b"avif" | b"avis" => Some("image/avif"),
            b"heic" | b"heix" | b"hevc" | b"hevx" => Some("image/heic"),
            b"heif" | b"mif1" | b"msf1" => Some("image/heif"),
            _ => None,
        };
    }
    if is_svg(bytes) {
        return Some("image/svg+xml");
    }
    None
}

fn is_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 18 || !bytes.starts_with(b"BM") || bytes[6..10] != [0, 0, 0, 0] {
        return false;
    }
    let pixel_offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
    let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    pixel_offset >= 14 && matches!(dib_size, 12 | 40 | 52 | 56 | 108 | 124)
}

fn is_svg(bytes: &[u8]) -> bool {
    let prefix_len = bytes.len().min(4096);
    let prefix = match str::from_utf8(&bytes[..prefix_len]) {
        Ok(text) => text,
        Err(error) => match str::from_utf8(&bytes[..error.valid_up_to()]) {
            Ok(text) => text,
            Err(_) => return false,
        },
    };
    let mut rest = prefix
        .strip_prefix('\u{feff}')
        .unwrap_or(prefix)
        .trim_start();
    loop {
        if let Some(after_decl) = rest.strip_prefix("<?xml") {
            let Some(end) = after_decl.find("?>") else {
                return false;
            };
            rest = after_decl[end + 2..].trim_start();
        } else if let Some(after_comment) = rest.strip_prefix("<!--") {
            let Some(end) = after_comment.find("-->") else {
                return false;
            };
            rest = after_comment[end + 3..].trim_start();
        } else {
            break;
        }
    }
    let Some(after_tag) = rest
        .get(..4)
        .filter(|head| head.eq_ignore_ascii_case("<svg"))
        .and_then(|_| rest.get(4..))
    else {
        return false;
    };
    after_tag
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_whitespace() || matches!(ch, '>' | '/'))
}
