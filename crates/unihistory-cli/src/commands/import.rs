use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Display;
use std::fs;
use std::path::Path;

use anyhow::{Context, Error, Result, bail};
use unihistory_adapters::{Paseo, PaseoAgent};
use unihistory_core::{
    Agent, Direction, ImportOutcome, NativeSession, SessionMeta, Source, UniHistory,
};

use crate::error;

const MAX_LISTED_FAILURES: usize = 5;

#[derive(Default)]
pub(crate) struct Tally {
    created: usize,
    updated: usize,
    forked: usize,
    unchanged: usize,
    failed: usize,
    failed_subjects: Vec<String>,
    quiet: bool,
}

impl Tally {
    fn fail(&mut self, subject: impl Display, error: &Error) {
        let subject = subject.to_string();
        eprintln!("unihistory: {subject}: {}", error::format_error(error));
        if self.failed_subjects.len() < MAX_LISTED_FAILURES {
            self.failed_subjects.push(subject);
        }
        self.failed += 1;
    }

    const fn processed(&self) -> usize {
        self.created + self.updated + self.forked + self.unchanged
    }

    fn failure_summary(&self) -> Option<String> {
        if self.failed == 0 {
            return None;
        }
        let noun = if self.failed == 1 {
            "import"
        } else {
            "imports"
        };
        let subjects = if self.failed > self.failed_subjects.len() {
            format!(
                "{}, and {} more",
                self.failed_subjects.join(", "),
                self.failed - self.failed_subjects.len()
            )
        } else {
            self.failed_subjects.join(", ")
        };
        Some(format!("{} {noun} failed ({subjects})", self.failed))
    }
}

// One unreadable session or agent store is reported and skipped, so it cannot block the others, and fails the import once the rest is done.
pub(crate) fn run(
    unihistory: &mut UniHistory,
    agent: Option<Agent>,
    path: Option<&Path>,
) -> Result<()> {
    let tally = import_agents(unihistory, agent, path, false)?;
    finish(unihistory, &tally)?;
    match tally.failure_summary() {
        None => Ok(()),
        Some(summary) => bail!("{summary}"),
    }
}

/// Imports every agent without writing summary output to stdout, refreshing the index afterwards.
pub(crate) fn import_quiet(unihistory: &mut UniHistory) -> Result<()> {
    let tally = import_agents(unihistory, None, None, true)?;
    if tally.created + tally.updated + tally.forked > 0 {
        unihistory.refresh()?;
    }
    unihistory.backfill_projects()?;
    unihistory.refresh()?;
    if let Some(summary) = tally.failure_summary() {
        bail!("{summary}");
    }
    Ok(())
}

fn import_agents(
    unihistory: &mut UniHistory,
    agent: Option<Agent>,
    path: Option<&Path>,
    quiet: bool,
) -> Result<Tally> {
    // Several agents find nothing at a path that does not exist, which would hide a mistyped one.
    let agents = match (agent, path) {
        (Some(agent), path) => {
            if let Some(path) = path {
                fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
            }
            vec![agent]
        }
        (None, Some(path)) => unihistory_adapters::agents_for_path(path)?,
        (None, None) => Agent::ALL
            .into_iter()
            .filter(|&agent| unihistory_adapters::is_enabled(agent))
            .collect(),
    };
    let mut tally = Tally {
        quiet,
        ..Tally::default()
    };
    for &agent in &agents {
        let imported = if agent == Agent::Paseo {
            import_paseo(unihistory, path, &mut tally)
        } else {
            import_store(unihistory, agent, path, &mut tally)
        };
        if let Err(error) = imported {
            if agents.len() == 1 && tally.processed() == 0 && tally.failed == 0 {
                return Err(error.context(agent));
            }
            tally.fail(agent, &error);
        }
    }
    Ok(tally)
}

fn import_store(
    unihistory: &UniHistory,
    agent: Agent,
    path: Option<&Path>,
    tally: &mut Tally,
) -> Result<()> {
    let source = unihistory_adapters::source(agent)?;
    let sessions = source.discover(path)?;
    import_sessions(unihistory, &*source, &sessions, tally);

    Ok(())
}

pub(crate) fn import_sessions(
    unihistory: &UniHistory,
    source: &dyn Source,
    sessions: &[NativeSession],
    tally: &mut Tally,
) {
    for (native, outcome) in sessions.iter().zip(unihistory.import_all(source, sessions)) {
        let reference = format!("{}:{}", source.agent(), native.id);
        match outcome {
            Ok(ImportOutcome::Created { session }) => {
                tally.created += 1;
                if !tally.quiet {
                    println!("new     {session}  {reference}");
                }
            }
            Ok(ImportOutcome::Appended { session, events }) => {
                tally.updated += 1;
                if !tally.quiet {
                    println!("update  {session}  +{events}  {reference}");
                }
            }
            Ok(ImportOutcome::Forked {
                session,
                from,
                events,
            }) => {
                tally.forked += 1;
                if !tally.quiet {
                    println!("fork    {session}  from {from}  +{events}  {reference}");
                }
            }
            Ok(ImportOutcome::Unchanged) => tally.unchanged += 1,
            Err(error) => tally.fail(reference, &error),
        }
    }
}

pub(crate) fn finish(unihistory: &UniHistory, tally: &Tally) -> Result<()> {
    unihistory.backfill_projects()?;
    println!(
        "{} new, {} updated, {} forked, {} unchanged",
        tally.created, tally.updated, tally.forked, tally.unchanged
    );

    Ok(())
}

fn import_paseo(unihistory: &mut UniHistory, path: Option<&Path>, tally: &mut Tally) -> Result<()> {
    let paseo = Paseo::open(match path {
        Some(path) => path.to_path_buf(),
        None => Paseo::default_home()?,
    })?;
    import_registrations(unihistory, &paseo, &paseo.discover()?.active, tally)
}

// The sessions of a Paseo provider, by the handle Paseo knows them by.
struct Provider {
    source: Box<dyn Source>,
    natives: HashMap<String, NativeSession>,
}

impl Provider {
    fn discover(agent: Agent) -> Result<Self> {
        let source = unihistory_adapters::source(agent)?;
        let mut natives = HashMap::new();
        for native in source.discover(None)? {
            natives
                .entry(Paseo::handle(agent, &native))
                .or_insert(native);
        }

        Ok(Self { source, natives })
    }

    fn session(&self, handle: &str) -> Option<(&dyn Source, &NativeSession)> {
        let native = self.natives.get(handle)?;

        Some((self.source.as_ref(), native))
    }
}

// A provider that cannot be read is reported once, and its agents still link to sessions imported before.
pub(crate) fn import_registrations(
    unihistory: &mut UniHistory,
    paseo: &Paseo,
    registrations: &[PaseoAgent],
    tally: &mut Tally,
) -> Result<()> {
    if registrations.is_empty() {
        return Ok(());
    }
    unihistory.refresh()?;
    let mut providers = HashMap::new();
    for registration in registrations {
        let provider = match providers.entry(registration.provider) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(match Provider::discover(registration.provider) {
                Ok(provider) => Some(provider),
                Err(error) => {
                    tally.fail(registration.provider, &error);
                    None
                }
            }),
        };
        let native = provider
            .as_ref()
            .and_then(|provider| provider.session(&registration.handle));
        if let Err(error) = import_wrapped(unihistory, paseo, registration, native, tally) {
            tally.fail(format_args!("paseo:{}", registration.id), &error);
        }
    }
    unihistory.refresh()
}

// Imports one Paseo agent, failing on any error, and returns the session it is linked to.
pub(crate) fn import_registration(
    unihistory: &UniHistory,
    paseo: &Paseo,
    registration: &PaseoAgent,
) -> Result<Option<String>> {
    let provider = Provider::discover(registration.provider)?;
    let native = provider.session(&registration.handle);
    import_wrapped(
        unihistory,
        paseo,
        registration,
        native,
        &mut Tally::default(),
    )
}

// Imports the provider session a Paseo agent wraps, or finds the session holding it when the provider session is gone, and links the agent there.
fn import_wrapped(
    unihistory: &UniHistory,
    paseo: &Paseo,
    registration: &PaseoAgent,
    native: Option<(&dyn Source, &NativeSession)>,
    tally: &mut Tally,
) -> Result<Option<String>> {
    let provider = registration.provider;
    let linked = match native {
        Some((source, native)) => {
            let session = match unihistory.import(source, native)? {
                ImportOutcome::Created { session } => {
                    tally.created += 1;
                    Some(session)
                }
                ImportOutcome::Appended { session, .. } => {
                    tally.updated += 1;
                    Some(session)
                }
                ImportOutcome::Forked { session, .. } => {
                    tally.forked += 1;
                    Some(session)
                }
                ImportOutcome::Unchanged => {
                    tally.unchanged += 1;
                    unihistory
                        .index
                        .linked_session_any_host(Some(provider), &native.id)?
                }
            };
            session.map(|session| (session, native.id.clone()))
        }
        None => wrapped_session(unihistory, registration)?,
    };
    let Some((session, native_id)) = linked else {
        return Ok(None);
    };
    let meta = unihistory.store.load(&session)?.meta;
    link_registration(
        unihistory,
        paseo,
        &meta,
        registration,
        native_id,
        Direction::Import,
        registration.title.clone(),
    )?;

    Ok(Some(session))
}

// The session holding the provider session a Paseo agent wraps, with that provider session's id, found through links so it may be gone.
pub(crate) fn wrapped_session(
    unihistory: &UniHistory,
    registration: &PaseoAgent,
) -> Result<Option<(String, String)>> {
    let provider = registration.provider;
    if matches!(provider, Agent::Pi | Agent::Omp) {
        return unihistory
            .index
            .linked_file(provider, Path::new(&registration.handle));
    }
    let session = match unihistory
        .index
        .linked_session_any_host(Some(provider), &registration.handle)?
    {
        Some(session) => Some(session),
        None => unihistory
            .index
            .linked_session_any_host(None, &registration.handle)?,
    };

    Ok(session.map(|session| (session, registration.handle.clone())))
}

// A session keeps the direction it already links a Paseo agent with, so a registration unihistory made stays one it may delete.
pub(crate) fn link_registration(
    unihistory: &UniHistory,
    paseo: &Paseo,
    session: &SessionMeta,
    registration: &PaseoAgent,
    native_id: String,
    direction: Direction,
    title: Option<String>,
) -> Result<()> {
    let direction = session
        .links
        .iter()
        .find(|link| {
            link.host == unihistory.host()
                && link.agent == Agent::Paseo
                && link.native_id == registration.id
        })
        .map_or(direction, |link| link.direction);
    unihistory.record_link(
        &session.id,
        paseo.link(unihistory.host(), registration, native_id, direction),
        title,
    )
}
