use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;
use unihistory_bundle::Destination;
use unihistory_core::{Agent, ImportOutcome, UniHistory};

use super::materialize;

pub(crate) fn run(
    unihistory: &mut UniHistory,
    file: &Path,
    destination: &Destination<'_>,
    agents: &[Agent],
    backup: Option<&Path>,
    path: Option<&Path>,
) -> Result<()> {
    let targets = materialize::validate_targets(agents, backup, path)?;
    let unpacked = unihistory_bundle::unpack(unihistory, file, destination)?;
    if let (Some(workspace), Some(packed_at)) = (&unpacked.workspace, &unpacked.packed_at) {
        println!("restored {}  from {packed_at}", workspace.display());
    }
    if let Some(branch) = &unpacked.renamed_branch {
        println!("branch   {branch}");
    }
    for memory in &unpacked.memory {
        println!("memory   {}", memory.display());
    }
    let mut session_ids = HashSet::with_capacity(unpacked.sessions.len());
    for (id, outcome) in unpacked.sessions {
        match outcome {
            ImportOutcome::Created { session } => {
                println!("new     {session}");
                session_ids.insert(session);
            }
            ImportOutcome::Appended { session, events } => {
                println!("update  {session}  +{events}");
                session_ids.insert(session);
            }
            ImportOutcome::Forked {
                session,
                from,
                events,
            } => {
                println!("fork    {session}  from {from}  +{events}");
                session_ids.insert(session);
            }
            ImportOutcome::Unchanged => {
                println!("same    {id}");
                session_ids.insert(id);
            }
        }
    }
    if !targets.is_empty() {
        materialize::materialize_targets(unihistory, targets, Some(&session_ids))?;
    }
    Ok(())
}
