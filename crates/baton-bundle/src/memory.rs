use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use baton_core::Agent;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

// What an agent remembers about one directory of the workspace, kept outside of it
#[derive(Serialize, Deserialize)]
pub(crate) struct Memory {
    pub(crate) agent: Agent,
    // The directory inside the workspace, empty for its root
    pub(crate) directory: String,
    // The SHA-256 of each file, by its path inside the memory directory
    pub(crate) files: BTreeMap<String, String>,
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;

    base16ct::lower::encode_string(&Sha256::digest(bytes))
}

// The SHA-256 of the file at `path`, read in pieces since bundles can be large
pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;

    use sha2::Digest;

    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(base16ct::lower::encode_string(&hasher.finalize()))
}

// Every file under `dir` by its path inside it, none when the directory does not exist
pub(crate) fn collect(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    if dir.is_dir() {
        walk(dir, "", &mut files)?;
    }
    Ok(files)
}

fn walk(dir: &Path, prefix: &str, files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&entry.path(), &format!("{name}/"), files)?;
        } else if kind.is_file() {
            files.insert(name, fs::read(entry.path())?);
        }
    }
    Ok(())
}

// `path` from a bundle under `dir`, refused when it would leave `dir`
pub(crate) fn inside(dir: &Path, path: &str) -> Result<PathBuf> {
    let relative = Path::new(path);
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        bail!("`{path}` leaves its directory");
    }
    if path.is_empty() {
        return Ok(dir.to_path_buf());
    }
    Ok(dir.join(relative))
}
