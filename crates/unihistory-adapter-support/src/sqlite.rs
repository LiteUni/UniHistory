//! `SQLite` connection, atomic publication, and WAL-aware stamp helpers.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use unihistory_core::Stamp;

// Agents keep their databases open while they run, so unihistory waits out their short write locks.
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolves an optional file or directory override to a `SQLite` database path.
#[must_use]
pub fn resolve_path(path: Option<&Path>, default_db: &Path, name: &str) -> PathBuf {
    match path {
        Some(path) if path.is_file() => path.to_path_buf(),
        Some(dir) => dir.join(name),
        None => default_db.to_path_buf(),
    }
}

/// Builds a `SQLite` database in a temp file and links it into `path` without overwriting.
///
/// # Errors
///
/// Returns an error if creating the parent directory, temp file, database contents, or final link fails.
///
/// # Panics
///
/// Panics if `path` has no parent directory.
pub fn publish_new(path: &Path, fill: impl FnOnce(&mut Connection) -> Result<()>) -> Result<()> {
    let dir = path.parent().expect("database paths have a directory");
    fs::create_dir_all(dir)?;
    let scratch = tempfile::NamedTempFile::new_in(dir)?;
    let mut connection = Connection::open(scratch.path())?;
    fill(&mut connection)?;
    connection.close().map_err(|(_, error)| error)?;
    fs::hard_link(scratch.path(), path).with_context(|| format!("creating {}", path.display()))?;
    scratch.close()?;
    Ok(())
}

/// Opens an existing `SQLite` database read-only with the shared busy timeout.
///
/// # Errors
///
/// Returns an error if opening the database or configuring its busy timeout fails.
pub fn open_read_only(path: &Path) -> Result<Connection> {
    open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

/// Opens an existing `SQLite` database read-write without creating it.
///
/// # Errors
///
/// Returns an error if opening the database or configuring its busy timeout fails.
pub fn open_read_write(path: &Path) -> Result<Connection> {
    open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
}

/// Opens or creates a `SQLite` database read-write, creating parent directories first.
///
/// # Errors
///
/// Returns an error if creating parent directories, opening the database, or configuring its busy timeout fails.
///
/// # Panics
///
/// Panics if `path` has no parent directory.
pub fn open_or_create(path: &Path) -> Result<Connection> {
    fs::create_dir_all(path.parent().expect("database paths have a directory"))?;
    open(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
}

/// Returns a stamp for `db` that also accounts for a sibling `-wal` file when present.
///
/// # Errors
///
/// Returns an error if reading the metadata of `db` fails.
pub fn stamp(db: &Path) -> Result<Stamp> {
    let mut stamp = Stamp::of(db)?;
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    if let Ok(wal) = Stamp::of(Path::new(&wal)) {
        stamp.size += wal.size;
        stamp.mtime = stamp.mtime.max(wal.mtime);
    }
    Ok(stamp)
}

fn open(path: &Path, flags: OpenFlags) -> Result<Connection> {
    let connection = Connection::open_with_flags(path, flags)
        .with_context(|| format!("opening {}", path.display()))?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    Ok(connection)
}
