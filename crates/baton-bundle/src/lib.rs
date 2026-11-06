//! Bundles that carry unified sessions to another data directory, on another device or to another person.
//!
//! A bundle is a zstd compressed tar archive: `manifest.json` first, then `sessions/<id>/meta.json` and `sessions/<id>/events.jsonl` as the store keeps them, the images the events refer to under `blobs/<sha256>`, and a git bundle of the repository the sessions ran in under `workspace/repo.bundle`. [`pack`] writes a bundle and [`unpack`] merges one through [`Baton::merge`].
//!
//! The repository travels as a snapshot of its HEAD, index and every file that is not ignored, on top of the commits its upstream remote already has. Unpacking rebuilds it in a new directory and checks it against the snapshot before anything else changes.

mod archive;
mod manifest;
mod workspace;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use baton_core::{Baton, Body, Event, ImportOutcome, SessionMeta, journal, time};

use crate::manifest::{FORMAT_VERSION, MANIFEST, Manifest};

const REPOSITORY: &str = "workspace/repo.bundle";

/// What [`pack`] puts into a bundle besides the sessions.
pub struct Contents {
    /// Whether to snapshot the git repository the sessions ran in.
    pub workspace: bool,
    /// Whether the snapshot carries the whole history instead of only what the upstream remote lacks.
    pub self_contained: bool,
}

/// What [`unpack`] did with a bundle.
pub struct Unpacked {
    /// Each session of the bundle, by its id there, and what became of it.
    pub sessions: Vec<(String, ImportOutcome)>,
    /// Where the repository of the sessions was restored.
    pub workspace: Option<PathBuf>,
}

/// Writes the sessions with all of their events and images as a new bundle at `output`.
pub fn pack(baton: &Baton, sessions: &[String], output: &Path, contents: &Contents) -> Result<()> {
    let mut loaded = Vec::with_capacity(sessions.len());
    for id in sessions {
        loaded.push(baton.store.load(id)?);
    }
    let scratch = tempfile::tempdir()?;
    let repository = scratch.path().join("repo.bundle");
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
            directories.insert(session.meta.id.clone(), directory);
        }
        match root {
            Some(root) => {
                let mut workspace =
                    workspace::capture(&root, contents.self_contained, &repository)?;
                workspace.directories = directories;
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
        sessions: sessions.to_vec(),
        workspace,
    };
    let mut writer = archive::Writer::new()?;
    writer.add(MANIFEST, &serde_json::to_vec_pretty(&manifest)?)?;
    let mut images = BTreeSet::new();
    for session in &loaded {
        let id = &session.meta.id;
        let meta = serde_json::to_vec_pretty(&session.meta)?;
        writer.add(&format!("sessions/{id}/meta.json"), &meta)?;
        let mut lines = String::new();
        for event in session.events() {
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
        writer.add(&format!("blobs/{blob}"), &blobs.get(&blob)?)?;
    }
    if manifest.workspace.is_some() {
        writer.add_file(REPOSITORY, &repository)?;
    }
    writer.finish(output)
}

/// Merges the sessions of the bundle at `input` into the data directory, and restores their repository at `into`, or else where it was packed, unless `sessions_only` is set.
///
/// Nothing changes unless the whole bundle reads, every event matches its id, and the restored repository matches the snapshot; the repository never goes into a directory that already exists.
pub fn unpack(
    baton: &mut Baton,
    input: &Path,
    into: Option<&Path>,
    sessions_only: bool,
) -> Result<Unpacked> {
    let blobs = baton.store.blobs();
    let scratch = tempfile::tempdir()?;
    let repository = scratch.path().join("repo.bundle");
    let mut manifest: Option<Manifest> = None;
    let mut metas: HashMap<String, SessionMeta> = HashMap::new();
    let mut logs: HashMap<String, Vec<Event>> = HashMap::new();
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
            std::io::copy(member, &mut File::create(&repository)?)?;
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
                if blobs.put(&bytes)? != *sha {
                    bail!("the image does not match its name");
                }
            }
            _ => bail!("bundles hold no such member"),
        }
        Ok(())
    })
    .with_context(|| format!("reading bundle {}", input.display()))?;
    let manifest = manifest.with_context(|| format!("{} is an empty bundle", input.display()))?;
    let mut sessions = Vec::with_capacity(manifest.sessions.len());
    for id in &manifest.sessions {
        let (Some(meta), Some(events)) = (metas.remove(id), logs.remove(id)) else {
            bail!("the bundle lacks session {id}");
        };
        sessions.push((meta, events));
    }
    let restored = match &manifest.workspace {
        Some(workspace) if !sessions_only => {
            let target = match into {
                Some(into) => std::path::absolute(into)?,
                None => PathBuf::from(&workspace.root),
            };
            if target.exists() {
                bail!(
                    "{} already exists, restore the workspace elsewhere with --into",
                    target.display()
                );
            }
            let staging = workspace::restore(workspace, &repository, &target)?;
            for (meta, _) in &mut sessions {
                if let Some(directory) = workspace.directories.get(&meta.id) {
                    let moved = match directory.is_empty() {
                        true => target.clone(),
                        false => target.join(directory),
                    };
                    meta.cwd = Some(moved.to_string_lossy().into_owned());
                }
            }
            Some((staging, target))
        }
        _ if into.is_some() && !sessions_only => bail!("the bundle carries no workspace"),
        _ => None,
    };
    let outcomes = baton.merge(sessions)?;
    let workspace = match restored {
        Some((staging, target)) => {
            workspace::place(staging, &target)?;
            Some(target)
        }
        None => None,
    };
    Ok(Unpacked {
        sessions: manifest.sessions.into_iter().zip(outcomes).collect(),
        workspace,
    })
}
