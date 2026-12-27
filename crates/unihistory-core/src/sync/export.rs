use std::env;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use uuid::Uuid;

use crate::model::Record;
use crate::sync::UniHistory;
use crate::sync::import::Incoming;
use crate::{
    Adapter, Agent, Body, Cursor, Direction, Event, Export, Link, NativeSession, Session, User,
    project, replay,
};

/// A native session written by [`UniHistory::export`].
#[derive(Debug)]
pub struct Exported {
    /// The new native session.
    pub native: NativeSession,
    /// The project directory it was written for, where the agent should resume it.
    pub cwd: PathBuf,
}

pub(super) struct PendingExport {
    pub(super) exported: Exported,
    record: Option<Record>,
    pub(super) cursor: Cursor,
}

pub(super) fn relocation_note(moved_from: Option<&str>, cwd: &Path) -> Option<String> {
    let from = moved_from?;
    (Path::new(from) != cwd).then(|| {
        format!(
            "Note from unihistory: the project directory moved from {from} to {}. Paths in the conversation above still point to the old location.",
            cwd.display()
        )
    })
}

impl UniHistory {
    /// Writes the active branch of a session as a new native session of the adapter's agent and links the two.
    ///
    /// The native session goes into `cwd`, or into the session's resolved local directory, or else into the current directory.
    ///
    /// # Errors
    ///
    /// Returns an error if loading the session fails, if it has nothing to replay, or if writing, verifying, flushing, or recording the export fails.
    pub fn export(
        &self,
        session_id: &str,
        adapter: &(impl Adapter + ?Sized),
        cwd: Option<&Path>,
    ) -> Result<Exported> {
        let session = self.store.load(session_id)?;
        let cwd = match cwd {
            Some(cwd) => cwd.to_path_buf(),
            None => match project::preferred_session_cwd(
                session.meta.moved_from.as_deref(),
                session.meta.project.as_ref(),
                session.meta.cwd.as_deref(),
            ) {
                Some(cwd) => cwd,
                None => env::current_dir()?,
            },
        };
        let path = session.path();
        let pending = self.prepare_export(&session, adapter, cwd, &path, None)?;
        let agent = adapter.agent();
        adapter.flush().with_context(|| {
            format!(
                "saving {agent}:{} before linking it to {session_id}",
                pending.exported.native.id
            )
        })?;
        self.publish_export(agent, &pending)?;

        Ok(pending.exported)
    }

    pub(super) fn prepare_export(
        &self,
        session: &Session,
        adapter: &(impl Adapter + ?Sized),
        cwd: PathBuf,
        path: &[&Event],
        seed: Option<Uuid>,
    ) -> Result<PendingExport> {
        let mut events = replay::events(path);
        if events.is_empty() {
            bail!("session {} has nothing to replay", session.meta.id);
        }
        let exported_events = events.len();
        // Every export tells the agent of a move; the note is never stored, and reading the native session back skips it.
        let note = relocation_note(session.meta.moved_from.as_deref(), &cwd);
        let note_after = note.as_ref().map(|_| exported_events);
        let authored = note.clone().map(|text| {
            let body = Body::User(User {
                text,
                images: Vec::new(),
            });
            Event::authored(events.last().map(|event| event.id.clone()), body)
        });
        let mut model_path = Vec::new();
        if let Some(authored) = &authored {
            model_path.extend_from_slice(path);
            model_path.push(authored);
            events.push(authored);
        }
        let models = if model_path.is_empty() {
            replay::Models::new(path)
        } else {
            replay::Models::new(&model_path)
        };
        let export = Export {
            title: session.meta.title.as_deref(),
            cwd: &cwd,
            created: &session.meta.created,
            events: &events,
            models: &models,
            seed,
        };
        let blobs = self.store.blobs();
        let agent = adapter.agent();
        let native = adapter.write(&export, &blobs)?;
        let read = adapter
            .read(&native, None, &blobs)
            .with_context(|| format!("reading back {agent}:{} after export", native.id));
        let read = match read {
            Ok(read) => read,
            Err(error) => {
                return Err(match discard_export(adapter, &native) {
                    Ok(()) => error,
                    Err(cleanup) => error.context(format!("{cleanup:#}")),
                });
            }
        };
        let exported_digest = replay::digest(read.drafts.iter().map(|draft| &draft.body));
        let leaf = path.last().map(|event| event.id.as_str());
        let link = Link {
            host: self.store.host().to_owned(),
            agent,
            native_id: native.id.clone(),
            provider: None,
            path: native.path.to_string_lossy().into_owned(),
            exported_events,
            exported_leaf: leaf.map(str::to_owned),
            exported_digest: Some(exported_digest),
            writer_version: adapter.writer_version(),
            continued: false,
            removed: false,
            note,
            note_after,
            direction: Direction::Export,
        };
        let incoming = Incoming {
            agent,
            native: &native,
            info: read.info,
            progress: read.progress,
            continued: false,
        };
        let title = incoming
            .title()
            .filter(|title| session.meta.title.as_ref() != Some(title));
        let link = (!session.meta.links.contains(&link)).then_some(link);
        let record = (title.is_some() || link.is_some()).then_some(Record {
            title,
            link,
            ..Record::default()
        });
        let cursor = incoming.cursor(leaf.map(str::to_owned), &session.meta.id);

        Ok(PendingExport {
            exported: Exported { native, cwd },
            record,
            cursor,
        })
    }

    pub(super) fn publish_export(&self, agent: Agent, pending: &PendingExport) -> Result<()> {
        let native = &pending.exported.native;
        let session = &pending.cursor.session;
        if let Some(record) = &pending.record {
            self.store.record(session, record).with_context(|| {
                format!("saved {agent}:{} at {} but could not record its link to {session}; preserve any new native work and remove the unlinked export before retrying materialization", native.id, native.path.display())
            })?;
        }

        self.cursors.save(agent, &native.id, &pending.cursor).with_context(|| {
            format!("linked {agent}:{} to {session} but could not save its cursor; reimport the native session to rebuild the cursor", native.id)
        })
    }
}

fn discard_export(adapter: &(impl Adapter + ?Sized), native: &NativeSession) -> Result<()> {
    adapter.remove(native).with_context(|| {
        format!(
            "could not clean up newly written {}:{} at {}",
            adapter.agent(),
            native.id,
            native.path.display()
        )
    })
}
