use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::{fs, iter};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::cache::Cursors;
use crate::model::Record;
use crate::storage::replace;
use crate::sync::session_id;
use crate::{
    Direction, Event, ForkPoint, Index, Migrated, Session, SessionMeta, Store, project, replay,
};

const LEGACY_STORE_VERSION: u32 = 3;
const VERSION: u32 = 4;
const JOURNAL: &str = ".migration.tmp";

fn supported_version(data: &Path) -> Result<u32> {
    let path = data.join("version");
    let version = match fs::read_to_string(&path) {
        Ok(text) => text
            .trim()
            .parse::<u32>()
            .with_context(|| format!("parsing {}", path.display()))?,
        Err(error) if error.kind() == ErrorKind::NotFound => 0,
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    if version > VERSION {
        bail!(
            "{} uses a newer data format; upgrade unihistory",
            data.display()
        );
    }

    Ok(version)
}

pub(super) fn ensure_current_format(data: &Path) -> Result<()> {
    let version = supported_version(data)?;
    let sessions = data.join("sessions");
    let has_sessions = match fs::read_dir(&sessions) {
        Ok(mut entries) => entries.next().transpose()?.is_some(),
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error).with_context(|| format!("reading {}", sessions.display())),
    };
    if data.join(JOURNAL).exists()
        || !old_sessions(data)?.is_empty()
        || (has_sessions && version < VERSION)
    {
        bail!(
            "{} uses an old data format; run `unihistory migrate`",
            data.display()
        );
    }
    if !has_sessions && version < VERSION {
        write_version(data)?;
    }

    Ok(())
}

fn write_version(data: &Path) -> Result<()> {
    replace(&data.join("version"), format!("{VERSION}\n").as_bytes())
}

#[derive(Serialize, Deserialize)]
struct Journal {
    events: HashMap<String, HashMap<String, String>>,
}

pub(super) fn migrate(
    data: &Path,
    cache: &Path,
    store: &Store,
    relocated: bool,
) -> Result<Migrated> {
    let version = supported_version(data)?;
    let journal_path = data.join(JOURNAL);
    let needs_legacy_store_migration =
        version < LEGACY_STORE_VERSION || journal_path.exists() || !old_sessions(data)?.is_empty();
    let (converted, rewritten, merged, corrected) = if needs_legacy_store_migration {
        let converted = convert_layout(data, store)?;
        let journal = load_or_plan_journal(data, store)?;
        let rewritten = apply(store, &Cursors::open(cache, data)?, &journal)?;
        let merged = merge_forks(store)?;
        let corrected = correct_projects(store)?;
        write_version(data)?;
        Index::remove(cache)?;
        fs::remove_file(&journal_path)
            .with_context(|| format!("removing {}", journal_path.display()))?;
        (converted, rewritten, merged, corrected)
    } else {
        if version < VERSION {
            write_version(data)?;
        }
        (0, 0, 0, 0)
    };

    Ok(Migrated {
        relocated,
        converted,
        rewritten,
        merged,
        corrected,
        exports: 0,
    })
}

fn load_or_plan_journal(data: &Path, store: &Store) -> Result<Journal> {
    let path = data.join(JOURNAL);
    match fs::read(&path) {
        Ok(bytes) => {
            return serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    }
    let mut sessions = HashMap::new();
    for session in store.session_files()? {
        let mut events = Vec::new();
        let mut seen = HashSet::new();
        for name in &session.events {
            events.extend(
                store
                    .segment(&session.id, name)?
                    .into_iter()
                    .filter(|event| seen.insert(event.id.clone())),
            );
        }
        let positions: HashMap<_, _> = events
            .iter()
            .enumerate()
            .map(|(index, event)| (event.id.clone(), index))
            .collect();
        let mut visits = vec![Visit::Unvisited; events.len()];
        let mut event_ids: HashMap<String, String> = HashMap::new();
        for index in 0..events.len() {
            let mut pending = Vec::new();
            let mut current = Some(index);
            while let Some(next) = current {
                match visits[next] {
                    Visit::Done => break,
                    Visit::Visiting => bail!(
                        "session {} contains a cycle at event {}",
                        session.id,
                        events[next].id
                    ),
                    Visit::Unvisited => {}
                }
                visits[next] = Visit::Visiting;
                pending.push(next);
                current = events[next]
                    .parent
                    .as_ref()
                    .and_then(|parent| positions.get(parent).copied());
            }
            for next in pending.into_iter().rev() {
                let event = &mut events[next];
                let old = event.id.clone();
                if let Some(parent) = &mut event.parent
                    && let Some(mapped) = event_ids.get(parent)
                {
                    *parent = mapped.clone();
                }
                event.body.replace_legacy_call_id();
                let id = Event::id_for(event.parent.as_deref(), &event.body);
                if id != old {
                    event_ids.insert(old, id);
                }
                visits[next] = Visit::Done;
            }
        }
        if !event_ids.is_empty() {
            sessions.insert(session.id, event_ids);
        }
    }

    let journal = Journal { events: sessions };
    replace(&path, &serde_json::to_vec(&journal)?)?;

    Ok(journal)
}

fn remap_id(id: &mut String, session: &str, journal: &Journal) -> bool {
    let Some(mapped) = journal
        .events
        .get(session)
        .and_then(|events| events.get(id))
    else {
        return false;
    };
    id.clone_from(mapped);
    true
}

fn apply(store: &Store, cursors: &Cursors, journal: &Journal) -> Result<usize> {
    let files = store.session_files()?;
    for session in &files {
        for (name, mut record) in store.read_records(&session.id, &session.records)? {
            let mut changed = false;
            if let Some(parent) = &mut record.parent
                && let Some(id) = &mut parent.event
            {
                changed |= remap_id(id, &parent.session, journal);
            }
            if let Some(id) = record
                .link
                .as_mut()
                .and_then(|link| link.exported_leaf.as_mut())
            {
                changed |= remap_id(id, &session.id, journal);
            }
            if changed {
                store.replace_record(&session.id, &name, &record)?;
            }
        }
    }
    cursors.remap_events(&journal.events)?;
    let mut rewritten = 0;
    for session in &files {
        let mut session_changed = false;
        for name in &session.events {
            let mut events = store.segment(&session.id, name)?;
            let mut changed = false;
            for event in &mut events {
                changed |= event.body.replace_legacy_call_id();
                changed |= remap_id(&mut event.id, &session.id, journal);
                if let Some(parent) = &mut event.parent {
                    changed |= remap_id(parent, &session.id, journal);
                }
            }
            if changed {
                store.replace_segment(&session.id, name, &events)?;
                session_changed = true;
            }
        }
        rewritten += usize::from(session_changed);
    }

    Ok(rewritten)
}

fn matching_prefix<'a>(
    events: &[&Event],
    branches: &'a [Vec<&'a Event>],
) -> Option<&'a [&'a Event]> {
    let digest = replay::digest(events.iter().map(|event| &event.body));

    branches.iter().find_map(|branch| {
        if branch.len() >= events.len()
            && replay::digest(branch[..events.len()].iter().map(|event| &event.body)) == digest
        {
            Some(&branch[..events.len()])
        } else {
            None
        }
    })
}

fn replay_branches(session: &Session) -> Vec<Vec<&Event>> {
    iter::once(session.path())
        .chain(session.branches())
        .map(|path| replay::events(&path))
        .collect()
}

fn merge_forks(store: &Store) -> Result<usize> {
    let mut metas = HashMap::new();
    for files in store.session_files()? {
        metas.insert(files.id.clone(), store.record_meta(&files.id)?);
    }
    let mut forks: Vec<_> = metas
        .iter()
        .filter(|(_, meta)| meta.parent.is_some())
        .map(|(id, _)| id.clone())
        .collect();
    let depths = session_depths(&metas)?;
    forks.sort_by_key(|id| Reverse(depths[id]));
    let mut merged = 0;
    for id in forks {
        let parent_id = metas[&id]
            .parent
            .as_ref()
            .map(|parent| parent.session.clone())
            .expect("fork has a parent");
        if !metas.contains_key(&parent_id)
            || metas.values().any(|meta| {
                meta.parent
                    .as_ref()
                    .is_some_and(|parent| parent.session == id)
            })
        {
            continue;
        }
        let fork = store.load(&id)?;
        let parent = store.load(&parent_id)?;
        let branches = replay_branches(&parent);
        if !replay_branches(&fork)
            .iter()
            .all(|branch| matching_prefix(branch, &branches).is_some())
        {
            continue;
        }
        let versions = store.link_versions(&parent_id)?;
        for link in &fork.meta.links {
            let mut restored = if let Some((_, previous)) = versions
                .iter()
                .rev()
                .find(|(_, previous)| previous.is_for(&link.host, link.agent, &link.native_id))
            {
                let mut previous = previous.clone();
                previous.path.clone_from(&link.path);
                previous
            } else {
                let mut restored = link.clone();
                restored.direction = Direction::Export;
                if let Some(leaf) = &link.exported_leaf
                    && fork.contains(leaf)
                {
                    let path = fork.path_to(leaf);
                    let events = replay::events(&path);
                    let matched = matching_prefix(&events, &branches);
                    restored.exported_leaf = matched
                        .and_then(|prefix| prefix.last())
                        .map(|event| event.id.clone());
                    if matched.is_some() {
                        restored.exported_events = events.len();
                    }
                }
                restored
            };
            restored.continued = false;
            restored.removed = false;
            store.record(
                &parent_id,
                &Record {
                    link: Some(restored),
                    ..Record::default()
                },
            )?;
        }
        store.remove(&id)?;
        metas.remove(&id);
        merged += 1;
    }

    Ok(merged)
}

fn correct_projects(store: &Store) -> Result<usize> {
    let mut changed = 0;
    for session in store.session_files()? {
        let meta = store.record_meta(&session.id)?;
        let Some(mut identity) = meta.project else {
            continue;
        };
        let Some(remote) = identity.remote.as_deref() else {
            continue;
        };
        if remote.split('/').next() == Some("github.com") {
            continue;
        }
        let cwd = meta
            .cwd
            .as_deref()
            .and_then(|cwd| project::identify(Path::new(cwd)));
        let candidates: HashSet<_> = project::checkouts()
            .iter()
            .map(|(_, project)| project)
            .chain(cwd.iter())
            .filter_map(|project| project.remote.as_deref())
            .filter(|candidate| candidate.eq_ignore_ascii_case(remote))
            .collect();
        let mut candidates = candidates.into_iter();
        if let (Some(candidate), None) = (candidates.next(), candidates.next())
            && candidate != remote
        {
            identity.remote = Some(candidate.to_owned());
            store.record(
                &session.id,
                &Record {
                    project: Some(identity),
                    ..Record::default()
                },
            )?;
            changed += 1;
        }
    }

    Ok(changed)
}

// The sessions still in the old layout, `sessions/<id>/meta.json` next to `events.jsonl`
fn old_sessions(data: &Path) -> Result<Vec<String>> {
    let dir = data.join("sessions");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.path().join("meta.json").is_file() {
            ids.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    Ok(ids)
}

// Forks are converted before the sessions they fork off, so a rerun after an interruption still finds every old parent to remap
fn convert_layout(data: &Path, store: &Store) -> Result<usize> {
    let mut metas = HashMap::new();
    for old in old_sessions(data)? {
        let path = old_dir(data, &old).join("meta.json");
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let meta: SessionMeta =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        old_events(data, &old)?;
        metas.insert(old, meta);
    }
    let mut ids = HashMap::new();
    for old in metas.keys() {
        new_id(old, &metas, &mut ids)?;
    }
    let depths = session_depths(&metas)?;
    let mut order: Vec<&String> = metas.keys().collect();
    order.sort_by_key(|old| Reverse(depths[*old]));
    for old in &order {
        let meta = &metas[*old];
        let migrated = SessionMeta {
            id: ids[*old].clone(),
            parent: meta.parent.as_ref().map(|parent| ForkPoint {
                session: ids
                    .get(&parent.session)
                    .cloned()
                    .unwrap_or_else(|| parent.session.clone()),
                event: parent.event.clone(),
            }),
            links: meta
                .links
                .iter()
                .cloned()
                .map(|mut link| {
                    store.host().clone_into(&mut link.host);
                    link
                })
                .collect(),
            ..meta.clone()
        };
        let events = old_events(data, old)?;
        if !written(store, &migrated, &events)? {
            store.create(&migrated, &events, Some(&meta.created))?;
        }
        let dir = old_dir(data, old);
        fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    }
    Ok(order.len())
}

fn old_dir(data: &Path, old: &str) -> PathBuf {
    data.join("sessions").join(old)
}

fn old_events(data: &Path, old: &str) -> Result<Vec<Event>> {
    let path = old_dir(data, old).join("events.jsonl");
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    bytes
        .split(|byte| *byte == b'\n')
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
        .map(|(number, line)| {
            serde_json::from_slice(line)
                .with_context(|| format!("parsing {} line {}", path.display(), number + 1))
        })
        .collect()
}

// Whether an earlier run already wrote the session completely and only stopped before removing the old one
fn written(store: &Store, meta: &SessionMeta, events: &[Event]) -> Result<bool> {
    if store.files(&meta.id, "records")?.is_empty() {
        return Ok(false);
    }
    let session = store.load(&meta.id)?;
    Ok(store.record_meta(&meta.id)?.created == meta.created
        && events.iter().all(|event| session.contains(&event.id))
        && meta.links.iter().all(|link| {
            session
                .meta
                .links
                .iter()
                .any(|stored| stored.is_for(&link.host, link.agent, &link.native_id))
        }))
}

#[derive(Clone, Copy)]
enum Visit {
    Unvisited,
    Visiting,
    Done,
}

// The deterministic id the session would have been created with, or one derived from its old id when no link tells
fn new_id(
    start: &str,
    metas: &HashMap<String, SessionMeta>,
    ids: &mut HashMap<String, String>,
) -> Result<()> {
    let mut pending = Vec::new();
    let mut visiting = HashSet::new();
    let mut current = Some(start);
    while let Some(old) = current {
        if ids.contains_key(old) {
            break;
        }
        if !visiting.insert(old) {
            bail!("session {old} contains a parent cycle");
        }
        pending.push(old);
        current = metas[old]
            .parent
            .as_ref()
            .map(|parent| parent.session.as_str())
            .filter(|parent| metas.contains_key(*parent));
    }
    for old in pending.into_iter().rev() {
        let meta = &metas[old];
        let id = meta.parent.as_ref().map_or_else(
            || {
                meta.links
                    .iter()
                    .find(|link| link.direction == Direction::Import && !link.native_id.is_empty())
                    .map(|link| session_id::imported(link.agent, &link.native_id))
            },
            |parent| {
                meta.links
                    .iter()
                    .find(|link| !link.native_id.is_empty())
                    .map(|link| {
                        let from = ids.get(&parent.session).unwrap_or(&parent.session);
                        session_id::forked(
                            from,
                            parent.event.as_deref(),
                            link.agent,
                            &link.native_id,
                        )
                    })
            },
        );
        ids.insert(
            old.to_owned(),
            id.unwrap_or_else(|| session_id::legacy(old)),
        );
    }
    Ok(())
}

fn session_depths(metas: &HashMap<String, SessionMeta>) -> Result<HashMap<String, usize>> {
    let mut depths: HashMap<String, usize> = HashMap::with_capacity(metas.len());
    for start in metas.keys() {
        let mut pending = Vec::new();
        let mut visiting = HashSet::new();
        let mut current = Some(start.as_str());
        while let Some(id) = current {
            if depths.contains_key(id) {
                break;
            }
            if !visiting.insert(id) {
                bail!("session {id} contains a parent cycle");
            }
            pending.push(id);
            current = metas[id]
                .parent
                .as_ref()
                .map(|parent| parent.session.as_str())
                .filter(|parent| metas.contains_key(*parent));
        }
        for id in pending.into_iter().rev() {
            let depth = metas[id]
                .parent
                .as_ref()
                .and_then(|parent| depths.get(&parent.session))
                .map_or(0, |parent_depth| parent_depth + 1);
            depths.insert(id.to_owned(), depth);
        }
    }
    Ok(depths)
}
