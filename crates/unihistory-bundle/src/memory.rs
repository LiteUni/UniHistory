use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use unihistory_core::Agent;

use crate::digest;

/// External memory remembered by an agent for one directory inside the workspace.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct MemoryEntry {
    pub(crate) agent: Agent,
    /// Relative directory inside the workspace, empty for its root.
    pub(crate) directory: String,
    /// SHA-256 of each file keyed by its forward-slash path inside the memory directory.
    pub(crate) files: BTreeMap<String, String>,
}

pub(crate) struct PlannedInstall {
    dir: PathBuf,
    files: Vec<(PathBuf, Vec<u8>)>,
}

/// Collects regular files recursively under `dir`, skipping symlinks and missing directories.
pub(crate) fn collect(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => walk(dir, "", &mut files)?,
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("checking {}", dir.display())),
    }
    Ok(files)
}

fn walk(dir: &Path, prefix: &str, files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if kind.is_dir() {
            walk(&entry.path(), &format!("{name}/"), files)?;
        } else if kind.is_file() {
            digest::safe_join(Path::new(""), &name)?;
            files.insert(name, fs::read(entry.path())?);
        }
    }
    Ok(())
}

/// Verifies hashes and checks that target memory directories are empty before anything mutates.
pub(crate) fn plan_installs(
    target: &Path,
    entries: &[MemoryEntry],
    remembered: &mut HashMap<(usize, String), Vec<u8>>,
) -> Result<Vec<PlannedInstall>> {
    let mut installs = Vec::with_capacity(entries.len());
    let mut seen_dirs = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let cwd = digest::safe_join(target, &entry.directory)?;
        let Some(dir) = unihistory_adapters::memory_dir(entry.agent, &cwd)? else {
            continue;
        };
        if !seen_dirs.insert(dir.clone()) {
            bail!(
                "{} is targeted by more than one memory entry",
                dir.display()
            );
        }
        match fs::symlink_metadata(&dir) {
            Ok(meta) if !meta.is_dir() => {
                bail!("{} exists and is not a directory", dir.display());
            }
            Ok(_) => {
                if fs::read_dir(&dir)
                    .with_context(|| format!("reading {}", dir.display()))?
                    .next()
                    .is_some()
                {
                    bail!(
                        "{} already holds memory, which is never overwritten",
                        dir.display()
                    );
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("checking {}", dir.display())),
        }
        let mut files = Vec::with_capacity(entry.files.len());
        for name in entry.files.keys() {
            if name.is_empty() {
                bail!("memory file path cannot be empty");
            }
            let bytes = remembered
                .remove(&(index, name.clone()))
                .with_context(|| format!("the bundle lacks memory file {name}"))?;
            files.push((digest::safe_join(&dir, name)?, bytes));
        }
        installs.push(PlannedInstall { dir, files });
    }
    Ok(installs)
}

/// Writes planned memory files atomically without overwriting existing files.
pub(crate) fn install(installs: Vec<PlannedInstall>) -> Result<Vec<PathBuf>> {
    let mut written = Vec::with_capacity(installs.len());
    for plan in installs {
        for (path, bytes) in plan.files {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            File::create_new(&path)
                .with_context(|| format!("creating {}", path.display()))?
                .write_all(&bytes)?;
        }
        written.push(plan.dir);
    }
    Ok(written)
}
