use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Result, bail};
use unihistory_adapters::{Paseo, PaseoAgent, PaseoAgents};
use unihistory_core::{
    Adapter, Agent, Direction, Exported, Link, Materialized, NativeSession, Session, UniHistory,
    materialization_cwd,
};

use super::{export, import};
use crate::error;

pub(crate) enum Target {
    Adapter(Box<dyn Adapter>),
    // Paseo keeps no sessions of its own and writes through the adapters of its providers.
    Paseo(Paseo),
}

pub(crate) fn run(
    unihistory: &mut UniHistory,
    agents: &[Agent],
    backup: Option<&Path>,
    path: Option<&Path>,
) -> Result<()> {
    let targets = validate_targets(agents, backup, path)?;
    materialize_targets(unihistory, targets, None)
}

/// Validates and initializes target adapters before any write or bundle unpack happens.
pub(crate) fn validate_targets(
    agents: &[Agent],
    backup: Option<&Path>,
    path: Option<&Path>,
) -> Result<Vec<Target>> {
    if backup.is_some() && !agents.contains(&Agent::Rikkahub) {
        bail!("--backup is only valid with rikkahub");
    }
    if path.is_some() && !agents.contains(&Agent::Afterchat) {
        bail!("--path is only valid with afterchat");
    }
    if agents.contains(&Agent::Afterchat) && unihistory_adapters::is_enabled(Agent::Afterchat) {
        let Some(path) = path else {
            bail!("--path is required with afterchat");
        };
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            bail!(
                "materializing into afterchat requires a .zip archive or a directory, not a single .md file"
            );
        }
    }
    // Every target is set up before any is written, so a missing option fails the whole command.
    let mut targets = Vec::new();
    for (position, &agent) in agents.iter().enumerate() {
        if agents[..position].contains(&agent) {
            continue;
        }
        targets.push(match agent {
            Agent::Paseo => Target::Paseo(Paseo::open(Paseo::default_home()?)?),
            _ => Target::Adapter(export::adapter(
                agent,
                backup.filter(|_| agent == Agent::Rikkahub),
                path.filter(|_| agent == Agent::Afterchat),
            )?),
        });
    }
    Ok(targets)
}

pub(crate) fn materialize_targets(
    unihistory: &mut UniHistory,
    targets: Vec<Target>,
    sessions: Option<&HashSet<String>>,
) -> Result<()> {
    for target in targets {
        match target {
            Target::Adapter(adapter) => materialize_agent(unihistory, adapter.as_ref(), sessions)?,
            Target::Paseo(paseo) => materialize_paseo(unihistory, &paseo, sessions)?,
        }
    }
    Ok(())
}

fn materialize_agent(
    unihistory: &mut UniHistory,
    adapter: &dyn Adapter,
    sessions: Option<&HashSet<String>>,
) -> Result<()> {
    let agent = adapter.agent();
    let natives = match adapter.discover(None) {
        Ok(natives) => natives,
        // The backup or export path was named on the command line, so one that cannot be read fails the command.
        Err(error) if matches!(agent, Agent::Rikkahub | Agent::Afterchat) => return Err(error),
        Err(error) => {
            eprintln!("unihistory: {agent}: {}", error::format_error(&error));
            return Ok(());
        }
    };
    let mut tally = import::Tally::default();
    match sessions {
        None => {
            import::import_sessions(unihistory, adapter, &natives, &mut tally);
            import::finish(unihistory, &tally)?;
            unihistory.refresh()?;
        }
        Some(selected) => {
            let relevant = relevant_natives(unihistory, agent, &natives, selected)?;
            if !relevant.is_empty() {
                import::import_sessions(unihistory, adapter, &relevant, &mut tally);
                import::finish(unihistory, &tally)?;
                unihistory.refresh()?;
            }
        }
    }
    // Whoever registered them, Paseo agents keep opening the provider sessions they point at.
    let protected = if Paseo::supports(agent) {
        wrapped_natives(
            agent,
            &natives,
            &Paseo::open(Paseo::default_home()?)?.discover()?,
        )
    } else {
        HashSet::new()
    };
    report(
        agent,
        &unihistory.materialize(adapter, &natives, sessions, &protected)?,
    );
    Ok(())
}

fn relevant_natives(
    unihistory: &UniHistory,
    agent: Agent,
    natives: &[NativeSession],
    selected: &HashSet<String>,
) -> Result<Vec<NativeSession>> {
    let mut relevant = Vec::new();
    for native in natives {
        if unihistory
            .index
            .linked_session_any_host(Some(agent), &native.id)?
            .is_some_and(|id| selected.contains(&id))
        {
            relevant.push(native.clone());
        }
    }
    Ok(relevant)
}

// Restores every session that was a Paseo agent under each of its providers Paseo has turned on, except where an archived agent holds it; without a running daemon only the provider sessions are written.
fn materialize_paseo(
    unihistory: &mut UniHistory,
    paseo: &Paseo,
    sessions: Option<&HashSet<String>>,
) -> Result<()> {
    let agents = paseo.discover()?;
    let mut tally = import::Tally::default();
    let mut imported_any = false;
    match sessions {
        None => {
            import::import_registrations(unihistory, paseo, &agents.active, &mut tally)?;
            imported_any = true;
        }
        Some(selected) => {
            let mut relevant = Vec::new();
            for registration in &agents.active {
                let linked = unihistory
                    .index
                    .linked_session_any_host(Some(Agent::Paseo), &registration.id)?
                    .is_some_and(|id| selected.contains(&id))
                    || import::wrapped_session(unihistory, registration)?
                        .is_some_and(|(id, _)| selected.contains(&id));
                if linked {
                    relevant.push(registration.clone());
                }
            }
            if !relevant.is_empty() {
                import::import_registrations(unihistory, paseo, &relevant, &mut tally)?;
                imported_any = true;
            }
        }
    }
    let mut groups: HashMap<Agent, HashSet<String>> = HashMap::new();
    for (id, link) in unihistory.registry_sessions(Agent::Paseo)? {
        if sessions.is_some_and(|selected| !selected.contains(&id)) {
            continue;
        }
        if let Some(provider) = link.provider
            && paseo.providers().contains(&provider.agent)
        {
            groups.entry(provider.agent).or_default().insert(id);
        }
    }
    let mut discovered = Vec::new();
    for (provider, ids) in groups {
        let adapter = unihistory_adapters::adapter(provider)?;
        match adapter.discover(None) {
            Ok(natives) => {
                if sessions.is_none() {
                    import::import_sessions(unihistory, adapter.as_ref(), &natives, &mut tally);
                    imported_any = true;
                } else {
                    let relevant = relevant_natives(unihistory, provider, &natives, &ids)?;
                    if !relevant.is_empty() {
                        import::import_sessions(
                            unihistory,
                            adapter.as_ref(),
                            &relevant,
                            &mut tally,
                        );
                        imported_any = true;
                    }
                }
                discovered.push((adapter, natives, ids));
            }
            Err(error) => eprintln!("unihistory: {provider}: {}", error::format_error(&error)),
        }
    }
    if imported_any {
        import::finish(unihistory, &tally)?;
        unihistory.refresh()?;
    }
    let available = paseo.available();
    if !available {
        eprintln!("unihistory: paseo daemon is not running; skipping registration and deletion");
    }
    let mut summary = Materialized::default();
    for (adapter, natives, mut ids) in discovered {
        // Registering its provider session again makes Paseo restore an archived agent.
        for agent in agents
            .inactive
            .iter()
            .filter(|agent| agent.provider == adapter.agent())
        {
            if let Some(session) = held_session(unihistory, agent)? {
                ids.remove(&session);
            }
        }
        let protected = wrapped_natives(adapter.agent(), &natives, &agents);
        summary += unihistory.materialize(adapter.as_ref(), &natives, Some(&ids), &protected)?;
        unihistory.refresh()?;
        if available {
            replace_registrations(unihistory, paseo, adapter.as_ref(), &ids, &mut summary)?;
        }
    }
    report(Agent::Paseo, &summary);
    Ok(())
}

// The session an inactive Paseo agent holds: the one linked to it, or else the one holding its provider session.
fn held_session(unihistory: &UniHistory, agent: &PaseoAgent) -> Result<Option<String>> {
    match unihistory
        .index
        .linked_session_any_host(Some(Agent::Paseo), &agent.id)?
    {
        Some(session) => Ok(Some(session)),
        None => Ok(import::wrapped_session(unihistory, agent)?.map(|(session, _)| session)),
    }
}

// Registers the provider session each session was just materialized to, and only once Paseo holds that registration deletes the ones unihistory made for older provider sessions, whose sessions materializing then removes unless another Paseo agent opens them.
fn replace_registrations(
    unihistory: &mut UniHistory,
    paseo: &Paseo,
    adapter: &dyn Adapter,
    ids: &HashSet<String>,
    summary: &mut Materialized,
) -> Result<()> {
    let provider = adapter.agent();
    let natives = adapter.discover(None)?;
    let natives_by_id: HashMap<&str, &NativeSession> = natives
        .iter()
        .map(|native| (native.id.as_str(), native))
        .collect();
    let agents = paseo.discover()?;
    let mut unregistered = HashSet::new();
    for id in ids {
        let session = unihistory.store.load(id)?;
        let Some(current) = current_native(unihistory, &session, provider, &natives_by_id)? else {
            continue;
        };
        let exported = Exported {
            native: current.clone(),
            cwd: materialization_cwd(&session)?,
        };
        if let Err(error) = export::register(
            unihistory,
            paseo,
            &agents.active,
            &session.meta,
            provider,
            &exported,
        ) {
            summary.warnings.push(format!("{id}: {error:#}"));
            continue;
        }
        for link in &session.meta.links {
            let unregistering = obsolete_registration(
                unihistory,
                adapter,
                &session,
                link,
                current,
                &natives_by_id,
                &agents.active,
            )
            .and_then(|obsolete| {
                if obsolete {
                    paseo.delete(&link.native_id)?;
                }
                Ok(obsolete)
            });
            match unregistering {
                Ok(true) => {
                    let mut removed = link.clone();
                    removed.removed = true;
                    unihistory.record_link(id, removed, None)?;
                    unregistered.insert(id.clone());
                }
                Ok(false) => {}
                Err(error) => summary
                    .warnings
                    .push(format!("{}: {error:#}", link.native_id)),
            }
        }
    }
    if unregistered.is_empty() {
        return Ok(());
    }
    unihistory.refresh()?;
    let protected = wrapped_natives(provider, &natives, &paseo.discover()?);
    let pruned = unihistory.materialize(adapter, &natives, Some(&unregistered), &protected)?;
    summary.removed += pruned.removed;
    summary.warnings.extend(pruned.warnings);
    unihistory.refresh()
}

// The provider session materializing left at the active leaf: the newest one linked, when it was exported at that leaf or the leaf came from it.
fn current_native<'a>(
    unihistory: &UniHistory,
    session: &Session,
    provider: Agent,
    natives: &HashMap<&str, &'a NativeSession>,
) -> Result<Option<&'a NativeSession>> {
    let Some(newest) = unihistory.index.latest_native(&session.meta.id, provider)? else {
        return Ok(None);
    };
    let path = session.path();
    let (Some(native), Some(leaf)) = (natives.get(newest.as_str()).copied(), path.last()) else {
        return Ok(None);
    };
    let holds_leaf = leaf
        .origin
        .as_ref()
        .is_some_and(|origin| origin.agent == provider && origin.native_id == newest)
        || session.meta.links.iter().any(|link| {
            link.host == unihistory.host()
                && link.agent == provider
                && link.native_id == newest
                && link.direction == Direction::Export
                && link.exported_leaf.as_deref() == Some(leaf.id.as_str())
        });

    Ok(holds_leaf.then_some(native))
}

// Whether a Paseo agent unihistory registered for an older provider session can go: Paseo still points it at that provider session, the index gives this session both, and nothing was added to the provider session since unihistory wrote it.
fn obsolete_registration(
    unihistory: &UniHistory,
    adapter: &dyn Adapter,
    session: &Session,
    link: &Link,
    current: &NativeSession,
    natives: &HashMap<&str, &NativeSession>,
    registrations: &[PaseoAgent],
) -> Result<bool> {
    let provider = adapter.agent();
    let Some(wrapped) = &link.provider else {
        return Ok(false);
    };
    if link.host != unihistory.host()
        || link.agent != Agent::Paseo
        || link.direction != Direction::Export
        || wrapped.agent != provider
        || wrapped.native_id == current.id
    {
        return Ok(false);
    }
    let Some(native) = natives.get(wrapped.native_id.as_str()).copied() else {
        return Ok(false);
    };
    let handle = Paseo::handle(provider, native);
    let id = session.meta.id.as_str();
    if !registrations.iter().any(|registration| {
        registration.id == link.native_id
            && registration.provider == provider
            && registration.handle == handle
    }) || unihistory
        .index
        .linked_session(Agent::Paseo, &link.native_id)?
        .as_deref()
        != Some(id)
        || unihistory
            .index
            .linked_session(provider, &native.id)?
            .as_deref()
            != Some(id)
    {
        return Ok(false);
    }
    let native_link = session
        .meta
        .links
        .iter()
        .find(|candidate| {
            candidate.host == link.host
                && candidate.agent == provider
                && candidate.native_id == native.id
        })
        .expect("indexed native link exists");

    unihistory.untouched_export(adapter, native_link, native)
}

// The provider sessions Paseo agents point at, including inactive agents Paseo can open again.
fn wrapped_natives(
    provider: Agent,
    natives: &[NativeSession],
    agents: &PaseoAgents,
) -> HashSet<String> {
    let handles: HashSet<&str> = agents
        .active
        .iter()
        .chain(&agents.inactive)
        .filter(|agent| agent.provider == provider)
        .map(|agent| agent.handle.as_str())
        .collect();
    natives
        .iter()
        .filter(|native| handles.contains(Paseo::handle(provider, native).as_str()))
        .map(|native| native.id.clone())
        .collect()
}

fn report(agent: Agent, summary: &Materialized) {
    for warning in &summary.warnings {
        eprintln!("unihistory: {agent}: {warning}");
    }
    println!(
        "{agent}: {} exported, {} refreshed, {} removed, {} up to date, {} skipped",
        summary.exported, summary.refreshed, summary.removed, summary.up_to_date, summary.skipped
    );
}
