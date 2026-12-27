use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use unihistory_core::{Event, SessionMeta};

use crate::manifest::{FORMAT_VERSION, MANIFEST, Manifest};
use crate::{REPOSITORY, archive, digest};

const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EVENTS_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TOTAL_EVENTS_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_MEMORY_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_MEMORY_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct EventId {
    id: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceExtract {
    None,
    RepositoryOnly,
    All,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventsMode {
    Full,
    IdsOnly,
}

#[derive(Clone, Copy)]
pub(crate) struct ReadOptions {
    pub(crate) compute_hash: bool,
    pub(crate) extract_blobs: bool,
    pub(crate) workspace: WorkspaceExtract,
    pub(crate) events: EventsMode,
}

/// Parsed manifest and session metadata paired with optional on-disk paths for extracted payloads.
#[derive(Debug)]
pub(crate) struct Opened {
    pub(crate) manifest: Manifest,
    /// SHA-256 of the bundle file when `ReadOptions::compute_hash` was requested.
    pub(crate) hash: String,
    pub(crate) metas: HashMap<String, SessionMeta>,
    pub(crate) logs: HashMap<String, Vec<Event>>,
    pub(crate) event_ids: HashMap<String, HashSet<String>>,
    pub(crate) images: BTreeMap<String, Option<PathBuf>>,
    pub(crate) remembered: HashMap<(usize, String), Vec<u8>>,
    pub(crate) lfs: BTreeMap<String, Option<PathBuf>>,
    pub(crate) repository: PathBuf,
}

/// Reads and verifies the bundle at `input`, streaming selected payloads into `scratch`.
pub(crate) fn open(input: &Path, scratch: &Path, options: ReadOptions) -> Result<Opened> {
    digest::create_private_dir_all(scratch)?;
    let repository = scratch.join("repo.bundle");
    let blobs_dir = scratch.join("blobs");
    let lfs_dir = scratch.join("lfs");

    let mut manifest: Option<Manifest> = None;
    let mut session_ids = HashSet::new();
    let mut has_repository = false;
    let mut images = BTreeMap::new();
    let mut metas = HashMap::new();
    let mut logs = HashMap::new();
    let mut event_ids = HashMap::new();
    let mut events_bytes_total = 0_u64;
    let mut remembered = HashMap::new();
    let mut memory_bytes_total = 0_u64;
    let mut lfs = BTreeMap::new();

    let hash = archive::read(input, options.compute_hash, |name, member| {
        if name == MANIFEST {
            if manifest.is_some() {
                bail!("duplicate {MANIFEST}");
            }
            manifest = Some(read_manifest(member, &mut session_ids)?);
            return Ok(());
        }
        let Some(current) = &manifest else {
            bail!("a bundle starts with {MANIFEST}");
        };
        if name == REPOSITORY {
            if current.workspace.is_none() {
                bail!("bundle carries {REPOSITORY} without a workspace manifest");
            }
            if has_repository {
                bail!("duplicate {REPOSITORY}");
            }
            if options.workspace != WorkspaceExtract::None {
                let mut out = digest::create_private_file(&repository)?;
                io::copy(member, &mut out)?;
            }
            has_repository = true;
            return Ok(());
        }
        if let Some(sha) = name.strip_prefix("blobs/") {
            let stored = read_content_addressed(
                member,
                sha,
                "blob",
                &images,
                options.extract_blobs.then(|| blobs_dir.join(sha)),
            )?;
            images.insert(sha.to_owned(), stored);
            return Ok(());
        }
        if let Some(oid) = name.strip_prefix("lfs/") {
            let stored = read_content_addressed(
                member,
                oid,
                "Git LFS object",
                &lfs,
                (options.workspace == WorkspaceExtract::All).then(|| lfs_dir.join(oid)),
            )?;
            lfs.insert(oid.to_owned(), stored);
            return Ok(());
        }
        if let Some(rest) = name.strip_prefix("sessions/") {
            let mut session_state = SessionReadState {
                session_ids: &session_ids,
                metas: &mut metas,
                logs: &mut logs,
                event_ids: &mut event_ids,
                events_bytes_total: &mut events_bytes_total,
                events: options.events,
            };
            return read_session(rest, member, &mut session_state);
        }
        if let Some(rest) = name.strip_prefix("memory/") {
            return read_memory(
                rest,
                member,
                current,
                &mut remembered,
                &mut memory_bytes_total,
            );
        }

        bail!("bundles hold no such member");
    })
    .with_context(|| format!("reading bundle {}", input.display()))?;

    let manifest = manifest.with_context(|| format!("{} is an empty bundle", input.display()))?;
    if manifest.workspace.is_some() && !has_repository {
        bail!("the bundle lacks {REPOSITORY}");
    }
    Ok(Opened {
        manifest,
        hash,
        metas,
        logs,
        event_ids,
        images,
        remembered,
        lfs,
        repository,
    })
}

fn read_manifest(member: &mut dyn Read, session_ids: &mut HashSet<String>) -> Result<Manifest> {
    let bytes = digest::read_bounded(member, MAX_MANIFEST_BYTES, MANIFEST)?;
    let read: Manifest = serde_json::from_slice(&bytes)?;
    if read.version != FORMAT_VERSION {
        bail!("bundle format {} is not supported", read.version);
    }
    for id in &read.sessions {
        if !session_ids.insert(id.clone()) {
            bail!("duplicate session `{id}` in {MANIFEST}");
        }
    }
    Ok(read)
}

fn read_content_addressed(
    member: &mut dyn Read,
    id: &str,
    label: &str,
    existing: &BTreeMap<String, Option<PathBuf>>,
    dest: Option<PathBuf>,
) -> Result<Option<PathBuf>> {
    if !digest::is_sha256_hex(id) {
        bail!("invalid {label} id `{id}`");
    }
    if existing.contains_key(id) {
        bail!("duplicate {label} `{id}`");
    }
    if let Some(path) = dest {
        digest::write_verified_stream(member, &path, id)?;
        Ok(Some(path))
    } else {
        digest::verify_stream(member, id)?;
        Ok(None)
    }
}

struct SessionReadState<'a> {
    session_ids: &'a HashSet<String>,
    metas: &'a mut HashMap<String, SessionMeta>,
    logs: &'a mut HashMap<String, Vec<Event>>,
    event_ids: &'a mut HashMap<String, HashSet<String>>,
    events_bytes_total: &'a mut u64,
    events: EventsMode,
}

fn read_session(rest: &str, member: &mut dyn Read, state: &mut SessionReadState<'_>) -> Result<()> {
    let (id, file) = rest
        .split_once('/')
        .with_context(|| format!("invalid session member `sessions/{rest}`"))?;
    if id.is_empty() || !state.session_ids.contains(id) {
        bail!("unexpected session `{id}`");
    }
    match file {
        "meta.json" => {
            let bytes = digest::read_bounded(member, MAX_MANIFEST_BYTES, file)?;
            let meta: SessionMeta = serde_json::from_slice(&bytes)?;
            if meta.id != id {
                bail!("session metadata id `{}` does not match `{id}`", meta.id);
            }
            match state.metas.entry(id.to_owned()) {
                Entry::Vacant(slot) => {
                    slot.insert(meta);
                }
                Entry::Occupied(_) => bail!("duplicate metadata for session `{id}`"),
            }
        }
        "events.jsonl" => read_events(id, member, state)?,
        _ => bail!("bundles hold no such member"),
    }
    Ok(())
}

fn read_events(id: &str, member: &mut dyn Read, state: &mut SessionReadState<'_>) -> Result<()> {
    let ids_only = state.events == EventsMode::IdsOnly;
    let duplicate = if ids_only {
        state.event_ids.contains_key(id)
    } else {
        state.logs.contains_key(id)
    };
    if duplicate {
        bail!("duplicate events log for session `{id}`");
    }
    let mut reader = BufReader::new(member);
    let mut line = Vec::new();
    let mut session_bytes = 0_u64;
    let mut events = Vec::new();
    let mut ids = HashSet::new();
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take(MAX_EVENTS_BYTES.saturating_sub(session_bytes) + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let read_u64 = u64::try_from(read).unwrap_or(u64::MAX);
        session_bytes = session_bytes
            .checked_add(read_u64)
            .context("events log size overflow")?;
        if session_bytes > MAX_EVENTS_BYTES {
            bail!("`events.jsonl` exceeds maximum allowed size ({MAX_EVENTS_BYTES} bytes)");
        }
        let total = state
            .events_bytes_total
            .checked_add(read_u64)
            .context("bundle events size overflow")?;
        if total > MAX_TOTAL_EVENTS_BYTES {
            bail!(
                "bundle events exceed maximum allowed total size ({MAX_TOTAL_EVENTS_BYTES} bytes)"
            );
        }
        *state.events_bytes_total = total;
        if !line.ends_with(b"\n") {
            bail!("truncated events log for session `{id}`");
        }
        let payload = &line[..line.len() - 1];
        if payload.is_empty() {
            continue;
        }
        if ids_only {
            let parsed: EventId = serde_json::from_slice(payload)?;
            ids.insert(parsed.id);
        } else {
            events.push(serde_json::from_slice(payload)?);
        }
    }
    if ids_only {
        state.event_ids.insert(id.to_owned(), ids);
    } else {
        state.logs.insert(id.to_owned(), events);
    }
    Ok(())
}

fn read_memory(
    rest: &str,
    member: &mut dyn Read,
    manifest: &Manifest,
    remembered: &mut HashMap<(usize, String), Vec<u8>>,
    total_bytes: &mut u64,
) -> Result<()> {
    let (index_text, relative) = rest
        .split_once('/')
        .with_context(|| format!("invalid memory member `memory/{rest}`"))?;
    if relative.is_empty() {
        bail!("invalid memory member `memory/{rest}`");
    }
    let index: usize = index_text
        .parse()
        .with_context(|| format!("invalid memory index `{index_text}`"))?;
    let entry = manifest
        .memory
        .get(index)
        .with_context(|| format!("unexpected memory index {index}"))?;
    let expected = entry
        .files
        .get(relative)
        .with_context(|| format!("unexpected memory file `{relative}`"))?;
    let bytes = digest::read_bounded(member, MAX_MEMORY_FILE_BYTES, relative)?;
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let Some(updated) = total_bytes.checked_add(size) else {
        bail!("bundle memory files exceed size limit");
    };
    if updated > MAX_TOTAL_MEMORY_BYTES {
        bail!(
            "bundle memory files exceed maximum allowed total size ({MAX_TOTAL_MEMORY_BYTES} bytes)"
        );
    }
    *total_bytes = updated;
    if digest::sha256_hex(&bytes) != *expected {
        bail!("memory file `{relative}` does not match its hash");
    }
    match remembered.entry((index, relative.to_owned())) {
        Entry::Vacant(slot) => {
            slot.insert(bytes);
        }
        Entry::Occupied(_) => bail!("duplicate memory file `{relative}`"),
    }
    Ok(())
}
