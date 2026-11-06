use std::path::Path;

use anyhow::Result;
use baton_core::{Baton, ImportOutcome};

pub(crate) fn run(
    baton: &mut Baton,
    file: &Path,
    into: Option<&Path>,
    sessions_only: bool,
) -> Result<()> {
    let unpacked = baton_bundle::unpack(baton, file, into, sessions_only)?;
    if let Some(workspace) = &unpacked.workspace {
        println!("restored {}", workspace.display());
    }
    for memory in &unpacked.memory {
        println!("memory   {}", memory.display());
    }
    for (id, outcome) in unpacked.sessions {
        match outcome {
            ImportOutcome::Created { session } => println!("new     {session}"),
            ImportOutcome::Appended { session, events } => {
                println!("update  {session}  +{events}")
            }
            ImportOutcome::Forked {
                session,
                from,
                events,
            } => println!("fork    {session}  from {from}  +{events}"),
            ImportOutcome::Unchanged => println!("same    {id}"),
        }
    }
    Ok(())
}
