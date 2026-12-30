//! Bundles that carry unified sessions to another data directory, device, or person.
//!
//! A bundle is a zstd-compressed tar archive: `manifest.json` first, then `sessions/<id>/meta.json` and `sessions/<id>/events.jsonl`, images under `blobs/<sha256>`, a git bundle of the repository under `workspace/repo.bundle`, Git LFS objects under `lfs/<oid>`, and external agent project memory under `memory/<index>/<path>`. [`pack`] creates a bundle and [`unpack`] merges one through [`UniHistory::merge`].
//!
//! The repository travels as a snapshot of its `HEAD`, index, and every file that is not ignored, on top of commits its upstream remote already has; checked-out submodules travel as their commits, and a directory outside any repository travels as its files. Unpacking rebuilds it in a new directory (as a clone or a worktree of an existing clone) and verifies it against the snapshot before anything changes.
//!
//! An incremental bundle packed on top of an earlier bundle carries only what the earlier bundle lacks and unpacks together with it.

#![forbid(unsafe_code)]

mod archive;
mod digest;
mod manifest;
mod memory;
mod reader;
mod workspace;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{self, Path, PathBuf};

use anyhow::{Context, Result, bail};
use unihistory_core::{
    Body, Event, Image, ImportOutcome, SessionMeta, UniHistory, VerifiedBatch, time,
};

use crate::manifest::{FORMAT_VERSION, MANIFEST, Manifest};
use crate::memory::MemoryEntry;
use crate::workspace::Earlier;

pub(crate) const REPOSITORY: &str = "workspace/repo.bundle";

/// What [`pack`] includes in a bundle besides the sessions.
#[derive(Clone, Debug)]
pub struct Contents {
    /// Whether to snapshot the git repository or directory the sessions ran in.
    pub workspace: bool,
    /// Whether to carry full history instead of only commits the upstream remote lacks.
    pub self_contained: bool,
    /// An earlier complete bundle to pack on top of, leaving out what it already carries.
    pub since: Option<PathBuf>,
}

/// How [`unpack`] restores the repository carried by a bundle.
#[derive(Clone, Copy, Debug, Default)]
pub struct Destination<'a> {
    /// A new directory for the repository, required when restoring a workspace.
    pub into: Option<&'a Path>,
    /// An existing clone to add the workspace to as a new worktree instead of cloning anew.
    pub worktree_of: Option<&'a Path>,
    /// The complete bundle an incremental bundle was packed on top of.
    pub since: Option<&'a Path>,
    /// Whether to merge only the sessions and skip restoring the workspace and memory.
    pub sessions_only: bool,
}

/// Summary of what [`unpack`] merged and restored from a bundle.
#[derive(Clone, Debug)]
pub struct Unpacked {
    /// Each session id from the bundle paired with its merge outcome.
    pub sessions: Vec<(String, ImportOutcome)>,
    /// Where the repository or plain directory was restored, if any.
    pub workspace: Option<PathBuf>,
    /// The path where the workspace was originally packed, if restored.
    pub packed_at: Option<String>,
    /// The branch chosen when an existing clone already had the packed branch.
    pub renamed_branch: Option<String>,
    /// External agent memory directories written during restore.
    pub memory: Vec<PathBuf>,
}

/// Writes `sessions` with their events, images, optional workspace snapshot, and local agent memory into a new bundle at `output`.
///
/// # Errors
///
/// Returns an error if `output` already exists, loading sessions or reading an earlier bundle fails, `contents.since` is itself incremental, the sessions span multiple workspaces or hold unsupported git state, or writing and compressing the archive fails.
pub fn pack(
    unihistory: &UniHistory,
    sessions: &[String],
    output: &Path,
    contents: &Contents,
) -> Result<()> {
    if fs::symlink_metadata(output).is_ok() {
        bail!("{} already exists", output.display());
    }
    let mut seen = HashSet::with_capacity(sessions.len());
    let mut ids = Vec::with_capacity(sessions.len());
    let mut metas = Vec::with_capacity(sessions.len());
    for id in sessions {
        if seen.insert(id.as_str()) {
            ids.push(id.clone());
            metas.push(unihistory.store.record_meta(id)?);
        }
    }

    let scratch = digest::private_tempdir()?;
    let earlier = match &contents.since {
        Some(path) => {
            let earlier = reader::open(
                path,
                &scratch.path().join("earlier"),
                reader::ReadOptions {
                    compute_hash: true,
                    extract_blobs: false,
                    workspace: if contents.workspace {
                        reader::WorkspaceExtract::RepositoryOnly
                    } else {
                        reader::WorkspaceExtract::None
                    },
                    events: reader::EventsMode::IdsOnly,
                },
            )?;
            if earlier.manifest.since.is_some() {
                bail!(
                    "{} is incremental itself, pack on top of a complete bundle",
                    path.display()
                );
            }
            Some(earlier)
        }
        None => None,
    };

    let repository = scratch.path().join("repo.bundle");
    let host = unihistory.host();
    let (workspace, memory_entries, remembered, lfs_objects) = if contents.workspace {
        collect_workspace(
            &metas,
            host,
            contents.self_contained,
            earlier.as_ref(),
            &repository,
            &scratch.path().join("lfs"),
        )?
    } else {
        (None, Vec::new(), Vec::new(), Vec::new())
    };

    let manifest = Manifest {
        version: FORMAT_VERSION,
        created: time::now(),
        sessions: ids,
        since: earlier.as_ref().map(|earlier| earlier.hash.clone()),
        workspace,
        memory: memory_entries,
    };

    let mut writer = archive::Writer::new(output)?;
    let write_ctx = WriteContext {
        store: &unihistory.store,
        session_ids: &manifest.sessions,
        earlier: earlier.as_ref(),
        manifest: &manifest,
        blobs: &unihistory.store.blobs(),
        scratch: scratch.path(),
        repository: &repository,
        lfs_objects: &lfs_objects,
        remembered: &remembered,
    };
    write_archive(&mut writer, &write_ctx)?;
    writer.finish(output)
}

type CollectedWorkspace = (
    Option<workspace::Workspace>,
    Vec<MemoryEntry>,
    Vec<BTreeMap<String, Vec<u8>>>,
    Vec<(String, PathBuf)>,
);

fn collect_workspace(
    metas: &[SessionMeta],
    host: &str,
    self_contained: bool,
    earlier: Option<&reader::Opened>,
    repository: &Path,
    lfs_storage: &Path,
) -> Result<CollectedWorkspace> {
    let mut root: Option<(PathBuf, Option<PathBuf>)> = None;
    let mut directories = BTreeMap::new();
    let mut located_cache: HashMap<&str, (PathBuf, Option<PathBuf>, String)> = HashMap::new();
    let mut seen_memory = HashSet::new();
    let mut memory_entries = Vec::new();
    let mut remembered = Vec::new();

    for meta in metas {
        let cwd = meta.cwd.as_deref().with_context(|| {
            format!(
                "session {} has no project directory, pack it with --sessions-only",
                meta.id
            )
        })?;
        let cwd_path = Path::new(cwd);
        let (here, here_canonical, directory) = if let Some(cached) = located_cache.get(cwd) {
            cached
        } else {
            let (located_root, located_dir) = workspace::locate(cwd_path)?;
            let canonical = fs::canonicalize(&located_root).ok();
            located_cache
                .entry(cwd)
                .or_insert((located_root, canonical, located_dir))
        };
        if let Some((existing, existing_canonical)) = &root {
            let same = existing == here
                || matches!(
                    (existing_canonical, here_canonical),
                    (Some(a), Some(b)) if a == b
                );
            if !same {
                bail!("the sessions ran in different repositories, a bundle carries one");
            }
        } else {
            root = Some((here.clone(), here_canonical.clone()));
        }
        for link in &meta.links {
            if !link.host.is_empty() && link.host != host {
                continue;
            }
            if !seen_memory.insert((link.agent, directory.clone())) {
                continue;
            }
            let Some(dir) = unihistory_adapters::memory_dir(link.agent, cwd_path)? else {
                continue;
            };
            let files = memory::collect(&dir)?;
            if files.is_empty() {
                continue;
            }
            memory_entries.push(MemoryEntry {
                agent: link.agent,
                directory: directory.clone(),
                files: files
                    .iter()
                    .map(|(name, bytes)| (name.clone(), digest::sha256_hex(bytes)))
                    .collect(),
            });
            remembered.push(files);
        }
        directories.insert(meta.id.clone(), directory.clone());
    }

    let Some((root, root_canonical)) = root else {
        return Ok((None, memory_entries, remembered, Vec::new()));
    };
    let earlier_workspace = match earlier {
        Some(earlier) => match &earlier.manifest.workspace {
            Some(workspace)
                if Path::new(&workspace.root) == root
                    || matches!(
                        (&root_canonical, fs::canonicalize(&workspace.root).ok()),
                        (Some(a), Some(b)) if *a == b
                    ) =>
            {
                Some(Earlier {
                    bundle: &earlier.repository,
                    workspace,
                })
            }
            Some(_) => bail!("the earlier bundle carries another workspace"),
            None => None,
        },
        None => None,
    };
    let (mut workspace, lfs_objects) = workspace::capture(
        &root,
        self_contained,
        earlier_workspace.as_ref(),
        repository,
        lfs_storage,
    )?;
    workspace.directories = directories;
    Ok((Some(workspace), memory_entries, remembered, lfs_objects))
}

struct WriteContext<'a> {
    store: &'a unihistory_core::Store,
    session_ids: &'a [String],
    earlier: Option<&'a reader::Opened>,
    manifest: &'a Manifest,
    blobs: &'a unihistory_core::Blobs,
    scratch: &'a Path,
    repository: &'a Path,
    lfs_objects: &'a [(String, PathBuf)],
    remembered: &'a [BTreeMap<String, Vec<u8>>],
}

const fn event_images(event: &Event) -> &[Image] {
    match &event.body {
        Body::User(user) => user.images.as_slice(),
        Body::ToolResult(result) => result.images.as_slice(),
        Body::Assistant(_)
        | Body::ToolCall(_)
        | Body::Compaction(_)
        | Body::Thinking(_)
        | Body::Meta(_) => &[],
    }
}

fn write_archive(writer: &mut archive::Writer, ctx: &WriteContext<'_>) -> Result<()> {
    writer.add(MANIFEST, &serde_json::to_vec_pretty(ctx.manifest)?)?;

    let mut images = BTreeSet::new();
    let staged_events = ctx.scratch.join("events.jsonl");
    for id in ctx.session_ids {
        // Load and stage one session at a time so packing keeps memory bounded by the largest session.
        let session = ctx.store.load(id)?;
        let meta = serde_json::to_vec_pretty(&session.meta)?;
        writer.add(&format!("sessions/{id}/meta.json"), &meta)?;

        let carried = ctx.earlier.and_then(|earlier| earlier.event_ids.get(id));
        let file = File::create(&staged_events)
            .with_context(|| format!("creating {}", staged_events.display()))?;
        let mut out = BufWriter::new(file);
        for event in session.events() {
            if carried.is_some_and(|ids| ids.contains(&event.id)) {
                continue;
            }
            serde_json::to_writer(&mut out, event)?;
            out.write_all(b"\n")?;
            images.extend(event_images(event).iter().map(|image| image.blob.clone()));
        }
        out.flush()?;
        drop(out);
        writer.add_file(&format!("sessions/{id}/events.jsonl"), &staged_events)?;
        drop(fs::remove_file(&staged_events));
    }

    for blob in images {
        if ctx
            .earlier
            .is_none_or(|earlier| !earlier.images.contains_key(&blob))
        {
            writer.add(&format!("blobs/{blob}"), &ctx.blobs.get(&blob)?)?;
        }
    }
    if ctx.manifest.workspace.is_some() {
        writer.add_file(REPOSITORY, ctx.repository)?;
    }
    for (oid, object) in ctx.lfs_objects {
        if ctx
            .earlier
            .is_none_or(|earlier| !earlier.lfs.contains_key(oid))
        {
            writer.add_file(&format!("lfs/{oid}"), object)?;
        }
    }
    for (index, files) in ctx.remembered.iter().enumerate() {
        for (name, bytes) in files {
            writer.add(&format!("memory/{index}/{name}"), bytes)?;
        }
    }
    Ok(())
}

/// Merges the sessions from the bundle at `input` into `unihistory` and restores its workspace as directed by `destination`.
///
/// Nothing in `unihistory` or at `destination.into` is changed until the entire archive reads cleanly, hashes and event ids verify, and the restored workspace matches its snapshot.
///
/// # Errors
///
/// Returns an error if the archive is corrupt or unsupported, `destination.since` does not match the bundle's base hash, any event, image, Git LFS object, or memory file fails verification, the target directory already exists or is missing when required, restoring or verifying the workspace fails, or merging sessions fails.
pub fn unpack(
    unihistory: &mut UniHistory,
    input: &Path,
    destination: &Destination<'_>,
) -> Result<Unpacked> {
    let scratch = digest::private_tempdir()?;
    let (mut opened, mut earlier) = open_with_earlier(
        input,
        destination.since,
        scratch.path(),
        !destination.sessions_only,
    )?;
    let sessions = assemble_sessions(
        &opened.manifest.sessions,
        &mut opened.metas,
        &mut opened.logs,
        earlier.as_mut().map(|earlier| &mut earlier.logs),
    )?;
    // Verify event ids once before mutating or restoring the workspace on disk.
    let mut verified = UniHistory::verify_batch(sessions)?;

    let (image_paths, lfs_objects) =
        collect_payload_paths(&opened.images, &opened.lfs, earlier.as_ref());
    // Resolve every referenced image before restoring the workspace or merging sessions.
    let mut seen_images = HashSet::new();
    let mut needed_images = Vec::new();
    for sha in verified
        .sessions()
        .iter()
        .flat_map(|(_, events)| events.iter())
        .flat_map(event_images)
        .map(|image| image.blob.as_str())
    {
        if seen_images.insert(sha) {
            let Some(path) = image_paths.get(sha) else {
                bail!("the bundle lacks image blob `{sha}`");
            };
            needed_images.push((sha.to_owned(), (*path).to_path_buf()));
        }
    }
    let restored = prepare_workspace(
        &opened.manifest,
        &opened.repository,
        earlier.as_ref(),
        &lfs_objects,
        &mut opened.remembered,
        &mut verified,
        destination,
    )?;

    let outcomes = unihistory.merge_verified(verified, restored.is_some())?;
    let blobs = unihistory.store.blobs();
    for (sha, path) in needed_images {
        blobs.put_file(&path, &sha)?;
    }

    let mut written = Vec::new();
    let mut renamed_branch = None;
    let workspace = match restored {
        Some((staged, target, installs, renamed)) => {
            workspace::place(staged, &target)?;
            written = memory::install(installs)?;
            renamed_branch = renamed;
            Some(target)
        }
        None => None,
    };
    let packed_at = workspace
        .as_ref()
        .and_then(|_| opened.manifest.workspace.map(|workspace| workspace.root));

    Ok(Unpacked {
        sessions: opened.manifest.sessions.into_iter().zip(outcomes).collect(),
        workspace,
        packed_at,
        renamed_branch,
        memory: written,
    })
}

fn open_with_earlier(
    input: &Path,
    since: Option<&Path>,
    scratch: &Path,
    extract_workspace: bool,
) -> Result<(reader::Opened, Option<reader::Opened>)> {
    let workspace = if extract_workspace {
        reader::WorkspaceExtract::All
    } else {
        reader::WorkspaceExtract::None
    };
    let opened = reader::open(
        input,
        &scratch.join("current"),
        reader::ReadOptions {
            compute_hash: false,
            extract_blobs: true,
            workspace,
            events: reader::EventsMode::Full,
        },
    )?;
    let earlier = match (&opened.manifest.since, since) {
        (Some(hash), Some(path)) => {
            let earlier = reader::open(
                path,
                &scratch.join("earlier"),
                reader::ReadOptions {
                    compute_hash: true,
                    extract_blobs: true,
                    workspace,
                    events: reader::EventsMode::Full,
                },
            )?;
            if earlier.hash != *hash {
                bail!(
                    "{} is not the bundle {} was packed on top of",
                    path.display(),
                    input.display()
                );
            }
            Some(earlier)
        }
        (Some(_), None) => bail!(
            "{} only carries what an earlier bundle lacks, give that one with --since",
            input.display()
        ),
        (None, Some(_)) => bail!("{} is not incremental", input.display()),
        (None, None) => None,
    };
    Ok((opened, earlier))
}

fn assemble_sessions(
    session_ids: &[String],
    metas: &mut HashMap<String, SessionMeta>,
    logs: &mut HashMap<String, Vec<Event>>,
    mut earlier_logs: Option<&mut HashMap<String, Vec<Event>>>,
) -> Result<Vec<(SessionMeta, Vec<Event>)>> {
    let mut sessions = Vec::with_capacity(session_ids.len());
    for id in session_ids {
        let (Some(meta), Some(mut events)) = (metas.remove(id), logs.remove(id)) else {
            bail!("the bundle lacks session {id}");
        };
        if let Some(mut carried) = earlier_logs
            .as_deref_mut()
            .and_then(|earlier| earlier.remove(id))
        {
            carried.extend(events);
            events = carried;
        }
        sessions.push((meta, events));
    }
    Ok(sessions)
}

fn collect_payload_paths<'a>(
    images: &'a BTreeMap<String, Option<PathBuf>>,
    lfs: &'a BTreeMap<String, Option<PathBuf>>,
    earlier: Option<&'a reader::Opened>,
) -> (BTreeMap<&'a str, &'a Path>, BTreeMap<String, PathBuf>) {
    let mut image_paths: BTreeMap<&str, &Path> = BTreeMap::new();
    let mut lfs_objects: BTreeMap<String, PathBuf> = BTreeMap::new();
    if let Some(earlier) = earlier {
        for (sha, path) in &earlier.images {
            if let Some(path) = path {
                image_paths.insert(sha.as_str(), path.as_path());
            }
        }
        for (oid, path) in &earlier.lfs {
            if let Some(path) = path {
                lfs_objects.insert(oid.clone(), path.clone());
            }
        }
    }
    for (sha, path) in images {
        if let Some(path) = path {
            image_paths.insert(sha.as_str(), path.as_path());
        }
    }
    for (oid, path) in lfs {
        if let Some(path) = path {
            lfs_objects.insert(oid.clone(), path.clone());
        }
    }
    (image_paths, lfs_objects)
}

type RestoredWorkspace = (
    workspace::Staged,
    PathBuf,
    Vec<memory::PlannedInstall>,
    Option<String>,
);

fn prepare_workspace(
    manifest: &Manifest,
    repository: &Path,
    earlier: Option<&reader::Opened>,
    lfs_objects: &BTreeMap<String, PathBuf>,
    remembered: &mut HashMap<(usize, String), Vec<u8>>,
    verified: &mut VerifiedBatch,
    destination: &Destination<'_>,
) -> Result<Option<RestoredWorkspace>> {
    let Some(workspace) = &manifest.workspace else {
        if (destination.into.is_some() || destination.worktree_of.is_some())
            && !destination.sessions_only
        {
            bail!("the bundle carries no workspace");
        }
        return Ok(None);
    };
    if destination.sessions_only {
        return Ok(None);
    }
    let into = destination.into.with_context(|| {
        format!(
            "the workspace was packed at {}, choose a new directory for it with --into or merge only the sessions with --sessions-only",
            workspace.root
        )
    })?;
    let target = settle(into)?;
    if fs::symlink_metadata(&target).is_ok() {
        bail!(
            "{} already exists, choose a new directory with --into",
            target.display()
        );
    }
    let installs = memory::plan_installs(&target, &manifest.memory, remembered)?;
    let earlier_repository = earlier
        .filter(|earlier| earlier.manifest.workspace.is_some())
        .map(|earlier| earlier.repository.as_path());
    let staged = workspace::restore(
        workspace,
        repository,
        earlier_repository,
        lfs_objects,
        &target,
        destination.worktree_of,
    )?;
    let staged_root = fs::canonicalize(staged.path())
        .with_context(|| format!("resolving {}", staged.path().display()))?;
    let project_root = (!workspace.plain)
        .then(|| unihistory_core::project::identify(&staged_root))
        .flatten();
    for index in 0..verified.sessions().len() {
        let id = verified.sessions()[index].0.id.clone();
        let directory = workspace
            .directories
            .get(&id)
            .with_context(|| format!("the bundle lacks the directory of session {id}"))?;
        let staged_dir = digest::safe_join(&staged_root, directory)?;
        ensure_within_root(&staged_root, &staged_dir, directory)?;
        let moved = digest::safe_join(&target, directory)?;
        let old = join_packed_root(&workspace.root, directory);
        let moved_from = (Path::new(&old) != moved).then_some(old);
        let cwd = Some(moved.to_string_lossy().into_owned());
        let project = project_root
            .as_ref()
            .map(|project| {
                let mut relocated = project.clone();
                relocated.path.clone_from(directory);
                relocated
            })
            .or_else(|| verified.sessions()[index].0.project.clone());
        verified.set_location(index, cwd, moved_from, project)?;
    }
    let renamed = workspace::renamed_branch(&staged, workspace);
    Ok(Some((staged, target, installs, renamed)))
}

fn ensure_within_root(root: &Path, candidate: &Path, label: &str) -> Result<()> {
    for ancestor in candidate.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let resolved = fs::canonicalize(ancestor)
                    .with_context(|| format!("resolving {}", ancestor.display()))?;
                if !resolved.starts_with(root) {
                    bail!("session directory `{label}` escapes the restored workspace");
                }
                return Ok(());
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("checking {}", ancestor.display()));
            }
        }
    }
    Ok(())
}

// Agents record their directory with symbolic links resolved on Unix, so match that naming here.
fn settle(target: &Path) -> Result<PathBuf> {
    let target = path::absolute(target)?;
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        bail!("{} cannot hold a workspace", target.display());
    };
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    if cfg!(windows) {
        return Ok(target);
    }
    Ok(fs::canonicalize(parent)?.join(name))
}

fn join_packed_root(root: &str, directory: &str) -> String {
    if directory.is_empty() {
        return root.to_owned();
    }
    let trimmed = root.trim_end_matches(['/', '\\']);
    if root.contains('\\') && !root.contains('/') {
        format!("{trimmed}\\{}", directory.replace('/', "\\"))
    } else {
        format!("{trimmed}/{directory}")
    }
}

#[cfg(test)]
mod tests {
    use super::join_packed_root;

    #[test]
    fn joins_packed_root_preserving_separator_style() {
        assert_eq!(join_packed_root("/work/repo", ""), "/work/repo");
        assert_eq!(join_packed_root("/work/repo", "sub/a"), "/work/repo/sub/a");
        assert_eq!(join_packed_root("/", "sub"), "/sub");
        assert_eq!(
            join_packed_root(r"C:\Users\demo\repo", "sub/a"),
            r"C:\Users\demo\repo\sub\a"
        );
        assert_eq!(join_packed_root(r"C:\", "sub"), r"C:\sub");
        assert_eq!(join_packed_root(r"C:\repo\", ""), r"C:\repo\");
    }
}
