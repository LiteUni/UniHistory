use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::cache::database;
use crate::{Agent, Cursor, Progress, Stamp};

// Raised when parsers come to read more of a native session, so the next import reads every session again.
const VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS cursors (
    agent TEXT NOT NULL,
    native_id TEXT NOT NULL,
    path TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    offset INTEGER NOT NULL,
    tail_hash TEXT NOT NULL,
    leaf TEXT,
    event TEXT,
    session TEXT NOT NULL,
    PRIMARY KEY (agent, native_id)
);
";

// Import cursors in `state.db`; without its cursor a native session is read in full, and a branch it switched to meanwhile imports as a fork.
#[derive(Debug)]
pub(crate) struct Cursors {
    db: Mutex<Connection>,
}

impl Cursors {
    pub(crate) fn open(cache: &Path, data: &Path) -> Result<Self> {
        let db = database::open(&cache.join("state.db"), data, SCHEMA, &["cursors"])?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version < VERSION {
            // No native session has this size, so each is read again, and unlike deleting the cursors this keeps where each was synced.
            db.execute("UPDATE cursors SET size = -1", [])?;
            db.pragma_update(None, "user_version", VERSION)?;
        }

        Ok(Self { db: Mutex::new(db) })
    }

    pub(crate) fn remap_events(
        &self,
        ids: &HashMap<String, HashMap<String, String>>,
    ) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut db = self.db.lock().expect("cursors lock is not poisoned");
        let transaction = db.transaction()?;
        {
            let mut updates = Vec::new();
            {
                let mut select = transaction.prepare(
                    "SELECT agent, native_id, session, event FROM cursors WHERE event IS NOT NULL",
                )?;
                let rows = select.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?;
                for row in rows {
                    let (agent, native_id, session, event) = row?;
                    if let Some(new_event) = ids.get(&session).and_then(|map| map.get(&event)) {
                        updates.push((agent, native_id, new_event.as_str()));
                    }
                }
            }
            let mut update = transaction
                .prepare("UPDATE cursors SET event = ?1 WHERE agent = ?2 AND native_id = ?3")?;
            for (agent, native_id, new_event) in updates {
                update.execute(params![new_event, agent, native_id])?;
            }
        }
        let result = transaction.commit();
        drop(db);
        result?;

        Ok(())
    }

    pub(crate) fn relocate_data_path(
        cache: &Path,
        data: &Path,
        old_data_paths: &[String],
    ) -> Result<()> {
        let path = cache.join("state.db");
        if !path.is_file() {
            return Ok(());
        }
        let db = Connection::open(&path)?;
        let has_config: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'config')",
            [],
            |row| row.get(0),
        )?;
        if !has_config {
            return Ok(());
        }
        let filled_for: Option<String> = db
            .query_row("SELECT value FROM config WHERE key = 'data'", [], |row| {
                row.get(0)
            })
            .optional()?;
        let Some(filled_for) = filled_for else {
            return Ok(());
        };
        if is_legacy_data_path(&filled_for, old_data_paths) {
            db.execute(
                "UPDATE config SET value = ?1 WHERE key = 'data'",
                [data.to_string_lossy()],
            )?;
        }
        Ok(())
    }

    pub(crate) fn update_native(
        &self,
        agent: Agent,
        native_id: &str,
        path: &Path,
        stamp: Stamp,
        progress: &Progress,
    ) -> Result<()> {
        let db = self.db.lock().expect("cursors lock is not poisoned");
        db.prepare_cached(
            "UPDATE cursors SET size = ?1, mtime = ?2, offset = ?3, tail_hash = ?4, leaf = ?5
             WHERE agent = ?6 AND native_id = ?7 AND path = ?8",
        )?
        .execute(params![
            stamp.size.cast_signed(),
            stamp.mtime,
            progress.offset.cast_signed(),
            progress.tail_hash,
            progress.leaf,
            agent.name(),
            native_id,
            path.to_string_lossy(),
        ])?;
        drop(db);
        Ok(())
    }

    pub(crate) fn get(&self, agent: Agent, native_id: &str) -> Result<Option<Cursor>> {
        let db = self.db.lock().expect("cursors lock is not poisoned");
        let cursor = db
            .prepare_cached(
                "SELECT path, size, mtime, offset, tail_hash, leaf, event, session FROM cursors
                 WHERE agent = ?1 AND native_id = ?2",
            )?
            .query_row(params![agent.name(), native_id], |row| {
                Ok(Cursor {
                    path: PathBuf::from(row.get::<_, String>(0)?),
                    stamp: Stamp {
                        size: row.get::<_, i64>(1)?.cast_unsigned(),
                        mtime: row.get(2)?,
                    },
                    progress: Progress {
                        offset: row.get::<_, i64>(3)?.cast_unsigned(),
                        tail_hash: row.get(4)?,
                        leaf: row.get(5)?,
                    },
                    event: row.get(6)?,
                    session: row.get(7)?,
                })
            })
            .optional()?;
        drop(db);
        Ok(cursor)
    }

    pub(crate) fn save(&self, agent: Agent, native_id: &str, cursor: &Cursor) -> Result<()> {
        let db = self.db.lock().expect("cursors lock is not poisoned");
        db.prepare_cached(
            "INSERT OR REPLACE INTO cursors (agent, native_id, path, size, mtime, offset, tail_hash, leaf, event, session)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?.execute(
            params![
                agent.name(),
                native_id,
                cursor.path.to_string_lossy(),
                cursor.stamp.size.cast_signed(),
                cursor.stamp.mtime,
                cursor.progress.offset.cast_signed(),
                cursor.progress.tail_hash,
                cursor.progress.leaf,
                cursor.event,
                cursor.session,
            ],
        )?;
        drop(db);
        Ok(())
    }
}

fn is_legacy_data_path(current: &str, old_data_paths: &[String]) -> bool {
    if old_data_paths.iter().any(|old| old == current) {
        return true;
    }
    let path = Path::new(current);
    if path.exists() {
        return false;
    }
    let components: Vec<&str> = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect();
    match components.as_slice() {
        [.., parent, last]
            if parent.eq_ignore_ascii_case("baton") && last.eq_ignore_ascii_case("data") =>
        {
            true
        }
        [.., last] => last.eq_ignore_ascii_case("baton"),
        [] => false,
    }
}
