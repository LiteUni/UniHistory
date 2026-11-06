use std::path::Path;

use anyhow::Result;
use baton_core::{Baton, ImportOutcome};

pub(crate) fn run(baton: &mut Baton, file: &Path) -> Result<()> {
    for (id, outcome) in baton_bundle::unpack(baton, file)? {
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
