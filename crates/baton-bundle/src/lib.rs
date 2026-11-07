//! Bundles that carry unified sessions to another data directory, on another device or to another person.
//!
//! A bundle is a zstd compressed tar archive: `manifest.json` first, then `sessions/<id>/meta.json` and `sessions/<id>/events.jsonl` as the store keeps them, the images the events refer to under `blobs/<sha256>`, a git bundle of the repository the sessions ran in under `workspace/repo.bundle`, and Git LFS objects the receiver may not find on a server under `lfs/<oid>`. [`pack`] writes a bundle and [`unpack`] merges one through [`Baton::merge`].
//!
//! The repository travels as a snapshot of its HEAD, index and every file that is not ignored, on top of the commits its upstream remote already has; checked out submodules travel as their commits, and a directory outside any repository travels as its files. Unpacking rebuilds it in a new directory, as a new clone or as a worktree of an existing one, and checks it against the snapshot before anything else changes. What the agents of the sessions remember about the project outside of it goes along under `memory/`, and is restored only where they remember nothing yet.
//!
//! A bundle packed on top of an earlier one carries only what that one lacks, and unpacks together with it.

mod archive;
mod manifest;
mod memory;
mod workspace;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use baton_core::{Baton, Body, Event, ImportOutcome, SessionMeta, journal, time};

use crate::manifest::{FORMAT_VERSION, MANIFEST, Manifest};
use crate::memory::Memory;
use crate::workspace::Earlier;

const REPOSITORY: &str = "workspace/repo.bundle";

/// What [`pack`] puts into a bundle besides the sessions.
pub struct Contents {
    /// Whether to snapshot the git repository the sessions ran in.
    pub workspace: bool,
    /// Whether the snapshot carries the whole history instead of only what the upstream remote lacks.
    pub self_contained: bool,
    /// An earlier bundle to pack on top of, leaving out what it already carries.
    pub since: Option<PathBuf>,
}

/// How [`unpack`] restores the repository of a bundle.
#[derive(Default)]
pub struct Destination<'a> {
    /// A new directory for the repository, required when the bundle carries one.
    pub into: Option<&'a Path>,
    /// An existing clone to add the repository to as a new worktree, instead of cloning it anew.
    pub worktree_of: Option<&'a Path>,
    /// The bundle an incremental bundle was packed on top of.
    pub since: Option<&'a Path>,
    /// Whether to merge only the sessions.
    pub sessions_only: bool,
}

/// What [`unpack`] did with a bundle.
pub struct Unpacked {
    /// Each session of the bundle, by its id there, and what became of it.
    pub sessions: Vec<(String, ImportOutcome)>,
    /// Where the repository of the sessions was restored.
    pub workspace: Option<PathBuf>,
    /// Where the repository was packed, which the history of the sessions still refers to.
    pub packed_at: Option<String>,
    /// The branch the repository was restored on when an existing clone already had the packed one.
    pub renamed_branch: Option<String>,
    /// The memory directories written for the agents of the sessions.
    pub memory: Vec<PathBuf>,
}

// Everything a bundle holds, with images and Git LFS objects already checked against their names
struct Opened {
    manifest: Manifest,
    // The SHA-256 of the bundle file, which an incremental bundle names
    hash: String,
    metas: HashMap<String, SessionMeta>,
    logs: HashMap<String, Vec<Event>>,
    images: BTreeMap<String, Vec<u8>>,
    remembered: HashMap<(usize, String), Vec<u8>>,
    lfs: BTreeMap<String, Vec<u8>>,
    // Where the git bundle of the workspace was written
    repository: PathBuf,
}

/// Writes the sessions with all of their events and images as a new bundle at `output`.
pub fn pack(baton: &Baton, sessions: &[String], output: &Path, contents: &Contents) -> Result<()> {
    let mut ids: Vec<String> = Vec::with_capacity(sessions.len());
    let mut loaded = Vec::with_capacity(sessions.len());
    for id in sessions {
        if !ids.contains(id) {
            ids.push(id.clone());
            loaded.push(baton.store.load(id)?);
        }
    }
    let scratch = tempfile::tempdir()?;
    let earlier = match &contents.since {
        Some(path) => {
            let earlier = open(path, &scratch.path().join("earlier.bundle"))?;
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
    let mut memories: Vec<Memory> = Vec::new();
    let mut remembered = Vec::new();
    let mut lfs_objects = Vec::new();
    let workspace = if contents.workspace {
        let mut root: Option<PathBuf> = None;
        let mut directories = BTreeMap::new();
        for session in &loaded {
            let cwd = session.meta.cwd.as_deref().with_context(|| {
                format!(
                    "session {} has no project directory, pack it with --sessions-only",
                    session.meta.id
                )
            })?;
            let (here, directory) = workspace::locate(Path::new(cwd))?;
            if root.as_ref().is_some_and(|root| *root != here) {
                bail!("the sessions ran in different repositories, a bundle carries one");
            }
            root = Some(here);
            for link in &session.meta.links {
                let known = memories
                    .iter()
                    .any(|entry| entry.agent == link.agent && entry.directory == directory);
                let adapter = baton_adapters::adapter(link.agent)?;
                let Some(dir) = adapter.memory_dir(Path::new(cwd)).filter(|_| !known) else {
                    continue;
                };
                let files = memory::collect(&dir)?;
                if files.is_empty() {
                    continue;
                }
                memories.push(Memory {
                    agent: link.agent,
                    directory: directory.clone(),
                    files: files
                        .iter()
                        .map(|(name, bytes)| (name.clone(), memory::sha256(bytes)))
                        .collect(),
                });
                remembered.push(files);
            }
            directories.insert(session.meta.id.clone(), directory);
        }
        match root {
            Some(root) => {
                let earlier = match &earlier {
                    Some(earlier) => match &earlier.manifest.workspace {
                        Some(workspace) if Path::new(&workspace.root) == root => Some(Earlier {
                            bundle: &earlier.repository,
                            workspace,
                        }),
                        Some(_) => bail!("the earlier bundle carries another workspace"),
                        None => None,
                    },
                    None => None,
                };
                let (mut workspace, objects) = workspace::capture(
                    &root,
                    contents.self_contained,
                    earlier.as_ref(),
                    &repository,
                    &scratch.path().join("lfs"),
                )?;
                workspace.directories = directories;
                lfs_objects = objects;
                Some(workspace)
            }
            None => None,
        }
    } else {
        None
    };
    let manifest = Manifest {
        version: FORMAT_VERSION,
        created: time::now(),
        sessions: ids,
        since: earlier.as_ref().map(|earlier| earlier.hash.clone()),
        workspace,
        memory: memories,
    };
    let mut writer = archive::Writer::new()?;
    writer.add(MANIFEST, &serde_json::to_vec_pretty(&manifest)?)?;
    let mut images = BTreeSet::new();
    for session in &loaded {
        let id = &session.meta.id;
        let meta = serde_json::to_vec_pretty(&session.meta)?;
        writer.add(&format!("sessions/{id}/meta.json"), &meta)?;
        let carried: HashSet<&str> = earlier
            .as_ref()
            .and_then(|earlier| earlier.logs.get(id))
            .map(|events| events.iter().map(|event| event.id.as_str()).collect())
            .unwrap_or_default();
        let mut lines = String::new();
        for event in session.events() {
            if carried.contains(event.id.as_str()) {
                continue;
            }
            lines.push_str(&serde_json::to_string(event)?);
            lines.push('\n');
            let attached = match &event.body {
                Body::User(user) => user.images.as_slice(),
                Body::ToolResult(result) => result.images.as_slice(),
                _ => &[],
            };
            images.extend(attached.iter().map(|image| image.blob.clone()));
        }
        writer.add(&format!("sessions/{id}/events.jsonl"), lines.as_bytes())?;
    }
    let blobs = baton.store.blobs();
    for blob in images {
        if earlier
            .as_ref()
            .is_none_or(|earlier| !earlier.images.contains_key(&blob))
        {
            writer.add(&format!("blobs/{blob}"), &blobs.get(&blob)?)?;
        }
    }
    if manifest.workspace.is_some() {
        writer.add_file(REPOSITORY, &repository)?;
    }
    for object in &lfs_objects {
        let oid = object
            .file_name()
            .expect("objects are files")
            .to_string_lossy();
        if earlier
            .as_ref()
            .is_none_or(|earlier| !earlier.lfs.contains_key(oid.as_ref()))
        {
            writer.add_file(&format!("lfs/{oid}"), object)?;
        }
    }
    for (index, files) in remembered.iter().enumerate() {
        for (name, bytes) in files {
            writer.add(&format!("memory/{index}/{name}"), bytes)?;
        }
    }
    writer.finish(output)
}

/// Merges the sessions of the bundle at `input` into the data directory and restores their repository as `destination` says.
///
/// Nothing changes unless the whole bundle reads, every event matches its id, and the restored repository matches the snapshot; the repository never goes into a directory that already exists, and only where `destination` says. When the repository moved, each session remembers from where, which the next export tells the agent.
pub fn unpack(baton: &mut Baton, input: &Path, destination: &Destination) -> Result<Unpacked> {
    let scratch = tempfile::tempdir()?;
    let mut opened = open(input, &scratch.path().join("repo.bundle"))?;
    let earlier = match (&opened.manifest.since, destination.since) {
        (Some(hash), Some(path)) => {
            let earlier = open(path, &scratch.path().join("earlier.bundle"))?;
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
    let manifest = &opened.manifest;
    let mut sessions = Vec::with_capacity(manifest.sessions.len());
    for id in &manifest.sessions {
        let (Some(meta), Some(mut events)) = (opened.metas.remove(id), opened.logs.remove(id))
        else {
            bail!("the bundle lacks session {id}");
        };
        if let Some(carried) = earlier.as_ref().and_then(|earlier| earlier.logs.get(id)) {
            let added = events;
            events = carried.clone();
            events.extend(added);
        }
        sessions.push((meta, events));
    }
    // The merge would only refuse a bad event once the workspace is restored, so the events are checked first
    Baton::verify(&sessions)?;
    let mut memories = Vec::with_capacity(manifest.memory.len());
    for (index, entry) in manifest.memory.iter().enumerate() {
        let mut files = Vec::with_capacity(entry.files.len());
        for (name, sha) in &entry.files {
            let bytes = opened
                .remembered
                .remove(&(index, name.clone()))
                .with_context(|| format!("the bundle lacks memory file {name}"))?;
            if memory::sha256(&bytes) != *sha {
                bail!("memory file {name} does not match its hash");
            }
            files.push((name.as_str(), bytes));
        }
        memories.push((entry, files));
    }
    let mut images = opened.images;
    let mut lfs_objects = opened.lfs;
    if let Some(earlier) = &earlier {
        images.extend(earlier.images.clone());
        lfs_objects.extend(earlier.lfs.clone());
    }
    let lfs_objects: Vec<(String, Vec<u8>)> = lfs_objects.into_iter().collect();
    let restored = match &manifest.workspace {
        Some(workspace) if !destination.sessions_only => {
            let into = destination.into.with_context(|| {
                format!(
                    "the workspace was packed at {}, choose a new directory for it with --into or merge only the sessions with --sessions-only",
                    workspace.root
                )
            })?;
            let target = settle(into)?;
            if target.exists() {
                bail!(
                    "{} already exists, choose a new directory with --into",
                    target.display()
                );
            }
            let mut installs = Vec::with_capacity(memories.len());
            for (entry, files) in memories {
                let cwd = memory::inside(&target, &entry.directory)?;
                let Some(dir) = baton_adapters::adapter(entry.agent)?.memory_dir(&cwd) else {
                    continue;
                };
                if fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_some()) {
                    bail!(
                        "{} already holds memory, which is never overwritten",
                        dir.display()
                    );
                }
                let mut paths = Vec::with_capacity(files.len());
                for (name, bytes) in files {
                    paths.push((memory::inside(&dir, name)?, bytes));
                }
                installs.push((dir, paths));
            }
            let earlier_repository = earlier
                .as_ref()
                .filter(|earlier| earlier.manifest.workspace.is_some())
                .map(|earlier| earlier.repository.as_path());
            let staged = workspace::restore(
                workspace,
                &opened.repository,
                earlier_repository,
                &lfs_objects,
                &target,
                destination.worktree_of,
            )?;
            for (meta, _) in &mut sessions {
                let directory = workspace.directories.get(&meta.id).with_context(|| {
                    format!("the bundle lacks the directory of session {}", meta.id)
                })?;
                let moved = memory::inside(&target, directory)?;
                let old = match directory.is_empty() {
                    true => workspace.root.clone(),
                    false => format!("{}/{directory}", workspace.root),
                };
                meta.moved_from = (Path::new(&old) != moved).then_some(old);
                meta.cwd = Some(moved.to_string_lossy().into_owned());
            }
            let renamed = workspace::renamed_branch(&staged, workspace);
            Some((staged, target, installs, renamed))
        }
        _ if (destination.into.is_some() || destination.worktree_of.is_some())
            && !destination.sessions_only =>
        {
            bail!("the bundle carries no workspace")
        }
        _ => None,
    };
    let outcomes = baton.merge(sessions, restored.is_some())?;
    let blobs = baton.store.blobs();
    for image in images.values() {
        blobs.put(image)?;
    }
    let mut written = Vec::new();
    let mut renamed_branch = None;
    let workspace = match restored {
        Some((staged, target, installs, renamed)) => {
            workspace::place(staged, &target)?;
            for (dir, paths) in installs {
                for (path, bytes) in paths {
                    use std::io::Write;

                    let parent = path
                        .parent()
                        .expect("memory files lie inside their directory");
                    fs::create_dir_all(parent)?;
                    File::create_new(&path)
                        .with_context(|| format!("creating {}", path.display()))?
                        .write_all(&bytes)?;
                }
                written.push(dir);
            }
            renamed_branch = renamed;
            Some(target)
        }
        None => None,
    };
    let packed_at = match &workspace {
        Some(_) => opened.manifest.workspace.map(|workspace| workspace.root),
        None => None,
    };
    Ok(Unpacked {
        sessions: opened.manifest.sessions.into_iter().zip(outcomes).collect(),
        workspace,
        packed_at,
        renamed_branch,
        memory: written,
    })
}

// Reads the bundle at `input`, writing its git bundle to `repository`
fn open(input: &Path, repository: &Path) -> Result<Opened> {
    let mut manifest: Option<Manifest> = None;
    let mut images = BTreeMap::new();
    let mut metas: HashMap<String, SessionMeta> = HashMap::new();
    let mut logs: HashMap<String, Vec<Event>> = HashMap::new();
    let mut remembered: HashMap<(usize, String), Vec<u8>> = HashMap::new();
    let mut lfs = BTreeMap::new();
    archive::read(input, |name, member| {
        if name == MANIFEST {
            let read: Manifest = serde_json::from_reader(member)?;
            if read.version != FORMAT_VERSION {
                bail!("bundle format {} is not supported", read.version);
            }
            manifest = Some(read);
            return Ok(());
        }
        if manifest.is_none() {
            bail!("a bundle starts with {MANIFEST}");
        }
        if name == REPOSITORY {
            std::io::copy(member, &mut File::create(repository)?)?;
            return Ok(());
        }
        let mut bytes = Vec::new();
        member.read_to_end(&mut bytes)?;
        match name.split('/').collect::<Vec<&str>>().as_slice() {
            ["sessions", id, "meta.json"] => {
                metas.insert((*id).to_owned(), serde_json::from_slice(&bytes)?);
            }
            ["sessions", id, "events.jsonl"] => {
                let mut events = Vec::new();
                for line in journal::lines(&bytes) {
                    events.push(serde_json::from_slice(line.bytes)?);
                }
                logs.insert((*id).to_owned(), events);
            }
            ["blobs", sha] => {
                if memory::sha256(&bytes) != *sha {
                    bail!("the image does not match its name");
                }
                images.insert((*sha).to_owned(), bytes);
            }
            ["lfs", oid] => {
                if memory::sha256(&bytes) != *oid {
                    bail!("the Git LFS object does not match its name");
                }
                lfs.insert((*oid).to_owned(), bytes);
            }
            ["memory", index, path @ ..] if !path.is_empty() => {
                remembered.insert((index.parse()?, path.join("/")), bytes);
            }
            _ => bail!("bundles hold no such member"),
        }
        Ok(())
    })
    .with_context(|| format!("reading bundle {}", input.display()))?;
    let manifest = manifest.with_context(|| format!("{} is an empty bundle", input.display()))?;
    Ok(Opened {
        manifest,
        hash: memory::sha256_file(input)?,
        metas,
        logs,
        images,
        remembered,
        lfs,
        repository: repository.to_path_buf(),
    })
}

// Agents record their directory with symbolic links resolved on Unix, so the restored one is named that way too
fn settle(target: &Path) -> Result<PathBuf> {
    let target = std::path::absolute(target)?;
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        bail!("{} cannot hold a workspace", target.display());
    };
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    if cfg!(windows) {
        return Ok(target.clone());
    }
    Ok(fs::canonicalize(parent)?.join(name))
}
