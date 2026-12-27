use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use directories::ProjectDirs;

use crate::cache::Cursors;
use crate::model::Record;
use crate::project::identify;
use crate::sync::migration;
use crate::{Agent, Index, Link, Store};

/// The data directory with its caches, locked for the lifetime of the value.
#[derive(Debug)]
pub struct Baton {
    /// The unified sessions.
    pub store: Store,
    /// The index of the unified sessions, up to date as of [`Baton::open`].
    pub index: Index,
    pub(super) cursors: Cursors,
    _locks: [File; 2],
}

/// Counts sessions changed by a migration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Migrated {
    /// Sessions converted from the old layout.
    pub converted: usize,
    /// Sessions whose event segments were rewritten.
    pub rewritten: usize,
    /// Redundant forks merged into their parents.
    pub merged: usize,
    /// Sessions with corrected project remotes.
    pub corrected: usize,
}

impl Baton {
    /// Opens the data directory, `BATON_HOME` or else the platform data directory, and brings the index in the cache directory, `BATON_CACHE_DIR` or else the platform cache directory, up to date.
    ///
    /// Files are written under the host name `BATON_HOST`, or else the machine's host name. Fails on a data directory written in an older format, which [`Baton::migrate`] upgrades, or a newer format. Blocks while another baton process uses the same data or cache directory.
    ///
    /// # Errors
    ///
    /// Returns an error if locating or locking the directories fails, if the data format is outdated or newer than supported, or if opening the index or cursor database fails.
    pub fn open() -> Result<Self> {
        let (data, cache, locks) = locked_dirs()?;
        migration::ensure_current_format(&data)?;
        let store = Store::new(data.clone(), host()?);
        let mut index = Index::open(&cache, &data, store.host())?;
        index.refresh(&store)?;
        let cursors = Cursors::open(&cache, &data)?;
        Ok(Self {
            store,
            index,
            cursors,
            _locks: locks,
        })
    }

    #[cfg(test)]
    pub(super) fn open_at(data: &Path, cache: &Path, host: &str) -> Result<Self> {
        fs::create_dir_all(data)?;
        fs::create_dir_all(cache)?;
        let data = fs::canonicalize(data)?;
        let data_lock = lock_file(&data.join(".lock.tmp"))?;
        let cache_lock = lock_file(&cache.join("lock"))?;
        let store = Store::new(data.clone(), host.to_owned());
        let mut index = Index::open(cache, &data, store.host())?;
        index.refresh(&store)?;
        let cursors = Cursors::open(cache, &data)?;
        Ok(Self {
            store,
            index,
            cursors,
            _locks: [data_lock, cache_lock],
        })
    }

    /// Upgrades a data directory written in an older format in place, finishes an interrupted run when run again, and lets the next [`Baton::open`] rebuild the index.
    ///
    /// # Errors
    ///
    /// Returns an error if locating or locking the directories fails, if the data format is newer than supported, or if migrating the store fails.
    pub fn migrate() -> Result<Migrated> {
        let (data, cache, _locks) = locked_dirs()?;
        let store = Store::new(data.clone(), host()?);

        migration::migrate(&data, &cache, &store)
    }

    /// Updates the index after changes made during this process.
    ///
    /// # Errors
    ///
    /// Returns an error if reading new store files or updating the index database fails.
    pub fn refresh(&mut self) -> Result<()> {
        self.index.refresh(&self.store)
    }

    /// The host name used for this machine's links.
    #[must_use]
    pub fn host(&self) -> &str {
        self.store.host()
    }

    /// Records a changed registry link and supplies a title only when the session has none.
    ///
    /// # Errors
    ///
    /// Returns an error if reading existing session metadata or writing the new record fails.
    pub fn record_link(&self, session_id: &str, link: Link, title: Option<String>) -> Result<()> {
        let meta = self.store.record_meta(session_id)?;
        let changed = !meta.links.contains(&link);
        let title = title.filter(|_| meta.title.is_none());
        if changed || title.is_some() {
            self.store.record(
                session_id,
                &Record {
                    title,
                    link: changed.then_some(link),
                    ..Record::default()
                },
            )?;
        }
        Ok(())
    }

    /// Returns each session's latest active registry link for each provider agent.
    ///
    /// # Errors
    ///
    /// Returns an error if querying the index or reading link records fails.
    ///
    /// # Panics
    ///
    /// Panics if the store no longer contains a link reported by the index.
    pub fn registry_sessions(&self, agent: Agent) -> Result<Vec<(String, Link)>> {
        let mut indexed = self.index.registry_links(agent)?;
        indexed.sort_by(|a, b| a.0.cmp(&b.0));
        let mut result = Vec::new();
        let mut providers = HashSet::new();
        for session in indexed.chunk_by(|a, b| a.0 == b.0) {
            let id = &session[0].0;
            let mut versions: HashMap<_, _> = self.store.link_versions(id)?.into_iter().collect();
            providers.clear();
            for (_, name) in session {
                let link = versions.remove(name).expect("indexed link exists");
                if providers.insert(link.provider.as_ref().map(|provider| provider.agent)) {
                    result.push((id.clone(), link));
                }
            }
        }

        Ok(result)
    }

    /// Adds project identities to older sessions whose recorded directories exist here.
    ///
    /// # Errors
    ///
    /// Returns an error if querying the index or recording project metadata fails.
    pub fn backfill_projects(&self) -> Result<()> {
        for (id, cwd) in self.index.sessions_without_project()? {
            if let Some(project) = cwd.as_deref().and_then(|cwd| identify(Path::new(cwd))) {
                self.store.record(
                    &id,
                    &Record {
                        project: Some(project),
                        ..Record::default()
                    },
                )?;
            }
        }
        Ok(())
    }
}

// An override skips the platform lookup, which fails on Windows when `USERPROFILE` names a profile without `AppData`.
fn env_dir_or(name: &str, platform_dir: fn(&ProjectDirs) -> &Path) -> Result<PathBuf> {
    if let Some(dir) = env::var_os(name).filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let dirs = ProjectDirs::from("", "", "baton").context("cannot locate the home directory")?;
    Ok(platform_dir(&dirs).to_path_buf())
}

fn locked_dirs() -> Result<(PathBuf, PathBuf, [File; 2])> {
    let data = env_dir_or("BATON_HOME", ProjectDirs::data_dir)?;
    let cache = env_dir_or("BATON_CACHE_DIR", ProjectDirs::cache_dir)?;
    fs::create_dir_all(&data).with_context(|| format!("creating {}", data.display()))?;
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let data = fs::canonicalize(&data).with_context(|| format!("resolving {}", data.display()))?;
    // Separate names allow a shared directory, and `.tmp` keeps the data lock out of the synced repository.
    let data_lock = lock_file(&data.join(".lock.tmp"))?;
    let cache_lock = lock_file(&cache.join("lock"))?;

    Ok((data, cache, [data_lock, cache_lock]))
}

fn lock_file(path: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening lock {}", path.display()))?;
    lock.lock()
        .with_context(|| format!("locking {}", path.display()))?;

    Ok(lock)
}

// The host name that starts the names of the files this machine writes.
fn host() -> Result<String> {
    let host = match env::var_os("BATON_HOST") {
        Some(host) => host.into_string(),
        None => hostname::get()?.into_string(),
    }
    .map_err(|host| anyhow!("host name {} is not valid Unicode", host.display()))?;
    if host.is_empty() || host.contains('/') {
        bail!("host name {host:?} cannot start a file name; set BATON_HOST");
    }
    Ok(host)
}
