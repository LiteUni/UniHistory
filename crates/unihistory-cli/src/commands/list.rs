use std::path::Path;

use anyhow::Result;
use unihistory_core::{Agent, UniHistory};

use crate::render;

pub(crate) fn run(unihistory: &UniHistory, cwd: Option<&Path>, agent: Option<Agent>) -> Result<()> {
    let cwd = cwd.map(Path::to_string_lossy);
    for summary in unihistory.index.list(cwd.as_deref(), agent)? {
        let label = summary.title.or(summary.cwd).unwrap_or_else(|| "-".into());
        let branches = if summary.alternate_branches { " *" } else { "" };
        println!(
            "{}  {}  {:>5}  {:<14}  {label}{branches}",
            summary.id,
            render::minute(&summary.updated),
            summary.events,
            summary.agents.join(",")
        );
    }
    Ok(())
}
