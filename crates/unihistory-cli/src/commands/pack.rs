use std::collections::HashSet;
use std::path::Path;

use anyhow::{Result, bail};
use unihistory_bundle::Contents;
use unihistory_core::UniHistory;

use super::import;
use crate::resolve;

pub(crate) fn run(
    unihistory: &mut UniHistory,
    queries: &[String],
    cwd: Option<&Path>,
    import_first: bool,
    output: &Path,
    contents: &Contents,
) -> Result<()> {
    if import_first && output.symlink_metadata().is_ok() {
        bail!("{} already exists", output.display());
    }
    if import_first {
        import::import_quiet(unihistory)?;
    }
    let mut seen_queries = HashSet::with_capacity(queries.len());
    let mut seen = HashSet::new();
    let mut sessions = Vec::with_capacity(queries.len());
    for query in queries {
        if !seen_queries.insert(query.as_str()) {
            continue;
        }
        let id = resolve::session_id(unihistory, query)?;
        if seen.insert(id.clone()) {
            sessions.push(id);
        }
    }
    let default_cwd = (queries.is_empty() && cwd.is_none())
        .then(|| resolve::directory("."))
        .transpose()?;
    if let Some(folder) = cwd.or(default_cwd.as_deref()) {
        let listed = unihistory.index.list_subtree(folder, None)?;
        if listed.is_empty() {
            bail!("no session ran in {}", folder.display());
        }
        for summary in listed {
            if seen.insert(summary.id.clone()) {
                sessions.push(summary.id);
            }
        }
    }
    unihistory_bundle::pack(unihistory, &sessions, output, contents)?;
    for session in sessions {
        println!("{session}");
    }
    Ok(())
}
