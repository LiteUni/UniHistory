use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use unihistory_adapter_support::{files, identifiers, program};
use unihistory_core::{
    Adapter, Agent, Blobs, Cursor, Export, NativeRead, NativeSession, Source, Stamp, journal,
};

use crate::parser::RecordParser;
use crate::writer::RecordWriter;

/// Chats of [Qwen Code](https://github.com/QwenLM/qwen-code): `projects/<dashed project path>/chats/<session uuid>.jsonl` under its runtime directory.
///
/// Records form a tree through `parentUuid`, read along the branch that ends at the last record; a rewind starts a new branch.
#[derive(Debug)]
pub struct QwenAdapter {
    root: PathBuf,
}

impl QwenAdapter {
    /// An adapter for the Qwen Code runtime directory `root`.
    #[must_use]
    pub const fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The runtime directory: `QWEN_RUNTIME_DIR`, or else `QWEN_HOME`, or else `~/.qwen`.
    ///
    /// # Errors
    ///
    /// Returns an error if neither environment variable is set and the home directory cannot be determined.
    pub fn default_root() -> Result<PathBuf> {
        if let Some(root) =
            files::env_dir("QWEN_RUNTIME_DIR").or_else(|| files::env_dir("QWEN_HOME"))
        {
            return Ok(root);
        }
        Ok(files::home()?.join(".qwen"))
    }

    // Qwen names a project directory after its dashed path, lowercased on Windows.
    fn bucket(cwd: &str) -> String {
        if cfg!(windows) {
            files::dashed(&cwd.to_lowercase())
        } else {
            files::dashed(cwd)
        }
    }
}

impl Source for QwenAdapter {
    fn agent(&self) -> Agent {
        Agent::Qwen
    }

    fn discover(&self, path: Option<&Path>) -> Result<Vec<NativeSession>> {
        let root = path.unwrap_or(&self.root);
        if root.is_file() {
            return Ok(files::uuid_jsonl_session(root)?.into_iter().collect());
        }
        let mut sessions = Vec::new();
        for project in files::read_dir(&root.join("projects"))? {
            for file in files::read_dir(&project.join("chats"))? {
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
        journal::read(&session.path, cursor, |_| RecordParser::new(blobs))
    }
}

impl Adapter for QwenAdapter {
    // Qwen resumes a chat only in the directory its first record names, and only by a version 4 UUID.
    fn write(&self, export: &Export<'_>, blobs: &Blobs) -> Result<NativeSession> {
        let id = identifiers::session_v4(export.seed).to_string();
        let cwd = export.cwd.to_string_lossy();
        let path = self
            .root
            .join("projects")
            .join(Self::bucket(&cwd))
            .join("chats")
            .join(format!("{id}.jsonl"));
        let mut writer = RecordWriter::new(blobs, &id, &cwd);
        writer.push_events(export.events)?;
        if let Some(title) = export.title {
            let timestamp = export
                .events
                .last()
                .map_or(export.created, |event| &event.timestamp);
            writer.push_title(timestamp, title);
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
        let mut command = program::command("qwen");
        command.arg("--resume").arg(&session.id).current_dir(cwd);
        command
    }
}
