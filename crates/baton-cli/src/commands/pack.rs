use std::path::Path;

use anyhow::Result;
use baton_bundle::Contents;
use baton_core::Baton;

use crate::resolve;

pub(crate) fn run(
    baton: &mut Baton,
    queries: &[String],
    output: &Path,
    contents: &Contents,
) -> Result<()> {
    let mut sessions = Vec::with_capacity(queries.len());
    for query in queries {
        sessions.push(resolve::session_id(baton, query)?);
    }
    baton_bundle::pack(baton, &sessions, output, contents)?;
    for session in sessions {
        println!("{session}");
    }
    Ok(())
}
