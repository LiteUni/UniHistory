//! Filesystem, environment directory, and atomic file helpers shared by provider adapters.

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use tempfile::NamedTempFile;
use unihistory_core::{NativeSession, Stamp, journal};
use uuid::Uuid;

/// Returns the home directory as Node reports it to agents, preferring `USERPROFILE` on Windows.
///
/// # Errors
///
/// Returns an error if the home directory cannot be located.
pub fn home() -> Result<PathBuf> {
    env::home_dir().context("cannot locate the home directory")
}

/// Returns the directory named by environment variable `name`, ignoring unset or empty values.
#[must_use]
pub fn env_dir(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Returns `$XDG_DATA_HOME`, or `~/.local/share` when unset or empty, on every platform.
///
/// # Errors
///
/// Returns an error if `XDG_DATA_HOME` is unset or empty and the home directory cannot be located.
pub fn xdg_data_home() -> Result<PathBuf> {
    env_dir("XDG_DATA_HOME").map_or_else(|| Ok(home()?.join(".local").join("share")), Ok)
}

/// Returns the user-data directory for a VS Code-based editor named `name`.
///
/// # Errors
///
/// Returns an error if the platform base directory or home directory cannot be located.
pub fn editor_data(name: &str) -> Result<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        home()?.join("Library").join("Application Support")
    } else if cfg!(windows) {
        roaming_app_data()?
    } else {
        match env_dir("XDG_CONFIG_HOME") {
            Some(dir) => dir,
            None => home()?.join(".config"),
        }
    };
    Ok(base.join(name))
}

/// Returns `%APPDATA%` on Windows, or `~/AppData/Roaming` when unset or empty.
///
/// # Errors
///
/// Returns an error if `APPDATA` is unset or empty and the home directory cannot be located.
pub fn roaming_app_data() -> Result<PathBuf> {
    windows_dir("APPDATA", "Roaming")
}

/// Returns `%LOCALAPPDATA%` on Windows, or `~/AppData/Local` when unset or empty.
///
/// # Errors
///
/// Returns an error if `LOCALAPPDATA` is unset or empty and the home directory cannot be located.
pub fn local_app_data() -> Result<PathBuf> {
    windows_dir("LOCALAPPDATA", "Local")
}

// Node and Python agents read the environment before falling back to the folder in the profile.
fn windows_dir(variable: &str, folder: &str) -> Result<PathBuf> {
    env_dir(variable).map_or_else(|| Ok(home()?.join("AppData").join(folder)), Ok)
}

/// Returns sorted entries inside `dir`, or an empty list when `dir` does not exist.
///
/// # Errors
///
/// Returns an error if reading `dir` fails for any reason other than `NotFound`.
pub fn read_dir(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    let mut paths = Vec::new();
    for entry in entries {
        paths.push(entry?.path());
    }
    paths.sort();
    Ok(paths)
}

/// Returns whether `value` parses as a UUID.
#[must_use]
pub fn is_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok()
}

/// Builds a [`NativeSession`] when `file` is named `<uuid>.jsonl`.
///
/// # Errors
///
/// Returns an error if reading the file stamp fails.
pub fn uuid_jsonl_session(file: &Path) -> Result<Option<NativeSession>> {
    let Some(id) = file
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".jsonl"))
        .filter(|id| is_uuid(id))
    else {
        return Ok(None);
    };

    Ok(Some(NativeSession {
        id: id.to_owned(),
        path: file.to_path_buf(),
        stamp: Stamp::of(file)?,
        title: None,
    }))
}

/// Replaces every non-ASCII-alphanumeric `UTF-16` code unit in `path` with `-`.
#[must_use]
pub fn dashed(path: &str) -> String {
    let mut dashed = String::with_capacity(path.len());
    for unit in path.encode_utf16() {
        dashed.push(match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        });
    }
    dashed
}

/// Creates a new file at `path` via temp file and hard link without overwriting existing files.
///
/// # Errors
///
/// Returns an error if creating the parent directory, temp file, or final link fails.
///
/// # Panics
///
/// Panics if `path` has no parent directory.
pub fn create_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .expect("native session paths have a directory");
    fs::create_dir_all(dir)?;
    let mut scratch = NamedTempFile::new_in(dir)?;
    scratch.write_all(bytes)?;
    fs::hard_link(scratch.path(), path).with_context(|| format!("creating {}", path.display()))?;
    Ok(())
}

/// Creates a temp file in `path`'s parent directory copying `path`'s permissions.
///
/// # Errors
///
/// Returns an error if reading metadata, creating the temp file, or copying permissions fails.
///
/// # Panics
///
/// Panics if `path` has no parent directory.
pub fn temp_preserving_mode(path: &Path) -> Result<NamedTempFile> {
    let dir = path
        .parent()
        .expect("native session paths have a directory");
    let permissions = fs::symlink_metadata(path)
        .with_context(|| format!("reading metadata of {}", path.display()))?
        .permissions();
    let scratch = NamedTempFile::new_in(dir)?;
    scratch.as_file().set_permissions(permissions)?;
    Ok(scratch)
}

/// Atomically replaces `path` with `bytes` while preserving its file permissions.
///
/// # Errors
///
/// Returns an error if creating, writing, or persisting the replacement temp file fails.
pub fn replace_preserving_mode(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut scratch = temp_preserving_mode(path)?;
    scratch.write_all(bytes)?;
    scratch
        .persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

/// Creates `dir`, runs `write`, and removes `dir` recursively if `write` fails.
///
/// # Errors
///
/// Returns an error if creating `dir`, running `write`, or cleaning up after failure fails.
pub fn create_dir_with<T>(dir: &Path, write: impl FnOnce() -> Result<T>) -> Result<T> {
    fs::create_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    match write() {
        Ok(value) => Ok(value),
        Err(error) => {
            fs::remove_dir_all(dir)
                .with_context(|| format!("cleaning {} after {error:#}", dir.display()))?;
            Err(error)
        }
    }
}

/// Atomically writes content-addressed `bytes` to `path`, succeeding if `path` already exists.
///
/// # Errors
///
/// Returns an error if creating the parent directory, temp file, or link fails for reasons other than `AlreadyExists`.
///
/// # Panics
///
/// Panics if `path` has no parent directory.
pub fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().expect("published paths have a directory");
    fs::create_dir_all(dir)?;
    let mut scratch = NamedTempFile::new_in(dir)?;
    scratch.write_all(bytes)?;

    match fs::hard_link(scratch.path(), path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).with_context(|| format!("creating {}", path.display())),
    }
}

/// Removes `path`, ignoring `NotFound`.
///
/// # Errors
///
/// Returns an error if removing `path` fails for any reason other than `NotFound`.
pub fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

/// Removes `path` if it is an empty directory, ignoring `NotFound` and `DirectoryNotEmpty`.
///
/// # Errors
///
/// Returns an error if removing `path` fails for any other reason.
pub fn remove_empty_dir(path: &Path) -> Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

/// Reads up to `count` leading JSON lines from `path`, transparently decompressing `zstd` files.
///
/// # Errors
///
/// Returns an error if opening, initializing the decoder for, or reading lines from `path` fails.
pub fn head(path: &Path, count: usize) -> Result<Vec<Value>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let reader: Box<dyn Read> = if journal::is_compressed(path) {
        Box::new(zstd::Decoder::new(file)?)
    } else {
        Box::new(file)
    };
    let lines = BufReader::new(reader).lines().take(count);
    let mut values = Vec::with_capacity(count);
    for line in lines {
        values.push(serde_json::from_str(&line?).unwrap_or(Value::Null));
    }
    Ok(values)
}
