use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};
use rusqlite::{TransactionBehavior, params};
use unihistory_adapter_support::model::UNKNOWN;
use unihistory_adapter_support::{files, identifiers, program, sqlite};
use unihistory_core::{
    Adapter, Agent, Blobs, Cursor, Export, Info, NativeRead, NativeSession, Progress, Source, time,
};

use crate::parser::{self, Node};
use crate::writer;

// The main chain from its root to the tip `?2`; retries, edits and subagents leave other trees in the forest.
const CHAIN: &str = "
WITH RECURSIVE chain(node_id, parent_node_id, chat_message, created_at, metadata, depth) AS (
  SELECT node_id, parent_node_id, chat_message, created_at, metadata, 0
  FROM message_nodes WHERE session_id = ?1 AND node_id = ?2
  UNION ALL
  SELECT m.node_id, m.parent_node_id, m.chat_message, m.created_at, m.metadata, c.depth + 1
  FROM chain c JOIN message_nodes m ON m.session_id = ?1 AND m.node_id = c.parent_node_id
  WHERE c.depth < 100000
)
SELECT node_id, chat_message, created_at, json_extract(metadata, '$.summarized_from') IS NOT NULL
FROM chain ORDER BY depth DESC";

/// Sessions of [Devin CLI](https://docs.devin.ai/cli): rows of its SQLite database `sessions.db`, read and inserted directly.
///
/// The messages of a session form a forest whose active conversation is the chain ending at the session's `main_chain_id`.
#[derive(Debug)]
pub struct DevinAdapter {
    db: PathBuf,
}

impl DevinAdapter {
    /// An adapter for the Devin session database `db`.
    #[must_use]
    pub const fn new(db: PathBuf) -> Self {
        Self { db }
    }

    /// The session database: `sessions.db` in `DEVIN_SESSIONS_DIR`, or else in `devin/cli` under `XDG_DATA_HOME` or `~/.local/share`, or under `%APPDATA%` on Windows.
    ///
    /// # Errors
    ///
    /// Returns an error if `DEVIN_SESSIONS_DIR` is unset and the platform data directory cannot be located.
    pub fn default_db() -> Result<PathBuf> {
        if let Some(dir) = files::env_dir("DEVIN_SESSIONS_DIR") {
            return Ok(dir.join("sessions.db"));
        }
        let data = if cfg!(windows) {
            files::roaming_app_data()?
        } else {
            files::xdg_data_home()?
        };
        Ok(data.join("devin").join("cli").join("sessions.db"))
    }
}

impl Source for DevinAdapter {
    fn agent(&self) -> Agent {
        Agent::Devin
    }

    fn discover(&self, path: Option<&Path>) -> Result<Vec<NativeSession>> {
        let db = sqlite::resolve_path(path, &self.db, "sessions.db");
        if !db.is_file() {
            return Ok(Vec::new());
        }
        let connection = sqlite::open_read_only(&db)?;
        // Hidden sessions belong to helper agents such as the summarizer.
        let mut statement = connection.prepare(
            "SELECT s.id, s.title FROM sessions s WHERE s.hidden = 0 AND s.main_chain_id IS NOT NULL",
        )?;
        let stamp = sqlite::stamp(&db)?;
        let rows = statement.query_map([], |row| {
            let title: Option<String> = row.get(1)?;
            Ok(NativeSession {
                id: row.get(0)?,
                path: db.clone(),
                stamp,
                title: title.filter(|title| !title.trim().is_empty()),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<NativeSession>>>()?)
    }

    fn read(
        &self,
        session: &NativeSession,
        _cursor: Option<&Cursor>,
        blobs: &Blobs,
    ) -> Result<NativeRead> {
        let mut connection = sqlite::open_read_only(&session.path)?;
        let snapshot = connection.transaction()?;
        let (cwd, title, created, tip): (String, Option<String>, i64, i64) = snapshot.query_row(
            "SELECT working_directory, title, created_at, main_chain_id FROM sessions WHERE id = ?1",
            [&session.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let mut statement = snapshot.prepare(CHAIN)?;
        let nodes = statement.query_map(params![session.id, tip], |row| {
            Ok(Node {
                id: row.get(0)?,
                chat_message: row.get(1)?,
                created: row.get(2)?,
                summarized: row.get(3)?,
            })
        })?;
        let mut seen = HashSet::new();
        let mut drafts = Vec::new();
        let mut model = None;
        for node in nodes {
            let node = node?;
            // A damaged forest can loop back onto its own chain.
            if !seen.insert(node.id) {
                break;
            }
            drafts.extend(parser::drafts(&node, blobs, &mut model)?);
        }
        Ok(NativeRead {
            info: Info {
                cwd: Some(cwd),
                title: title.filter(|title| !title.trim().is_empty()),
                created: created.checked_mul(1000).and_then(time::from_unix_millis),
            },
            drafts,
            continued: false,
            progress: Progress::default(),
        })
    }
}

impl Adapter for DevinAdapter {
    fn writer_version(&self) -> u32 {
        1
    }

    fn write(&self, export: &Export<'_>, blobs: &Blobs) -> Result<NativeSession> {
        if !self.db.is_file() {
            bail!(
                "Devin has not created {} yet, run `devin` once first",
                self.db.display()
            );
        }
        let nodes = writer::nodes(export.events, export.models, blobs)?;
        let node_count = i64::try_from(nodes.len())?;
        let id = identifiers::session_v4(export.seed).to_string();
        // The newest session is the one Devin lists first and continues.
        let activity = time::unix_millis(&time::now()).div_euclid(1000);
        let mut connection = sqlite::open_read_write(&self.db)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO sessions (id, working_directory, backend_type, model, agent_mode, created_at, last_activity_at, title, main_chain_id, hidden)
             VALUES (?1, ?2, 'windsurf', ?3, 'normal', ?4, ?5, ?6, ?7, 0)",
            params![
                id,
                export.cwd.to_string_lossy(),
                export.models.last().map_or(UNKNOWN, |model| model.split().1),
                time::unix_millis(export.created).div_euclid(1000),
                activity,
                export.title,
                node_count - 1,
            ],
        )?;
        {
            let mut insert = transaction.prepare(
                "INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (index, node) in nodes.iter().enumerate() {
                let node_id = i64::try_from(index)?;
                let parent_id = (node_id > 0).then_some(node_id - 1);
                insert.execute(params![
                    id,
                    node_id,
                    parent_id,
                    node.chat_message.to_string(),
                    node.created,
                ])?;
            }
        }
        transaction.commit()?;
        Ok(NativeSession {
            id,
            path: self.db.clone(),
            stamp: sqlite::stamp(&self.db)?,
            title: None,
        })
    }

    fn remove(&self, session: &NativeSession) -> Result<()> {
        let mut connection = sqlite::open_read_write(&session.path)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM message_nodes WHERE session_id = ?1",
            [&session.id],
        )?;
        transaction.execute("DELETE FROM sessions WHERE id = ?1", [&session.id])?;
        transaction.commit()?;
        Ok(())
    }

    fn resume_command(&self, session: &NativeSession, cwd: &Path) -> Command {
        let mut command = program::command("devin");
        command.arg("--resume").arg(&session.id).current_dir(cwd);
        command
    }
}
