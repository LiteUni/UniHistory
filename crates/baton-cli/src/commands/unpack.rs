use std::path::Path;

use anyhow::Result;
use baton_bundle::Destination;
use baton_core::{Baton, ImportOutcome};

pub(crate) fn run(baton: &mut Baton, file: &Path, destination: &Destination) -> Result<()> {
    let unpacked = baton_bundle::unpack(baton, file, destination)?;
    if let (Some(workspace), Some(packed_at)) = (&unpacked.workspace, &unpacked.packed_at) {
        println!("restored {}  from {packed_at}", workspace.display());
    }
    if let Some(branch) = &unpacked.renamed_branch {
        println!("branch   {branch}");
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
