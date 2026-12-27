use std::collections::{HashMap, HashSet};
use std::ops::AddAssign;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use directories::BaseDirs;
use rayon::prelude::*;

use crate::cache::{MaterializationLink, MaterializationSession};
use crate::model::Record;
use crate::sync::export::{self, PendingExport};
use crate::sync::{UniHistory, session_id};
use crate::{Adapter, Direction, Link, NativeSession, Project, Session, project, replay};

/// The results of materializing one agent's sessions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Materialized {
    /// Sessions written for the first time on this host.
    pub exported: usize,
    /// Sessions written again because their active branch changed.
    pub refreshed: usize,
    /// Obsolete, untouched exported native sessions removed.
    pub removed: usize,
    /// Sessions already present at their active leaf.
    pub up_to_date: usize,
    /// Sessions that could not be written or have nothing to replay.
    pub skipped: usize,
    /// Individual sessions or removals that could not be processed.
    pub warnings: Vec<String>,
}

impl AddAssign for Materialized {
    fn add_assign(&mut self, rhs: Self) {
        self.exported += rhs.exported;
        self.refreshed += rhs.refreshed;
        self.removed += rhs.removed;
        self.up_to_date += rhs.up_to_date;
        self.skipped += rhs.skipped;
        self.warnings.extend(rhs.warnings);
    }
}

#[derive(Default)]
struct PendingMaterialization<'a> {
    export: Option<PendingExport>,
    obsolete: Vec<(Link, &'a NativeSession)>,
    result: Materialized,
}

impl UniHistory {
    /// Writes each selected session's active branch to an agent and removes obsolete untouched exports except those in `protected`.
    ///
    /// # Errors
    ///
    /// Returns an error if querying the index, flushing the adapter, or recording links and removals fails.
    pub fn materialize(
        &self,
        adapter: &(impl Adapter + ?Sized),
        natives: &[NativeSession],
        sessions: Option<&HashSet<String>>,
        protected: &HashSet<String>,
    ) -> Result<Materialized> {
        let natives: HashMap<&str, &NativeSession> = natives
            .iter()
            .map(|native| (native.id.as_str(), native))
            .collect();
        let agent = adapter.agent();
        let indexed_links = self.index.materialization_links(agent)?;
        let mut links: HashMap<&str, Vec<_>> = HashMap::new();
        for link in &indexed_links {
            if let Some(native) = natives.get(link.native_id.as_str()) {
                links
                    .entry(&link.session)
                    .or_default()
                    .push((link, *native));
            }
        }
        let work: Vec<_> = self
            .index
            .materialization_sessions()?
            .into_iter()
            .filter(|indexed| sessions.is_none_or(|sessions| sessions.contains(&indexed.id)))
            .map(|indexed| {
                let linked = links.remove(indexed.id.as_str()).unwrap_or_default();

                (indexed, linked)
            })
            .collect();
        let prepared: Vec<_> = work
            .into_par_iter()
            .map(|(indexed, linked)| {
                let prepared = self.prepare_materialization(adapter, &indexed, linked, protected);

                (indexed.id, prepared)
            })
            .collect();
        let mut result = Materialized::default();
        let mut errors = Vec::new();
        let mut pending = Vec::new();
        for (id, preparation) in prepared {
            match preparation {
                Ok(preparation) => pending.push((id, preparation)),
                Err(error) => {
                    result.skipped += 1;
                    result.warnings.push(format!("{id}: {error:#}"));
                }
            }
        }
        pending
            .par_iter_mut()
            .for_each(|(_, preparation)| self.remove_obsolete(adapter, preparation));
        adapter.flush().with_context(|| {
            format!("saving {agent} materialization before recording links and removals")
        })?;
        for (id, preparation) in pending {
            if let Some(export) = preparation.export
                && let Err(error) = self.publish_export(agent, &export)
            {
                errors.push(format!("{error:#}"));
            }
            for (link, native) in preparation.obsolete {
                let record = Record {
                    link: Some(link),
                    ..Record::default()
                };
                if let Err(error) = self.store.record(&id, &record) {
                    errors.push(format!(
                        "removed {agent}:{} but could not record its removal in {id}: {error:#}",
                        native.id
                    ));
                }
            }
            result += preparation.result;
        }
        if !errors.is_empty() {
            bail!("{}", errors.join("; "));
        }

        Ok(result)
    }

    fn prepare_materialization<'a>(
        &self,
        adapter: &(impl Adapter + ?Sized),
        indexed: &MaterializationSession,
        linked: Vec<(&MaterializationLink, &'a NativeSession)>,
        protected: &HashSet<String>,
    ) -> Result<PendingMaterialization<'a>> {
        let mut pending = PendingMaterialization::default();
        let agent = adapter.agent();
        let writer_version = adapter.writer_version();
        let id = &indexed.id;
        if !indexed.replayable {
            pending.result.skipped += 1;
            pending
                .result
                .warnings
                .push(format!("{id}: nothing to replay"));

            return Ok(pending);
        }
        let had_native = !linked.is_empty();
        // Compute the expected note once from indexed metadata so unchanged relocated sessions stay off disk.
        let needs_note = linked.iter().any(|(link, _)| {
            link.removable && (indexed.moved_from.is_some() || link.note.is_some())
        });
        let expected_note = if needs_note {
            let cwd = materialization_cwd_parts(
                indexed.moved_from.as_deref(),
                indexed.project.as_ref(),
                indexed.cwd.as_deref(),
            )?;
            export::relocation_note(indexed.moved_from.as_deref(), &cwd)
        } else {
            None
        };
        let mut current_links = Vec::new();
        let mut obsolete = Vec::new();
        for (link, native) in linked {
            let note_changed = needs_note && link.removable && link.note != expected_note;
            let outdated = link.removable && (link.writer_version < writer_version || note_changed);
            let current = !outdated
                && self
                    .cursors
                    .get(agent, &link.native_id)?
                    .is_some_and(|cursor| {
                        cursor.session == *id
                            && cursor.path == native.path
                            && cursor.stamp == native.stamp
                            && cursor.event == indexed.leaf
                    });
            if current {
                current_links.push((link, native));
            } else if link.removable && !protected.contains(&native.id) {
                obsolete.push((link, native));
            }
        }
        current_links.sort_by(|(a, _), (b, _)| {
            a.removable
                .cmp(&b.removable)
                .then_with(|| b.writer_version.cmp(&a.writer_version))
                .then_with(|| a.native_id.cmp(&b.native_id))
        });
        let up_to_date = !current_links.is_empty();
        for (link, native) in current_links.into_iter().skip(1) {
            if link.removable && !protected.contains(&native.id) {
                obsolete.push((link, native));
            }
        }
        if up_to_date {
            pending.result.up_to_date += 1;
            if obsolete.is_empty() {
                return Ok(pending);
            }
        }

        let session = self.store.load(id)?;
        if !up_to_date {
            let path = session.path();
            let leaf = path.last().map(|event| event.id.as_str());
            let cwd = materialization_cwd(&session)?;
            let note = export::relocation_note(session.meta.moved_from.as_deref(), &cwd);
            let seed = session_id::exported(
                id,
                self.store.host(),
                agent,
                leaf,
                writer_version,
                note.as_deref(),
            );
            pending.export =
                Some(self.prepare_export(&session, adapter, cwd, &path, Some(seed))?);
            if had_native {
                pending.result.refreshed += 1;
            } else {
                pending.result.exported += 1;
            }
        }
        for (link, native) in obsolete {
            let link = session
                .meta
                .links
                .iter()
                .find(|candidate| candidate.is_for(self.store.host(), agent, &link.native_id))
                .expect("indexed native link exists");
            pending.obsolete.push((link.clone(), native));
        }

        Ok(pending)
    }

    fn remove_obsolete(
        &self,
        adapter: &(impl Adapter + ?Sized),
        pending: &mut PendingMaterialization<'_>,
    ) {
        let result = &mut pending.result;
        pending.obsolete.retain_mut(|(link, native)| {
            let removal = self
                .untouched_export(adapter, link, native)
                .and_then(|untouched| {
                    if untouched {
                        adapter.remove(native)?;
                    }
                    Ok(untouched)
                });
            match removal {
                Ok(true) => {
                    link.removed = true;
                    result.removed += 1;

                    true
                }
                Ok(false) => false,
                Err(error) => {
                    result.warnings.push(format!("{}: {error:#}", native.id));
                    false
                }
            }
        });
    }

    /// Checks whether a local export still matches what UniHistory wrote. The caller must check that the session still owns the link before removing anything.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the native session fails.
    pub fn untouched_export(
        &self,
        adapter: &(impl Adapter + ?Sized),
        link: &Link,
        native: &NativeSession,
    ) -> Result<bool> {
        let Some(expected) = &link.exported_digest else {
            return Ok(false);
        };
        if !link.is_for(self.host(), adapter.agent(), &native.id)
            || link.direction != Direction::Export
            || link.continued
            || link.removed
        {
            return Ok(false);
        }
        let read = adapter.read(native, None, &self.store.blobs())?;

        Ok(replay::digest(read.drafts.iter().map(|draft| &draft.body)) == *expected)
    }
}

/// Resolves the directory used when materializing a session on this host.
///
/// # Errors
///
/// Returns an error if the session has no recorded directory and the home directory cannot be found.
pub fn materialization_cwd(session: &Session) -> Result<PathBuf> {
    materialization_cwd_parts(
        session.meta.moved_from.as_deref(),
        session.meta.project.as_ref(),
        session.meta.cwd.as_deref(),
    )
}

fn materialization_cwd_parts(
    moved_from: Option<&str>,
    project: Option<&Project>,
    cwd: Option<&str>,
) -> Result<PathBuf> {
    project::preferred_session_cwd(moved_from, project, cwd)
        .or_else(|| cwd.map(PathBuf::from))
        .or_else(|| BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()))
        .context("finding the home directory")
}
