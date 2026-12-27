use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::model::Record;
use crate::project::identify;
use crate::sync::step::{self, Step};
use crate::sync::{UniHistory, session_id};
use crate::{
    Agent, Cursor, Direction, Draft, Event, ForkPoint, Info, Link, NativeRead, NativeSession,
    Progress, Session, SessionMeta, Source, replay,
};

/// What [`UniHistory::import`] did with a native session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportOutcome {
    /// Nothing new, or a native session without any conversation.
    Unchanged,
    /// A new unified session was created for the native session.
    Created {
        /// The new unified session.
        session: String,
    },
    /// New events were appended to the linked unified session.
    Appended {
        /// The unified session.
        session: String,
        /// How many events were appended.
        events: usize,
    },
    /// The native session continued from a point the unified session had already moved past, so the continuation went to a new session.
    Forked {
        /// The new unified session.
        session: String,
        /// The unified session it forked off.
        from: String,
        /// How many events the native session added after the fork point.
        events: usize,
    },
}

// What one read of a native session brought in.
pub(super) struct Incoming<'a> {
    pub(super) agent: Agent,
    pub(super) native: &'a NativeSession,
    pub(super) info: Info,
    pub(super) progress: Progress,
    pub(super) continued: bool,
}

impl Incoming<'_> {
    pub(super) fn title(&self) -> Option<String> {
        self.native
            .title
            .clone()
            .or_else(|| self.info.title.clone())
    }

    pub(super) fn cursor(&self, event: Option<String>, session: &str) -> Cursor {
        Cursor {
            path: self.native.path.clone(),
            stamp: self.native.stamp,
            progress: self.progress.clone(),
            event,
            session: session.to_owned(),
        }
    }
}

struct Fork<'a> {
    from: &'a SessionMeta,
    base: Option<String>,
}

impl UniHistory {
    /// Brings a native session into its linked unified session, or into a new one when it has no link yet.
    ///
    /// Unchanged sessions are skipped and grown files are read incrementally. A native session the unified session was imported from is matched by event ids; one it was exported to is matched by [`replay::digest`] over the exported events. When the unified session moved on since the native session last matched it, the native continuation becomes a fork.
    ///
    /// # Errors
    ///
    /// Returns an error if looking up the link, reading the native session, or updating the store or cursor fails.
    pub fn import(
        &self,
        source: &(impl Source + ?Sized),
        native: &NativeSession,
    ) -> Result<ImportOutcome> {
        let linked = self.index.linked_session(source.agent(), &native.id)?;
        self.import_linked(source, native, linked)
    }

    /// Imports native sessions in parallel, processing sessions linked to the same unified session one after another.
    pub fn import_all(
        &self,
        source: &(impl Source + ?Sized),
        natives: &[NativeSession],
    ) -> Vec<Result<ImportOutcome>> {
        let mut groups: Vec<Vec<_>> = Vec::new();
        let mut linked_groups = HashMap::new();
        let mut outcomes = Vec::new();
        for (position, native) in natives.iter().enumerate() {
            match self.index.linked_session(source.agent(), &native.id) {
                Ok(linked) => {
                    let group = linked.as_ref().map_or(groups.len(), |session| {
                        *linked_groups.entry(session.clone()).or_insert(groups.len())
                    });
                    if group == groups.len() {
                        groups.push(Vec::new());
                    }
                    groups[group].push((position, native, linked));
                }
                Err(error) => outcomes.push((position, Err(error))),
            }
        }
        outcomes.par_extend(groups.into_par_iter().flat_map_iter(|group| {
            group.into_iter().map(move |(position, native, linked)| {
                (position, self.import_linked(source, native, linked))
            })
        }));
        outcomes.sort_unstable_by_key(|(position, _)| *position);

        outcomes.into_iter().map(|(_, outcome)| outcome).collect()
    }

    fn import_linked(
        &self,
        source: &(impl Source + ?Sized),
        native: &NativeSession,
        linked: Option<String>,
    ) -> Result<ImportOutcome> {
        let agent = source.agent();
        let cursor = self
            .cursors
            .get(agent, &native.id)?
            .filter(|cursor| linked.as_deref() == Some(cursor.session.as_str()));
        if let Some(cursor) = &cursor
            && cursor.path == native.path
            && cursor.stamp == native.stamp
        {
            if let Some(title) = &native.title
                && self.index.title(&cursor.session)?.as_ref() != Some(title)
            {
                let record = Record {
                    title: Some(title.clone()),
                    ..Record::default()
                };
                self.store.record(&cursor.session, &record)?;
            }
            return Ok(ImportOutcome::Unchanged);
        }
        let NativeRead {
            info,
            mut drafts,
            continued,
            progress,
        } = source.read(native, cursor.as_ref(), &self.store.blobs())?;
        // Older exports can still contain the legacy ids.
        for draft in &mut drafts {
            draft.body.replace_legacy_call_id();
        }
        let incoming = Incoming {
            agent,
            native,
            info,
            progress,
            continued,
        };
        let Some(session_id) = linked else {
            if drafts.is_empty() {
                return Ok(ImportOutcome::Unchanged);
            }
            let events = Event::chain(drafts, None, agent, &native.id);
            let session = self.publish(&incoming, &events, Direction::Import, None)?;
            return Ok(ImportOutcome::Created { session });
        };
        self.sync_linked(&session_id, &incoming, cursor, drafts)
    }

    fn sync_linked(
        &self,
        session_id: &str,
        incoming: &Incoming<'_>,
        cursor: Option<Cursor>,
        drafts: Vec<Draft>,
    ) -> Result<ImportOutcome> {
        let mut session = self.store.load(session_id)?;
        let host = self.store.host();
        let agent = incoming.agent;
        let native = incoming.native;
        let link = session
            .meta
            .links
            .iter()
            .find(|link| link.is_for(host, agent, &native.id))
            .cloned()
            .with_context(|| {
                format!("session {session_id} no longer links {agent}:{}", native.id)
            })?;
        let step = if incoming.continued {
            step::continuation(&session, cursor.and_then(|cursor| cursor.event), drafts)
        } else {
            match link.direction {
                Direction::Import => step::reimport(&session, cursor.as_ref(), drafts),
                Direction::Export => step::backflow(
                    &session,
                    link.exported_events,
                    cursor
                        .as_ref()
                        .and_then(|cursor| cursor.event.as_deref())
                        .or(link.exported_leaf.as_deref()),
                    link.note.as_deref(),
                    link.note_after,
                    drafts,
                ),
            }
        };
        if link.direction == Direction::Export
            && matches!(&step, Step::Append { .. } | Step::Fork { .. })
        {
            let link = session
                .meta
                .links
                .iter_mut()
                .find(|link| link.is_for(host, agent, &native.id))
                .expect("linked native session exists");
            if !link.continued {
                link.continued = true;
                self.store.record(
                    session_id,
                    &Record {
                        link: Some(link.clone()),
                        ..Record::default()
                    },
                )?;
            }
        }
        match step {
            Step::Synced(event) => {
                self.mark_synced(&session, incoming, event)?;
                Ok(ImportOutcome::Unchanged)
            }
            Step::Append { base, drafts } => self.append(session, incoming, base, drafts),
            Step::Fork { base, drafts } => {
                self.fork(session, incoming, link.direction, base, drafts)
            }
        }
    }

    fn append(
        &self,
        mut session: Session,
        incoming: &Incoming<'_>,
        base: Option<String>,
        drafts: Vec<Draft>,
    ) -> Result<ImportOutcome> {
        let chained = Event::chain(drafts, base, incoming.agent, &incoming.native.id);
        // The native session's own last event, which need not be the newest leaf of the unified session.
        let reached = chained.last().map(|event| event.id.clone());
        let added: Vec<Event> = chained
            .into_iter()
            .filter(|event| !session.contains(&event.id))
            .collect();
        let events = added.len();
        self.store.append(&session.meta.id, &added)?;
        session.extend(added);
        self.mark_synced(&session, incoming, reached)?;
        if events == 0 {
            return Ok(ImportOutcome::Unchanged);
        }
        Ok(ImportOutcome::Appended {
            session: session.meta.id,
            events,
        })
    }

    // Continues the drafts in a new session holding the history up to `base`; its link record is newer, so the link moves there.
    fn fork(
        &self,
        session: Session,
        incoming: &Incoming<'_>,
        direction: Direction,
        base: Option<String>,
        drafts: Vec<Draft>,
    ) -> Result<ImportOutcome> {
        let mut events: Vec<Event> = base.as_ref().map_or_else(Vec::new, |base| {
            session.path_to(base).into_iter().cloned().collect()
        });
        let added = Event::chain(drafts, base.clone(), incoming.agent, &incoming.native.id);
        let count = added.len();
        events.extend(added);
        // Without a shared base the fork copies the native session, so later reads align by id.
        let direction = if base.is_some() {
            direction
        } else {
            Direction::Import
        };
        let fork = Fork {
            from: &session.meta,
            base,
        };
        let forked = self.publish(incoming, &events, direction, Some(fork))?;
        Ok(ImportOutcome::Forked {
            session: forked,
            from: session.meta.id,
            events: count,
        })
    }

    // Stores a linear session that links the native session it came from, under an id every host derives alike.
    fn publish(
        &self,
        incoming: &Incoming<'_>,
        events: &[Event],
        direction: Direction,
        fork: Option<Fork<'_>>,
    ) -> Result<String> {
        let path: Vec<&Event> = events.iter().collect();
        let from = fork.as_ref().map(|fork| fork.from);
        let id = fork.as_ref().map_or_else(
            || session_id::imported(incoming.agent, &incoming.native.id),
            |fork| {
                session_id::forked(
                    &fork.from.id,
                    fork.base.as_deref(),
                    incoming.agent,
                    &incoming.native.id,
                )
            },
        );
        let parent = fork.map(|fork| ForkPoint {
            session: fork.from.id.clone(),
            event: fork.base,
        });
        let meta = SessionMeta {
            id,
            title: incoming
                .title()
                .or_else(|| from.and_then(|from| from.title.clone())),
            cwd: incoming
                .info
                .cwd
                .clone()
                .or_else(|| from.and_then(|from| from.cwd.clone())),
            project: incoming
                .info
                .cwd
                .as_deref()
                .and_then(|cwd| identify(Path::new(cwd)))
                .or_else(|| from.and_then(|from| from.project.clone())),
            created: String::new(),
            updated: String::new(),
            parent,
            links: vec![Link {
                host: self.store.host().to_owned(),
                agent: incoming.agent,
                native_id: incoming.native.id.clone(),
                provider: None,
                path: incoming.native.path.to_string_lossy().into_owned(),
                exported_events: replay::events(&path).len(),
                exported_leaf: None,
                exported_digest: None,
                writer_version: 0,
                continued: direction == Direction::Export,
                removed: false,
                note: None,
                note_after: None,
                direction,
            }],
            moved_from: None,
        };
        self.store
            .create(&meta, events, incoming.info.created.as_deref())?;
        let leaf = events.last().map(|event| event.id.clone());
        self.save_cursor(incoming, leaf, &meta.id)?;
        Ok(meta.id)
    }

    fn mark_synced(
        &self,
        session: &Session,
        incoming: &Incoming<'_>,
        event: Option<String>,
    ) -> Result<()> {
        let exported = event
            .as_deref()
            .map_or(0, |event| replay::events(&session.path_to(event)).len());
        let host = self.store.host();
        let mut link = session
            .meta
            .links
            .iter()
            .find(|link| link.is_for(host, incoming.agent, &incoming.native.id))
            .cloned()
            .expect("imports only sync sessions that link the native session");
        let source_metadata = !incoming.continued && link.direction == Direction::Import;
        link.path = incoming.native.path.to_string_lossy().into_owned();
        link.exported_events = exported;
        let title = incoming
            .title()
            .filter(|title| session.meta.title.as_ref() != Some(title));
        let link = (!session.meta.links.contains(&link)).then_some(link);
        let cwd = incoming
            .info
            .cwd
            .as_ref()
            .filter(|cwd| source_metadata && session.meta.cwd.as_ref() != Some(*cwd));
        let created = incoming
            .info
            .created
            .as_ref()
            .filter(|created| source_metadata && session.meta.created != **created);
        if title.is_some() || link.is_some() || cwd.is_some() || created.is_some() {
            let record = Record {
                title,
                link,
                cwd: cwd.cloned(),
                project: cwd.and_then(|cwd| identify(Path::new(cwd))),
                created: created.cloned(),
                ..Record::default()
            };
            self.store.record(&session.meta.id, &record)?;
        }
        self.save_cursor(incoming, event, &session.meta.id)
    }

    fn save_cursor(
        &self,
        incoming: &Incoming<'_>,
        event: Option<String>,
        session: &str,
    ) -> Result<()> {
        self.cursors.save(
            incoming.agent,
            &incoming.native.id,
            &incoming.cursor(event, session),
        )
    }
}
