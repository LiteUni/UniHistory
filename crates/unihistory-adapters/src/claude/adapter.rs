use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use unihistory_core::{
    Adapter, Agent, Blobs, Cursor, Export, NativeRead, NativeSession, Source, Stamp, journal,
};

use crate::claude::parser::TranscriptParser;
use crate::claude::project_key;
use crate::claude::writer::TranscriptWriter;
use crate::support::{files, identifiers, program};

/// Sessions of [Claude Code](https://github.com/anthropics/claude-code): `projects/<project key>/<session uuid>.jsonl` under its configuration directory.
///
/// Records form a tree through `parentUuid`, read along the branch that ends at the last record, including the history before a compaction boundary.
#[derive(Debug)]
pub struct ClaudeAdapter {
    root: PathBuf,
}

impl ClaudeAdapter {
    /// An adapter for the configuration directory `root`.
    #[must_use]
    pub const fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The configuration directory: `CLAUDE_CONFIG_DIR`, or else `~/.claude`.
    ///
    /// # Errors
    ///
    /// Returns an error if `CLAUDE_CONFIG_DIR` is unset and the user's home directory cannot be determined.
    pub fn default_root() -> Result<PathBuf> {
        match files::env_dir("CLAUDE_CONFIG_DIR") {
            Some(root) => Ok(root),
            None => Ok(files::home()?.join(".claude")),
        }
    }
}

impl Source for ClaudeAdapter {
    fn agent(&self) -> Agent {
        Agent::Claude
    }

    fn discover(&self, path: Option<&Path>) -> Result<Vec<NativeSession>> {
        let root = path.unwrap_or(&self.root);
        if root.is_file() {
            return Ok(files::uuid_jsonl_session(root)?.into_iter().collect());
        }
        let mut sessions = Vec::new();
        for project in files::read_dir(&root.join("projects"))? {
            for file in files::read_dir(&project)? {
                if let Some(session) = files::uuid_jsonl_session(&file)? {
                    sessions.push(session);
                }
            }
        }
        Ok(sessions)
    }

    fn read(
        &self,
        session: &NativeSession,
        cursor: Option<&Cursor>,
        blobs: &Blobs,
    ) -> Result<NativeRead> {
        journal::read(&session.path, cursor, |_| TranscriptParser::new(blobs))
    }

    fn memory_dir(&self, cwd: &Path) -> Option<PathBuf> {
        Some(
            self.root
                .join("projects")
                .join(project_key::from_cwd(&cwd.to_string_lossy()))
                .join("memory"),
        )
    }
}

impl Adapter for ClaudeAdapter {
    fn writer_version(&self) -> u32 {
        1
    }

    fn write(&self, export: &Export<'_>, blobs: &Blobs) -> Result<NativeSession> {
        let id = identifiers::session_v4(export.seed).to_string();
        let cwd = export.cwd.to_string_lossy();
        let path = self
            .root
            .join("projects")
            .join(project_key::from_cwd(&cwd))
            .join(format!("{id}.jsonl"));
        let mut writer = TranscriptWriter::new(blobs, export.models, &id, &cwd);
        writer.push_events(export.events)?;
        if let Some(title) = export.title {
            writer.push_title(title);
        }
        files::create_new(&path, writer.finish().as_bytes())?;
        Ok(NativeSession {
            id,
            stamp: Stamp::of(&path)?,
            path,
            title: None,
        })
    }

    fn remove(&self, session: &NativeSession) -> Result<()> {
        files::remove_file(&session.path)
    }

    fn resume_command(&self, session: &NativeSession, cwd: &Path) -> Command {
        let mut command = program::command("claude");
        command.arg("--resume").arg(&session.id).current_dir(cwd);
        command
    }
}
