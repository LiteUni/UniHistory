use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail};
use uuid::Uuid;

use crate::model::Record;
use crate::sync::{ImportOutcome, UniHistory, session_id};
use crate::{Event, ForkPoint, Project, Session, SessionMeta, project};

/// A batch of sessions validated by [`UniHistory::verify_batch`] and ready for [`UniHistory::merge_verified`].
#[derive(Debug)]
pub struct VerifiedBatch(Vec<(SessionMeta, Vec<Event>)>);

impl VerifiedBatch {
    /// Returns the verified sessions in batch order.
    #[must_use]
    pub fn sessions(&self) -> &[(SessionMeta, Vec<Event>)] {
        &self.0
    }

    /// Updates only the relocation fields of session `index`, re-checking `project.path`.
    ///
    /// # Errors
    ///
    /// Returns an error if `index` is out of bounds or if `project.path` escapes its repository root.
    pub fn set_location(
        &mut self,
        index: usize,
        cwd: Option<String>,
        moved_from: Option<String>,
        project: Option<Project>,
    ) -> Result<()> {
        let Some((meta, _)) = self.0.get_mut(index) else {
            bail!(
                "session index {index} out of bounds for batch of length {}",
                self.0.len()
            );
        };
        if let Some(project) = &project
            && !project::is_safe_relative_path(&project.path)
        {
            bail!(
                "session {} has unsafe project path `{}`",
                meta.id,
                project.path
            );
        }
        meta.cwd = cwd;
        meta.moved_from = moved_from;
        meta.project = project;
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Visit {
    Unvisited,
    Visiting,
    Done,
}

impl UniHistory {
    /// Brings unified sessions from another data directory into this one, failing before any write if verification fails.
    ///
    /// A session new to this store is created without links, which only apply to the data directory that made them. A known session takes what it lacks of the incoming session (including alternate branches) when its own leaf lies on the incoming active branch; otherwise the incoming branch goes to a deterministic fork (or continues an existing fork of that branch). With `relocate`, the receiving session also adopts `cwd`, `project`, and `moved_from`; otherwise none of them are applied and `moved_from` is cleared on newly created sessions.
    ///
    /// # Errors
    ///
    /// Returns an error if [`UniHistory::verify`] fails or if reading, writing, or refreshing the store or index fails.
    ///
    /// # Panics
    ///
    /// Panics only if internal divergence invariants are violated while deriving a fork id.
    pub fn merge(
        &mut self,
        sessions: Vec<(SessionMeta, Vec<Event>)>,
        relocate: bool,
    ) -> Result<Vec<ImportOutcome>> {
        let verified = Self::verify_batch(sessions)?;
        self.merge_verified(verified, relocate)
    }

    /// Validates `sessions` once and wraps them in a [`VerifiedBatch`] for [`UniHistory::merge_verified`].
    ///
    /// # Errors
    ///
    /// Returns an error if [`UniHistory::verify`] fails.
    pub fn verify_batch(sessions: Vec<(SessionMeta, Vec<Event>)>) -> Result<VerifiedBatch> {
        Self::verify(&sessions)?;
        Ok(VerifiedBatch(sessions))
    }

    /// Merges a batch previously validated with [`UniHistory::verify_batch`] without re-running full verification.
    ///
    /// # Errors
    ///
    /// Returns an error if reading, writing, or refreshing the store or index fails.
    ///
    /// # Panics
    ///
    /// Panics only if internal divergence invariants are violated while deriving a fork id.
    pub fn merge_verified(
        &mut self,
        batch: VerifiedBatch,
        relocate: bool,
    ) -> Result<Vec<ImportOutcome>> {
        let mut created_forks: HashMap<String, Vec<String>> = HashMap::new();
        let mut outcomes = Vec::with_capacity(batch.0.len());
        for (meta, events) in batch.0 {
            outcomes.push(self.merge_session(meta, events, relocate, &mut created_forks)?);
        }
        self.refresh()?;
        Ok(outcomes)
    }

    /// Checks that every session has a unique canonical UUID id, a safe relative project path, and intact, unique, parent-complete, acyclic events.
    ///
    /// # Errors
    ///
    /// Returns an error if any session id is invalid or duplicated, if a project path escapes its repository root, or if any event fails integrity, uniqueness, parent existence, or acyclicity checks.
    pub fn verify(sessions: &[(SessionMeta, Vec<Event>)]) -> Result<()> {
        let mut seen_sessions = HashSet::with_capacity(sessions.len());
        for (meta, events) in sessions {
            let parsed = Uuid::parse_str(&meta.id)
                .with_context(|| format!("`{}` is not a session id", meta.id))?;
            if meta.id != parsed.hyphenated().to_string() {
                bail!("`{}` is not a canonical session id", meta.id);
            }
            if !seen_sessions.insert(parsed) {
                bail!("duplicate session {} in merge batch", meta.id);
            }
            if let Some(project) = &meta.project
                && !project::is_safe_relative_path(&project.path)
            {
                bail!(
                    "session {} has unsafe project path `{}`",
                    meta.id,
                    project.path
                );
            }
            let mut positions = HashMap::with_capacity(events.len());
            for (index, event) in events.iter().enumerate() {
                if !event.is_intact() {
                    bail!(
                        "event {} of session {} does not match its contents",
                        event.id,
                        meta.id
                    );
                }
                if positions.insert(event.id.as_str(), index).is_some() {
                    bail!("session {} contains duplicate event {}", meta.id, event.id);
                }
            }
            for event in events {
                if let Some(parent) = event.parent.as_deref()
                    && !positions.contains_key(parent)
                {
                    bail!(
                        "event {} of session {} references missing parent {parent}",
                        event.id,
                        meta.id
                    );
                }
            }
            let mut visits = vec![Visit::Unvisited; events.len()];
            for start in 0..events.len() {
                let mut current = Some(start);
                let mut chain = Vec::new();
                while let Some(index) = current {
                    match visits[index] {
                        Visit::Done => break,
                        Visit::Visiting => bail!(
                            "session {} contains a cycle at event {}",
                            meta.id,
                            events[index].id
                        ),
                        Visit::Unvisited => {
                            visits[index] = Visit::Visiting;
                            chain.push(index);
                            current = events[index]
                                .parent
                                .as_deref()
                                .and_then(|parent| positions.get(parent).copied());
                        }
                    }
                }
                for index in chain {
                    visits[index] = Visit::Done;
                }
            }
        }
        Ok(())
    }

    fn merge_session(
        &self,
        mut meta: SessionMeta,
        events: Vec<Event>,
        relocate: bool,
        created_forks: &mut HashMap<String, Vec<String>>,
    ) -> Result<ImportOutcome> {
        meta.links.clear();
        if !relocate {
            meta.moved_from = None;
        }
        if !self.store.contains(&meta.id)? {
            self.store.create(&meta, &events, Some(&meta.created))?;
            if let Some(parent) = &meta.parent {
                created_forks
                    .entry(parent.session.clone())
                    .or_default()
                    .push(meta.id.clone());
            }
            return Ok(ImportOutcome::Created { session: meta.id });
        }
        let incoming = Session::new(meta, events);
        let mut session = self.store.load(&incoming.meta.id)?;
        let moved = relocate.then_some(&incoming.meta);
        if let Some(outcome) = self.follow(&mut session, &incoming, moved)? {
            return Ok(outcome);
        }
        let mut fork_ids = self.index.forks_of(&session.meta.id)?;
        if let Some(batch_forks) = created_forks.get(&session.meta.id) {
            for fork_id in batch_forks {
                if !fork_ids.contains(fork_id) {
                    fork_ids.push(fork_id.clone());
                }
            }
        }
        for fork_id in fork_ids {
            let mut fork = self.store.load(&fork_id)?;
            if let Some(outcome) = self.follow(&mut fork, &incoming, moved)? {
                return Ok(outcome);
            }
        }
        let path = incoming.path();
        let path_added: Vec<&Event> = path
            .iter()
            .copied()
            .filter(|event| !session.contains(&event.id))
            .collect();
        let base = path
            .iter()
            .rev()
            .find(|event| session.contains(&event.id))
            .map(|event| event.id.clone());
        let first_added = path_added
            .first()
            .expect("diverged incoming branch adds at least one event");
        let fork_id = session_id::merged_fork(&session.meta.id, base.as_deref(), &first_added.id);
        let fork_meta = SessionMeta {
            id: fork_id.clone(),
            parent: Some(ForkPoint {
                session: session.meta.id.clone(),
                event: base,
            }),
            ..incoming.meta.clone()
        };
        let fork_events: Vec<Event> = path.into_iter().cloned().collect();
        self.store
            .create(&fork_meta, &fork_events, Some(&incoming.meta.created))?;
        created_forks
            .entry(session.meta.id.clone())
            .or_default()
            .push(fork_id.clone());
        Ok(ImportOutcome::Forked {
            session: fork_id,
            from: session.meta.id,
            events: path_added.len(),
        })
    }

    // Appends what `session` lacks of `incoming` when its leaf lies on the incoming active branch, or returns `None` if the two diverged.
    fn follow(
        &self,
        session: &mut Session,
        incoming: &Session,
        moved: Option<&SessionMeta>,
    ) -> Result<Option<ImportOutcome>> {
        let path = incoming.path();
        let has_new_on_path = path.iter().any(|event| !session.contains(&event.id));
        let behind = session
            .leaf()
            .is_none_or(|leaf| path.iter().any(|event| event.id == leaf));
        if has_new_on_path && !behind {
            return Ok(None);
        }
        let title = incoming
            .meta
            .title
            .clone()
            .filter(|_| session.meta.title.is_none());
        let relocate_meta = moved.filter(|moved| {
            session.meta.cwd != moved.cwd
                || session.meta.project != moved.project
                || session.meta.moved_from != moved.moved_from
        });
        if title.is_some() || relocate_meta.is_some() {
            let record = Record {
                title,
                cwd: relocate_meta.and_then(|moved| moved.cwd.clone()),
                project: relocate_meta.and_then(|moved| moved.project.clone()),
                moved_from: relocate_meta.and_then(|moved| moved.moved_from.clone()),
                replace_location: relocate_meta.is_some(),
                ..Record::default()
            };
            self.store.record(&session.meta.id, &record)?;
            if let Some(title) = &record.title {
                session.meta.title = Some(title.clone());
            }
            if let Some(moved) = relocate_meta {
                session.meta.cwd.clone_from(&moved.cwd);
                session.meta.project.clone_from(&moved.project);
                session.meta.moved_from.clone_from(&moved.moved_from);
            }
        }
        let added: Vec<Event> = incoming
            .events()
            .iter()
            .filter(|event| !session.contains(&event.id))
            .cloned()
            .collect();
        if added.is_empty() {
            return Ok(Some(ImportOutcome::Unchanged));
        }
        let events = added.len();
        self.store.append(&session.meta.id, &added)?;
        session.extend(added);
        Ok(Some(ImportOutcome::Appended {
            session: session.meta.id.clone(),
            events,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::UniHistory;
    use crate::sync::ImportOutcome;
    use crate::{Agent, Body, Direction, Draft, Event, Link, Project, SessionMeta, User};

    const SESSION_ID: &str = "018cc251-f400-7000-8000-000000000001";

    fn open_temp_history() -> (tempfile::TempDir, UniHistory) {
        let dir = tempfile::tempdir().unwrap();
        let unihistory =
            UniHistory::open_at(&dir.path().join("data"), &dir.path().join("cache"), "test")
                .unwrap();
        (dir, unihistory)
    }

    fn draft(second: u8, text: &str) -> Draft {
        Draft {
            timestamp: format!("2026-01-01T00:00:{second:02}.000Z"),
            native_entry_id: None,
            body: Body::User(User {
                text: text.into(),
                images: vec![],
            }),
        }
    }

    fn meta(
        id: &str,
        title: Option<&str>,
        cwd: Option<&str>,
        moved_from: Option<&str>,
    ) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            title: title.map(str::to_owned),
            cwd: cwd.map(str::to_owned),
            project: None,
            created: "2026-01-01T00:00:00.000Z".into(),
            updated: String::new(),
            parent: None,
            links: vec![Link {
                host: "other".into(),
                agent: Agent::Pi,
                native_id: "native".into(),
                provider: None,
                path: "/other/native.jsonl".into(),
                exported_events: 0,
                direction: Direction::Import,
                exported_digest: None,
                exported_leaf: None,
                writer_version: 0,
                continued: false,
                removed: false,
                note: None,
                note_after: None,
            }],
            moved_from: moved_from.map(str::to_owned),
        }
    }

    #[test]
    fn verify_rejects_invalid_sessions_and_graphs() {
        let mut events = Event::chain([draft(1, "a"), draft(2, "b")], None, Agent::Pi, "n");
        let valid = meta(SESSION_ID, None, None, None);

        assert!(
            UniHistory::verify(&[(meta("not-a-uuid", None, None, None), events.clone())]).is_err()
        );
        assert!(
            UniHistory::verify(&[(
                meta(&SESSION_ID.to_uppercase(), None, None, None),
                events.clone()
            )])
            .is_err()
        );
        assert!(
            UniHistory::verify(&[
                (valid.clone(), events.clone()),
                (valid.clone(), events.clone())
            ])
            .is_err()
        );

        let mut escaping = valid.clone();
        escaping.project = Some(Project {
            remote: Some("example.com/team/repo".into()),
            root: None,
            path: "../outside".into(),
        });
        assert!(UniHistory::verify(&[(escaping, events.clone())]).is_err());

        let mut tampered = events.clone();
        tampered[0].body = Body::User(User {
            text: "edited".into(),
            images: vec![],
        });
        assert!(UniHistory::verify(&[(valid.clone(), tampered)]).is_err());

        let mut duplicate = events.clone();
        duplicate.push(events[0].clone());
        assert!(UniHistory::verify(&[(valid.clone(), duplicate)]).is_err());

        let missing_parent = vec![events.remove(1)];
        assert!(UniHistory::verify(&[(valid.clone(), missing_parent)]).is_err());

        let mut cycle_a = Event::chain([draft(1, "a")], Some("b".into()), Agent::Pi, "n").remove(0);
        let mut cycle_b =
            Event::chain([draft(2, "b")], Some(cycle_a.id.clone()), Agent::Pi, "n").remove(0);
        cycle_a.parent = Some(cycle_b.id.clone());
        cycle_a.id = Event::id_for(cycle_a.parent.as_deref(), &cycle_a.body);
        cycle_b.parent = Some(cycle_a.id.clone());
        cycle_b.id = Event::id_for(cycle_b.parent.as_deref(), &cycle_b.body);
        assert!(UniHistory::verify(&[(valid, vec![cycle_a, cycle_b])]).is_err());
    }

    #[test]
    fn merge_creates_is_idempotent_appends_branches_and_handles_relocation() {
        let (_dir, mut unihistory) = open_temp_history();
        let initial = Event::chain([draft(1, "a")], None, Agent::Pi, "n");
        let incoming_meta = meta(SESSION_ID, None, Some("/old"), Some("/older"));

        let created = unihistory
            .merge(vec![(incoming_meta.clone(), initial.clone())], false)
            .unwrap();
        assert_eq!(
            created,
            vec![ImportOutcome::Created {
                session: SESSION_ID.into()
            }]
        );
        let stored = unihistory.store.load(SESSION_ID).unwrap();
        assert_eq!(stored.meta.links, Vec::<Link>::new());
        assert_eq!(stored.meta.moved_from, None);

        let repeated = unihistory
            .merge(vec![(incoming_meta, initial.clone())], false)
            .unwrap();
        assert_eq!(repeated, vec![ImportOutcome::Unchanged]);

        // Append extends the active branch and preserves an alternate branch from incoming events.
        let mut extended = initial.clone();
        let main = Event::chain(
            [draft(3, "main")],
            Some(initial[0].id.clone()),
            Agent::Pi,
            "n",
        );
        let alt = Event::chain(
            [draft(2, "alt")],
            Some(initial[0].id.clone()),
            Agent::Pi,
            "n",
        );
        extended.extend(alt.clone());
        extended.extend(main.clone());
        let mut relocated = meta(SESSION_ID, Some("Title"), Some("/new"), Some("/old"));
        relocated.project = Some(Project {
            remote: Some("example.com/team/repo".into()),
            root: None,
            path: String::new(),
        });
        let appended = unihistory.merge(vec![(relocated, extended)], true).unwrap();
        assert_eq!(
            appended,
            vec![ImportOutcome::Appended {
                session: SESSION_ID.into(),
                events: 2
            }]
        );
        let stored = unihistory.store.load(SESSION_ID).unwrap();
        assert_eq!(stored.meta.title.as_deref(), Some("Title"));
        assert_eq!(stored.meta.cwd.as_deref(), Some("/new"));
        assert_eq!(stored.meta.moved_from.as_deref(), Some("/old"));
        assert_eq!(stored.events().len(), 3);
        assert!(stored.events().iter().any(|event| event.id == alt[0].id));

        // Relocating with a new cwd and no moved_from clears moved_from; non-relocating keeps it.
        let preserved_meta = meta(SESSION_ID, Some("Ignored"), Some("/ignored"), None);
        unihistory
            .merge(
                vec![(preserved_meta, vec![initial[0].clone(), main[0].clone()])],
                false,
            )
            .unwrap();
        let stored = unihistory.store.load(SESSION_ID).unwrap();
        assert_eq!(stored.meta.title.as_deref(), Some("Title"));
        assert_eq!(stored.meta.cwd.as_deref(), Some("/new"));
        assert_eq!(stored.meta.moved_from.as_deref(), Some("/old"));

        let cleared_meta = meta(SESSION_ID, Some("Ignored"), Some("/restored"), None);
        unihistory
            .merge(
                vec![(cleared_meta, vec![initial[0].clone(), main[0].clone()])],
                true,
            )
            .unwrap();
        let stored = unihistory.store.load(SESSION_ID).unwrap();
        assert_eq!(stored.meta.cwd.as_deref(), Some("/restored"));
        assert_eq!(stored.meta.project, None);
        assert_eq!(stored.meta.moved_from, None);

        // Re-merging cleared metadata writes no extra record.
        let record_count = unihistory.store.files(SESSION_ID, "records").unwrap().len();
        let repeated_clear = meta(SESSION_ID, Some("Ignored"), Some("/restored"), None);
        assert_eq!(
            unihistory
                .merge(
                    vec![(repeated_clear, vec![initial[0].clone(), main[0].clone()])],
                    true,
                )
                .unwrap(),
            vec![ImportOutcome::Unchanged]
        );
        assert_eq!(
            unihistory.store.files(SESSION_ID, "records").unwrap().len(),
            record_count
        );
    }

    #[test]
    fn diverged_merge_creates_deterministic_fork_and_reuses_it() {
        let (_dir, mut unihistory) = open_temp_history();
        let root = Event::chain([draft(1, "root")], None, Agent::Pi, "n");
        let local_branch = Event::chain(
            [draft(2, "local")],
            Some(root[0].id.clone()),
            Agent::Pi,
            "n",
        );
        let mut local_events = root.clone();
        local_events.extend(local_branch);
        unihistory
            .merge(
                vec![(meta(SESSION_ID, None, Some("/repo"), None), local_events)],
                false,
            )
            .unwrap();

        let fork_v1_branch = Event::chain(
            [draft(3, "remote-1")],
            Some(root[0].id.clone()),
            Agent::Pi,
            "n",
        );
        let mut fork_v1 = root.clone();
        fork_v1.extend(fork_v1_branch.clone());
        let first = unihistory
            .merge(
                vec![(meta(SESSION_ID, None, Some("/repo"), None), fork_v1)],
                false,
            )
            .unwrap();
        let fork_id = match &first[0] {
            ImportOutcome::Forked {
                session,
                from,
                events,
            } => {
                assert_eq!(from, SESSION_ID);
                assert_eq!(*events, 1);
                session.clone()
            }
            other => panic!("expected fork, got {other:?}"),
        };

        // Recomputing the fork id in a separate store yields the exact same deterministic id.
        let (_other_dir, mut other) = open_temp_history();
        let mut other_local = root.clone();
        other_local.extend(Event::chain(
            [draft(2, "local")],
            Some(root[0].id.clone()),
            Agent::Pi,
            "n",
        ));
        other
            .merge(
                vec![(meta(SESSION_ID, None, Some("/repo"), None), other_local)],
                false,
            )
            .unwrap();
        let mut other_remote = root;
        other_remote.extend(fork_v1_branch.clone());
        let other_first = other
            .merge(
                vec![(
                    meta(SESSION_ID, None, Some("/repo"), None),
                    other_remote.clone(),
                )],
                false,
            )
            .unwrap();
        assert_eq!(other_first, first);

        // Extending the remote branch appends to the existing fork instead of creating another fork.
        let mut fork_v2 = other_remote;
        fork_v2.extend(Event::chain(
            [draft(4, "remote-2")],
            Some(fork_v1_branch[0].id.clone()),
            Agent::Pi,
            "n",
        ));
        let second = unihistory
            .merge(
                vec![(meta(SESSION_ID, None, Some("/repo"), None), fork_v2)],
                false,
            )
            .unwrap();
        assert_eq!(
            second,
            vec![ImportOutcome::Appended {
                session: fork_id,
                events: 1
            }]
        );
    }
}
