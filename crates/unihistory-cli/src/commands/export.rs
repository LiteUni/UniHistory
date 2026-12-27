use std::path::Path;

use anyhow::{Result, bail};
#[cfg(feature = "afterchat")]
use unihistory_adapters::AfterchatAdapter;
use unihistory_adapters::{Paseo, PaseoAgent, RikkahubAdapter};
use unihistory_core::{Adapter, Agent, Direction, Exported, SessionMeta, UniHistory};

use super::import;
use crate::resolve;

// RikkaHub keeps its conversations on the phone and AfterChat stores them in exported files or archives, so unihistory takes the target path on the command line.
pub(crate) fn adapter(
    agent: Agent,
    backup: Option<&Path>,
    path: Option<&Path>,
) -> Result<Box<dyn Adapter>> {
    if backup.is_some() && agent != Agent::Rikkahub {
        bail!("--backup is only valid with rikkahub");
    }
    if path.is_some() && agent != Agent::Afterchat {
        bail!("--path is only valid with afterchat");
    }
    match agent {
        Agent::Rikkahub => {
            let Some(backup) = backup else {
                bail!("--backup is required with rikkahub");
            };
            Ok(Box::new(RikkahubAdapter::new(Some(backup.to_path_buf()))))
        }
        #[cfg(feature = "afterchat")]
        Agent::Afterchat => {
            let Some(path) = path else {
                bail!("--path is required with afterchat");
            };
            Ok(Box::new(AfterchatAdapter::new(Some(path.to_path_buf()))))
        }
        #[cfg(not(feature = "afterchat"))]
        Agent::Afterchat => bail!(
            "afterchat support is disabled in this build; rebuild with the `afterchat` Cargo feature"
        ),
        _ => unihistory_adapters::adapter(agent),
    }
}

fn paseo_provider(agent: Agent, provider: Option<Agent>) -> Result<Option<Agent>> {
    match (agent, provider) {
        (Agent::Paseo, Some(provider)) if Paseo::supports(provider) => Ok(Some(provider)),
        (Agent::Paseo, Some(_)) => {
            bail!("Paseo supports providers claude, codex, opencode, pi and omp")
        }
        (Agent::Paseo, None) => bail!("--provider is required with paseo"),
        (_, Some(_)) => bail!("--provider is only valid with paseo"),
        (_, None) => Ok(None),
    }
}

// The Paseo provider and the adapter writing the export, checked before resolving the session, which may import it.
pub(crate) fn destination(
    agent: Agent,
    provider: Option<Agent>,
    backup: Option<&Path>,
    path: Option<&Path>,
) -> Result<(Option<Agent>, Box<dyn Adapter>)> {
    if path.is_some() && agent != Agent::Afterchat {
        bail!("--path is only valid with afterchat");
    }
    let provider = paseo_provider(agent, provider)?;
    let adapter = adapter(provider.unwrap_or(agent), backup, path)?;

    Ok((provider, adapter))
}

// Links the session to the Paseo agent of its exported provider session, registering one when Paseo has none, and returns the agent id.
pub(crate) fn register(
    unihistory: &UniHistory,
    paseo: &Paseo,
    registrations: &[PaseoAgent],
    session: &SessionMeta,
    provider: Agent,
    exported: &Exported,
) -> Result<String> {
    let handle = Paseo::handle(provider, &exported.native);
    let created;
    let (registration, direction) = if let Some(registration) = registrations
        .iter()
        .find(|registration| registration.provider == provider && registration.handle == handle)
    {
        (registration, Direction::Import)
    } else {
        let id = paseo.register(
            provider,
            &exported.native,
            &exported.cwd,
            session.title.as_deref(),
        )?;
        created = paseo.record(&id)?;
        (&created, Direction::Export)
    };
    import::link_registration(
        unihistory,
        paseo,
        session,
        registration,
        exported.native.id.clone(),
        direction,
        None,
    )?;

    Ok(registration.id.clone())
}

pub(crate) fn run(
    unihistory: &UniHistory,
    query: &str,
    agent: Agent,
    provider: Option<Agent>,
    backup: Option<&Path>,
    path: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<()> {
    let (provider, adapter) = destination(agent, provider, backup, path)?;
    let session = resolve::session_id(unihistory, query)?;
    let exported = unihistory.export(&session, adapter.as_ref(), cwd)?;
    let Some(provider) = provider else {
        println!("{}", exported.native.id);
        return Ok(());
    };
    let paseo = Paseo::open(Paseo::default_home()?)?;
    if !paseo.available() {
        eprintln!("unihistory: paseo daemon is not running; skipping registration");
        println!("{}", exported.native.id);
        return Ok(());
    }
    let registrations = paseo.discover()?.active;
    let session = unihistory.store.load(&session)?;
    println!(
        "{}",
        register(
            unihistory,
            &paseo,
            &registrations,
            &session.meta,
            provider,
            &exported,
        )?
    );

    Ok(())
}
