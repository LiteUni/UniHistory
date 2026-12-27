use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::str;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempPath};
use unihistory_core::{NativeSession, Stamp};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::{markdown, parser};

const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 50_000;
const MAX_METADATA_PROBE_BYTES: u64 = 256 * 1024;
const EOCD_SEARCH_BYTES: u64 = 22 + 65_535;

#[derive(Debug)]
pub(super) enum Target {
    ZipArchive(PathBuf),
    SingleMarkdown(PathBuf),
    Directory(PathBuf),
}

#[derive(Clone, Debug)]
struct IndexedEntry {
    entry_name: String,
    raw_name: Box<[u8]>,
    entry_bytes: u64,
    native: NativeSession,
    created_sort: String,
}

#[derive(Debug)]
struct StagedEntry {
    temp: TempPath,
    dos_time: zip::DateTime,
}

#[derive(Debug)]
struct ArchiveState {
    // Active deduplicated session index keyed by `native_id`.
    entries: BTreeMap<String, IndexedEntry>,
    // Raw byte names of every entry currently present in the on-disk ZIP archive.
    existing_raw_names: HashSet<Box<[u8]>>,
    // Every decoded entry name reserved in the archive (existing plus staged minus removed).
    used_names: HashSet<String>,
    // Next candidate suffix per lowercase base stem to avoid quadratic retries on collisions.
    next_suffix_by_stem: HashMap<String, u64>,
    // New entries staged as temp files for streaming into the archive on `flush`.
    staged: BTreeMap<String, StagedEntry>,
    // Existing on-disk raw entry names marked for omission on the next `flush`.
    removed_raw: HashSet<Box<[u8]>>,
    // Total uncompressed bytes across active deduplicated Markdown entries.
    markdown_bytes: u64,
    changed: bool,
    stamp: Option<Stamp>,
}

impl ArchiveState {
    fn effective_entry_count(&self) -> usize {
        self.existing_raw_names
            .len()
            .saturating_add(self.staged.len())
            .saturating_sub(self.removed_raw.len())
    }
}

/// An `AfterChat` `.zip` archive indexed in memory with staged writes and removals until `flush`.
#[derive(Debug)]
pub(super) struct Archive {
    path: PathBuf,
    // Lock order invariant: acquire `state` before `reader` whenever both are needed.
    state: Mutex<ArchiveState>,
    reader: Mutex<Option<ZipArchive<File>>>,
}

impl Archive {
    pub(super) fn open(path: PathBuf) -> Result<Self> {
        let stamp = Stamp::of(&path)?;
        let mut zip = open_zip(&path)?;

        let mut existing_raw_names = HashSet::new();
        let mut used_names = HashSet::new();
        let mut markdown_candidates = Vec::new();
        for index in 0..zip.len() {
            let entry = zip.by_index_raw(index)?;
            let raw_name: Box<[u8]> = entry.name_raw().to_vec().into_boxed_slice();
            let name = entry.name()?.into_owned();
            let is_dir = entry.is_dir();
            existing_raw_names.insert(raw_name.clone());
            used_names.insert(name.clone());
            if !is_dir
                && markdown::has_markdown_extension(&name)
                && !markdown::is_export_failures_name(&name)
            {
                markdown_candidates.push((name, raw_name, index));
            }
        }
        markdown_candidates.sort_by(|left, right| left.0.cmp(&right.0));

        let mut entries: BTreeMap<String, IndexedEntry> = BTreeMap::new();
        let mut total_bytes = 0_u64;
        for (name, raw_name, index) in markdown_candidates {
            let entry = zip
                .by_index(index)
                .with_context(|| format!("opening {name} in {}", path.display()))?;
            let remaining = MAX_ARCHIVE_BYTES.saturating_sub(total_bytes);
            let limit = MAX_ENTRY_BYTES.min(remaining);
            let bytes = read_bounded(entry, limit, &name, &path)?;
            let entry_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            total_bytes = total_bytes.saturating_add(entry_bytes);
            let Ok(text) = str::from_utf8(&bytes) else {
                continue;
            };
            if !parser::has_conversation_section(text) {
                continue;
            }
            let (meta, native_id) = parser::parse_meta_only(text, &name, &bytes);
            let created_sort = meta.created.unwrap_or_default();
            let candidate = IndexedEntry {
                native: NativeSession {
                    id: native_id,
                    path: path.clone(),
                    stamp: entry_stamp(&bytes),
                    title: meta.title,
                },
                entry_name: name,
                raw_name,
                entry_bytes,
                created_sort,
            };
            insert_deduped(&mut entries, candidate);
        }

        Ok(Self {
            path,
            state: Mutex::new(ArchiveState {
                entries,
                existing_raw_names,
                used_names,
                next_suffix_by_stem: HashMap::new(),
                staged: BTreeMap::new(),
                removed_raw: HashSet::new(),
                markdown_bytes: total_bytes,
                changed: false,
                stamp: Some(stamp),
            }),
            reader: Mutex::new(Some(zip)),
        })
    }

    pub(super) fn create(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(ArchiveState {
                entries: BTreeMap::new(),
                existing_raw_names: HashSet::new(),
                used_names: HashSet::new(),
                next_suffix_by_stem: HashMap::new(),
                staged: BTreeMap::new(),
                removed_raw: HashSet::new(),
                markdown_bytes: 0,
                changed: false,
                stamp: None,
            }),
            reader: Mutex::new(None),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn is_stale(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.changed {
            return false;
        }
        state.stamp.map_or_else(
            || self.path.exists(),
            |opened| Stamp::of(&self.path).ok() != Some(opened),
        )
    }

    pub(super) fn sessions(&self) -> Vec<NativeSession> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .entries
            .values()
            .map(|entry| entry.native.clone())
            .collect()
    }

    pub(super) fn read_session(&self, native_id: &str) -> Result<Option<(String, Vec<u8>)>> {
        enum SourceLocation {
            Staged(String, Vec<u8>),
            Archived(String, Box<[u8]>),
        }

        let location = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(entry) = state.entries.get(native_id) else {
                return Ok(None);
            };
            if let Some(staged) = state.staged.get(&entry.entry_name) {
                let bytes = fs::read(&staged.temp)
                    .with_context(|| format!("reading staged {}", entry.entry_name))?;
                SourceLocation::Staged(entry.entry_name.clone(), bytes)
            } else {
                SourceLocation::Archived(entry.entry_name.clone(), entry.raw_name.clone())
            }
        };

        match location {
            SourceLocation::Staged(name, bytes) => Ok(Some((name, bytes))),
            SourceLocation::Archived(entry_name, raw_name) => {
                let mut reader = self.reader.lock().unwrap_or_else(PoisonError::into_inner);
                if reader.is_none() {
                    *reader = Some(open_zip(&self.path)?);
                }
                let zip = reader.as_mut().expect("reader was just initialized");
                let entry = zip
                    .get_by_raw_name(&raw_name)
                    .with_context(|| format!("opening {entry_name} in {}", self.path.display()))?;
                let bytes = read_bounded(entry, MAX_ENTRY_BYTES, &entry_name, &self.path)?;
                drop(reader);
                Ok(Some((entry_name, bytes)))
            }
        }
    }

    pub(super) fn stage_write(
        &self,
        native_id: String,
        base_stem: &str,
        created: &str,
        bytes: &[u8],
    ) -> Result<NativeSession> {
        let entry_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        ensure!(
            entry_bytes <= MAX_ENTRY_BYTES,
            "entry for session {native_id} exceeds the {MAX_ENTRY_BYTES} byte limit"
        );
        let mut temp = NamedTempFile::new()?;
        temp.write_all(bytes)?;
        let temp = temp.into_temp_path();

        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        ensure!(
            !state.entries.contains_key(&native_id),
            "AfterChat archive {} already contains session {native_id}",
            self.path.display()
        );
        ensure!(
            state.effective_entry_count() < MAX_ARCHIVE_ENTRIES,
            "AfterChat archive {} would exceed the {MAX_ARCHIVE_ENTRIES} entry limit",
            self.path.display()
        );
        ensure!(
            state.markdown_bytes.saturating_add(entry_bytes) <= MAX_ARCHIVE_BYTES,
            "AfterChat archive {} would exceed the {MAX_ARCHIVE_BYTES} byte Markdown limit",
            self.path.display()
        );
        let ArchiveState {
            entries,
            used_names,
            next_suffix_by_stem,
            staged,
            markdown_bytes,
            changed,
            ..
        } = &mut *state;
        let entry_name = pick_unique_name(base_stem, next_suffix_by_stem, |name| {
            used_names.contains(name)
        });
        let raw_name: Box<[u8]> = entry_name.as_bytes().into();
        let native = NativeSession {
            id: native_id.clone(),
            path: self.path.clone(),
            stamp: entry_stamp(bytes),
            title: None,
        };
        used_names.insert(entry_name.clone());
        staged.insert(
            entry_name.clone(),
            StagedEntry {
                temp,
                dos_time: markdown::zip_dos_time(created),
            },
        );
        entries.insert(
            native_id,
            IndexedEntry {
                entry_name,
                raw_name,
                entry_bytes,
                native: native.clone(),
                created_sort: created.to_owned(),
            },
        );
        *markdown_bytes = markdown_bytes.saturating_add(entry_bytes);
        *changed = true;
        drop(state);
        Ok(native)
    }

    pub(super) fn stage_remove(&self, native_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(removed) = state.entries.remove(native_id) else {
            return;
        };
        state.markdown_bytes = state.markdown_bytes.saturating_sub(removed.entry_bytes);
        state.staged.remove(&removed.entry_name);
        state.used_names.remove(&removed.entry_name);
        if state.existing_raw_names.contains(&removed.raw_name) {
            state.removed_raw.insert(removed.raw_name);
        }
        state.changed = !state.staged.is_empty() || !state.removed_raw.is_empty();
    }

    pub(super) fn flush(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !state.changed || (state.staged.is_empty() && state.removed_raw.is_empty()) {
            state.changed = false;
            return Ok(());
        }
        // Release any cached read handle before replacing the archive path, which Windows requires.
        *self.reader.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let parent = self
            .path
            .parent()
            .expect("AfterChat archive paths have a parent directory");
        let temp = NamedTempFile::new_in(parent)?;
        let mut writer = ZipWriter::new(temp.as_file());
        if state.stamp.is_some() {
            // Closed before persisting over the archive path, which Windows requires.
            let mut archive = open_zip(&self.path)?;
            for index in 0..archive.len() {
                let entry = archive.by_index_raw(index)?;
                let skip = state.removed_raw.contains(entry.name_raw())
                    || entry
                        .name()
                        .is_ok_and(|name| state.staged.contains_key(&*name));
                if !skip {
                    writer.raw_copy_file(entry)?;
                }
            }
        }
        for (name, staged) in &state.staged {
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .last_modified_time(staged.dos_time);
            writer.start_file(name, options)?;
            io::copy(&mut File::open(&staged.temp)?, &mut writer)?;
        }
        writer.finish()?;
        let packed = Stamp::of(temp.path())?;
        match state.stamp {
            Some(opened) => {
                let current = Stamp::of(&self.path)?;
                if current != opened {
                    bail!(
                        "{} changed after unihistory read it; run unihistory again to update the archive as it is now",
                        self.path.display()
                    );
                }
                temp.persist(&self.path)
                    .map_err(|error| error.error)
                    .with_context(|| format!("replacing {}", self.path.display()))?;
            }
            None => {
                temp.persist_noclobber(&self.path)
                    .map_err(|error| error.error)
                    .with_context(|| format!("creating {}", self.path.display()))?;
            }
        }
        let ArchiveState {
            existing_raw_names,
            staged,
            removed_raw,
            changed,
            stamp,
            ..
        } = &mut *state;
        for raw_name in removed_raw.drain() {
            existing_raw_names.remove(&raw_name);
        }
        for name in staged.keys() {
            existing_raw_names.insert(name.as_bytes().into());
        }
        staged.clear();
        *changed = false;
        *stamp = Some(packed);
        drop(state);
        Ok(())
    }
}

pub(super) fn classify(path: &Path, create: bool) -> Result<Target> {
    match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.is_dir() {
                let canonical = fs::canonicalize(path)
                    .with_context(|| format!("resolving directory {}", path.display()))?;
                return Ok(Target::Directory(canonical));
            }
            if metadata.is_file() {
                let canonical = fs::canonicalize(path)
                    .with_context(|| format!("resolving {}", path.display()))?;
                if has_zip_magic(&canonical)? || markdown::has_zip_extension(&canonical) {
                    return Ok(Target::ZipArchive(canonical));
                }
                if markdown::has_markdown_extension(canonical.as_os_str()) {
                    return Ok(Target::SingleMarkdown(canonical));
                }
                bail!(
                    "{} is not an AfterChat Markdown file, directory, or ZIP archive",
                    path.display()
                );
            }
            bail!("{} is not a regular file or directory", path.display());
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if markdown::has_zip_extension(path) {
                let resolved = resolve_new_file(path, create, "ZIP archive")?;
                return Ok(Target::ZipArchive(resolved));
            }
            if markdown::has_markdown_extension(path.as_os_str()) {
                let resolved = resolve_new_file(path, create, "Markdown file")?;
                return Ok(Target::SingleMarkdown(resolved));
            }
            Ok(Target::Directory(path.to_path_buf()))
        }
        Err(error) => {
            Err(error).with_context(|| format!("inspecting AfterChat target {}", path.display()))
        }
    }
}

pub(super) fn resolve_zip_path(path: &Path, create: bool) -> Result<(PathBuf, bool)> {
    match fs::canonicalize(path) {
        Ok(canonical) => {
            ensure!(
                canonical.is_file(),
                "{} is not a ZIP archive",
                path.display()
            );
            Ok((canonical, true))
        }
        Err(error) if error.kind() == ErrorKind::NotFound && create => {
            Ok((resolve_new_file(path, true, "ZIP archive")?, false))
        }
        Err(error) => {
            Err(error).with_context(|| format!("resolving AfterChat archive {}", path.display()))
        }
    }
}

fn resolve_new_file(path: &Path, create: bool, label: &str) -> Result<PathBuf> {
    if !create {
        bail!("AfterChat {label} {} does not exist", path.display());
    }
    let name = path
        .file_name()
        .with_context(|| format!("the AfterChat {label} needs a file name"))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let folder = fs::canonicalize(parent).with_context(|| {
        format!(
            "the AfterChat {label} directory {} must exist",
            parent.display()
        )
    })?;
    ensure!(folder.is_dir(), "{} is not a directory", parent.display());
    Ok(folder.join(name))
}

fn has_zip_magic(path: &Path) -> Result<bool> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut magic = [0_u8; 4];
    let read = file
        .read(&mut magic)
        .with_context(|| format!("reading header of {}", path.display()))?;
    Ok(read == 4 && matches!(&magic, b"PK\x03\x04" | b"PK\x05\x06"))
}

fn open_zip(path: &Path) -> Result<ZipArchive<File>> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    check_classic_eocd(&mut file, path)?;
    file.rewind()
        .with_context(|| format!("rewinding {}", path.display()))?;
    let mut zip = ZipArchive::new(file).with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        zip.len() <= MAX_ARCHIVE_ENTRIES,
        "archive {} has {} entries, exceeding the {MAX_ARCHIVE_ENTRIES} entry limit",
        path.display(),
        zip.len()
    );
    ensure!(
        !zip.has_duplicate_names(),
        "archive {} contains duplicate entry names",
        path.display()
    );
    ensure!(
        !zip.has_overlapping_entries()
            .with_context(|| format!("checking entries in {}", path.display()))?,
        "archive {} contains overlapping entries",
        path.display()
    );
    Ok(zip)
}

fn check_classic_eocd(file: &mut File, path: &Path) -> Result<()> {
    let len = file
        .metadata()
        .with_context(|| format!("inspecting {}", path.display()))?
        .len();
    let tail_len = len.min(EOCD_SEARCH_BYTES);
    file.seek(SeekFrom::Start(len - tail_len))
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
    if entries != u16::MAX {
        ensure!(
            usize::from(entries) <= MAX_ARCHIVE_ENTRIES,
            "archive {} declares {entries} entries, exceeding the {MAX_ARCHIVE_ENTRIES} entry limit",
            path.display()
        );
    }
    if cd_size != u32::MAX {
        ensure!(
            u64::from(cd_size) <= MAX_CENTRAL_DIR_BYTES,
            "archive {} central directory is {cd_size} bytes, exceeding the {MAX_CENTRAL_DIR_BYTES} byte limit",
            path.display()
        );
    }
    Ok(())
}

pub(super) fn read_markdown_file(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let len = file
        .metadata()
        .with_context(|| format!("inspecting {}", path.display()))?
        .len();
    ensure!(
        len <= MAX_ENTRY_BYTES,
        "{} is {len} bytes, exceeding the {MAX_ENTRY_BYTES} byte Markdown limit",
        path.display()
    );
    let mut bytes = Vec::new();
    file.take(MAX_ENTRY_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= MAX_ENTRY_BYTES,
        "{} exceeds the {MAX_ENTRY_BYTES} byte Markdown limit",
        path.display()
    );
    Ok(bytes)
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
        "entry {entry_name} in {} exceeds the decompression size limit ({max_bytes} bytes)",
        archive_path.display()
    );
    Ok(bytes)
}

fn entry_stamp(bytes: &[u8]) -> Stamp {
    let digest = Sha256::digest(bytes);
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    Stamp {
        size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        mtime: i64::from_le_bytes(head),
    }
}

fn insert_deduped(entries: &mut BTreeMap<String, IndexedEntry>, candidate: IndexedEntry) {
    let key = candidate.native.id.clone();
    let replace = entries.get(&key).is_none_or(|existing| {
        (
            candidate.native.stamp.size,
            candidate.created_sort.as_str(),
            candidate.entry_name.as_str(),
        ) > (
            existing.native.stamp.size,
            existing.created_sort.as_str(),
            existing.entry_name.as_str(),
        )
    });
    if replace {
        entries.insert(key, candidate);
    }
}

fn pick_unique_name(
    base_stem: &str,
    next_suffix_by_stem: &mut HashMap<String, u64>,
    exists: impl Fn(&str) -> bool,
) -> String {
    let stem_key = base_stem.to_lowercase();
    let mut suffix = next_suffix_by_stem.get(&stem_key).copied().unwrap_or(1);
    loop {
        let candidate = if suffix == 1 {
            format!("{base_stem}.md")
        } else {
            format!("{base_stem}-{suffix}.md")
        };
        if !exists(&candidate) {
            next_suffix_by_stem.insert(stem_key, suffix + 1);
            return candidate;
        }
        suffix += 1;
    }
}

pub(super) fn walk_markdown_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry.with_context(|| format!("reading entry in {}", dir.display()))?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let file_type = entry
                .file_type()
                .with_context(|| format!("inspecting {}", entry.path().display()))?;
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file()
                && markdown::has_markdown_extension(&name)
                && !name_str.eq_ignore_ascii_case("export-failures.md")
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn discover_directory(dir: &Path) -> Result<Vec<NativeSession>> {
    let mut entries: BTreeMap<String, IndexedEntry> = BTreeMap::new();
    for path in walk_markdown_files(dir)? {
        let canonical =
            fs::canonicalize(&path).with_context(|| format!("resolving {}", path.display()))?;
        let bytes = read_markdown_file(&canonical)?;
        let Ok(text) = str::from_utf8(&bytes) else {
            continue;
        };
        if !parser::has_metadata_and_conversation(text) {
            continue;
        }
        let filename = canonical
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let (meta, native_id) = parser::parse_meta_only(text, filename, &bytes);
        let candidate = IndexedEntry {
            entry_name: canonical.to_string_lossy().into_owned(),
            raw_name: Box::new([]),
            entry_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            created_sort: meta.created.unwrap_or_default(),
            native: NativeSession {
                id: native_id,
                stamp: Stamp::of(&canonical)?,
                path: canonical,
                title: meta.title,
            },
        };
        insert_deduped(&mut entries, candidate);
    }
    Ok(entries.into_values().map(|entry| entry.native).collect())
}

pub(super) fn write_single_markdown(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .expect("AfterChat Markdown paths have a parent directory");
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.persist_noclobber(path)
        .map_err(|error| error.error)
        .with_context(|| format!("creating {}", path.display()))?;
    Ok(())
}

pub(super) fn write_dir_markdown(
    dir: &Path,
    native_id: &str,
    base_stem: &str,
    bytes: &[u8],
    next_suffix: &mut u64,
    encountered_ids: &mut HashSet<String>,
) -> Result<PathBuf> {
    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;

    let mut suffix = (*next_suffix).max(1);
    loop {
        let name = if suffix == 1 {
            format!("{base_stem}.md")
        } else {
            format!("{base_stem}-{suffix}.md")
        };
        let target = dir.join(&name);
        match temp.persist_noclobber(&target) {
            Ok(_) => {
                *next_suffix = suffix + 1;
                return Ok(target);
            }
            Err(persist_error) if persist_error.error.kind() == ErrorKind::AlreadyExists => {
                if let Some(existing_id) = existing_native_id(&target) {
                    if existing_id == native_id {
                        bail!(
                            "AfterChat directory {} already contains session {native_id}",
                            dir.display()
                        );
                    }
                    encountered_ids.insert(existing_id);
                }
                temp = persist_error.file;
                suffix += 1;
            }
            Err(persist_error) => {
                return Err(persist_error.error)
                    .with_context(|| format!("creating {}", target.display()));
            }
        }
    }
}

fn existing_native_id(path: &Path) -> Option<String> {
    // Skip symlinks, FIFOs, and other special files so collision checks cannot block or escape.
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_METADATA_PROBE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = str::from_utf8(&bytes).ok()?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    Some(parser::parse_meta_only(text, filename, &bytes).1)
}
