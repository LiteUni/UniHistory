use std::path::Path;

use anyhow::{Result, bail};
use baton_bundle::Contents;
use baton_core::Baton;

use crate::resolve;

pub(crate) fn run(
    baton: &mut Baton,
    queries: &[String],
    cwd: Option<&Path>,
    output: &Path,
    contents: &Contents,
) -> Result<()> {
    let mut sessions = Vec::with_capacity(queries.len());
    for query in queries {
        sessions.push(resolve::session_id(baton, query)?);
    }
    if let Some(cwd) = cwd {
        let listed = baton.index.list(Some(&cwd.to_string_lossy()), None)?;
        if listed.is_empty() {
            bail!("no session ran in {}", cwd.display());
        }
        sessions.extend(listed.into_iter().map(|summary| summary.id));
    }
    baton_bundle::pack(baton, &sessions, output, contents)?;
    for session in sessions {
        println!("{session}");
    }
    Ok(())
}
