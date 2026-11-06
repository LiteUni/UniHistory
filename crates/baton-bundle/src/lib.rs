//! Bundles that carry unified sessions to another data directory, on another device or to another person.
//!
//! A bundle is a zstd compressed tar archive: `manifest.json` first, then `sessions/<id>/meta.json` and `sessions/<id>/events.jsonl` as the store keeps them, and the images the events refer to under `blobs/<sha256>`. [`pack`] writes a bundle and [`unpack`] merges one through [`Baton::merge`].

mod archive;
mod manifest;

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use anyhow::{Context, Result, bail};
use baton_core::{Baton, Body, Event, ImportOutcome, SessionMeta, journal, time};

use crate::manifest::{FORMAT_VERSION, MANIFEST, Manifest};

/// Writes the sessions with all of their events and images as a new bundle at `output`.
pub fn pack(baton: &Baton, sessions: &[String], output: &Path) -> Result<()> {
    let manifest = Manifest {
        version: FORMAT_VERSION,
        created: time::now(),
        sessions: sessions.to_vec(),
    };
    let mut writer = archive::Writer::new()?;
    writer.add(MANIFEST, &serde_json::to_vec_pretty(&manifest)?)?;
    let mut images = BTreeSet::new();
    for id in sessions {
        let session = baton.store.load(id)?;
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
    writer.finish(output)
}

/// Merges the sessions of the bundle at `input` into the data directory, each with the id it has in the bundle and what became of it.
///
/// Nothing is merged unless the whole bundle reads and every event matches its id.
pub fn unpack(baton: &mut Baton, input: &Path) -> Result<Vec<(String, ImportOutcome)>> {
    let blobs = baton.store.blobs();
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
    let outcomes = baton.merge(sessions)?;
    Ok(manifest.sessions.into_iter().zip(outcomes).collect())
}
