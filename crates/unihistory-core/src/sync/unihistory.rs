use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use directories::ProjectDirs;
use uuid::Uuid;

use crate::cache::Cursors;
use crate::model::Record;
use crate::project::identify;
use crate::sync::migration;
use crate::{Agent, Direction, Index, Link, Progress, Stamp, Store};

/// The data directory with its caches, locked for the lifetime of the value.
#[derive(Debug)]
pub struct UniHistory {
    /// The unified sessions.
    pub store: Store,
    /// The index of the unified sessions, up to date as of [`UniHistory::open`].
    pub index: Index,
    pub(super) cursors: Cursors,
    _locks: [File; 2],
}

/// Counts changes made by a migration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Migrated {
    /// Whether legacy `baton` data or cache directories were moved.
    pub relocated: bool,
    /// Sessions converted from the old layout.
    pub converted: usize,
    /// Sessions whose event segments were rewritten.
    pub rewritten: usize,
    /// Redundant forks merged into their parents.
    pub merged: usize,
    /// Sessions with corrected project remotes.
    pub corrected: usize,
    /// Local exported native sessions rewritten from legacy markers.
    pub exports: usize,
}

impl UniHistory {
    /// Opens the data directory, `UNIHISTORY_HOME` or else the platform data directory, and brings the index in the cache directory, `UNIHISTORY_CACHE_DIR` or else the platform cache directory, up to date.
    ///
    /// Files are written under the host name `UNIHISTORY_HOST`, or else the machine's host name. Fails on a data directory written in an older format, which [`UniHistory::migrate`] upgrades, or a newer format. Blocks while another unihistory process uses the same data or cache directory.
    ///
    /// # Errors
    ///
    /// Returns an error if legacy `baton` data awaits migration, if locating or locking the directories fails, if the data format is outdated or newer than supported, or if opening the index or cursor database fails.
    pub fn open() -> Result<Self> {
        let data = env_dir_or("UNIHISTORY_HOME", ProjectDirs::data_dir)?;
        if !has_store(&data)
            && let Some(legacy) = legacy_dir_candidate("UNIHISTORY_HOME", ProjectDirs::data_dir)?
            && has_store(&legacy)
        {
            bail!(
                "legacy baton data found at {}; run `unihistory migrate`",
                legacy.display()
            );
        }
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

    /// Upgrades a data directory written in an older format in place, relocates legacy `baton` directories, finishes an interrupted run when run again, and lets the next [`UniHistory::open`] rebuild the index.
    ///
    /// # Errors
    ///
    /// Returns an error if locating, relocating, or locking the directories fails, if the data format is newer than supported, or if migrating the store fails.
    pub fn migrate() -> Result<Migrated> {
        let data = env_dir_or("UNIHISTORY_HOME", ProjectDirs::data_dir)?;
        let cache = env_dir_or("UNIHISTORY_CACHE_DIR", ProjectDirs::cache_dir)?;
        let legacy_data = legacy_dir_candidate("UNIHISTORY_HOME", ProjectDirs::data_dir)?;
        let legacy_cache = legacy_dir_candidate("UNIHISTORY_CACHE_DIR", ProjectDirs::cache_dir)?;
        let mut old_data_paths = Vec::new();
        if let Some(legacy) = &legacy_data {
            old_data_paths.push(legacy.to_string_lossy().into_owned());
            if let Ok(canonical) = fs::canonicalize(legacy) {
                let text = canonical.to_string_lossy().into_owned();
                if !old_data_paths.contains(&text) {
                    old_data_paths.push(text);
                }
            }
        }
        let relocated_data = if let Some(legacy) = legacy_data.as_deref()
            && !has_store(&data)
            && has_store(legacy)
        {
            relocate_dir(legacy, &data)?;
            true
        } else {
            false
        };
        let relocated_cache = if let Some(legacy) = legacy_cache.as_deref()
            && !has_cache(&cache)
            && has_cache(legacy)
        {
            relocate_dir(legacy, &cache)?;
            true
        } else {
            false
        };
        let relocated = relocated_data || relocated_cache;
        let (data, cache, _locks) = locked_dirs()?;
        Cursors::relocate_data_path(&cache, &data, &old_data_paths)?;
        let store = Store::new(data.clone(), host()?);

        migration::migrate(&data, &cache, &store, relocated)
    }

    /// Returns active export links created on this host, paired with their session ids.
    ///
    /// # Errors
    ///
    /// Returns an error if scanning session files or reading link records fails.
    pub fn host_export_links(&self) -> Result<Vec<(String, Link)>> {
        let mut found = Vec::new();
        for session in self.store.session_files()? {
            let meta = self.store.record_meta(&session.id)?;
            for link in meta.links {
                if link.host == self.host() && link.direction == Direction::Export && !link.removed
                {
                    found.push((session.id.clone(), link));
                }
            }
        }
        Ok(found)
    }

    /// Updates a native session cursor's file stamp and progress without altering its linked session or event.
    ///
    /// # Errors
    ///
    /// Returns an error if updating the cursor database fails.
    pub fn refresh_cursor(
        &self,
        agent: Agent,
        native_id: &str,
        path: &Path,
        stamp: Stamp,
        progress: &Progress,
    ) -> Result<()> {
        self.cursors
            .update_native(agent, native_id, path, stamp, progress)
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
    let dirs =
        ProjectDirs::from("", "", "unihistory").context("cannot locate the home directory")?;
    Ok(platform_dir(&dirs).to_path_buf())
}

fn legacy_dir_candidate(
    name: &str,
    platform_dir: fn(&ProjectDirs) -> &Path,
) -> Result<Option<PathBuf>> {
    let Some(override_dir) = env::var_os(name).filter(|value| !value.is_empty()) else {
        let dirs =
            ProjectDirs::from("", "", "baton").context("cannot locate the home directory")?;
        return Ok(Some(platform_dir(&dirs).to_path_buf()));
    };
    let path = PathBuf::from(override_dir);
    let is_unihistory_name = path
        .file_name()
        .and_then(|file| file.to_str())
        .is_some_and(|file| file.eq_ignore_ascii_case("unihistory"));
    if !is_unihistory_name {
        return Ok(None);
    }
    Ok(path.parent().map(|parent| parent.join("baton")))
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

fn has_store(dir: &Path) -> bool {
    is_real_dir(dir)
        && (dir.join("version").is_file()
            || is_real_dir(&dir.join("sessions"))
            || dir.join(".git").exists())
}

fn has_cache(dir: &Path) -> bool {
    is_real_dir(dir) && (dir.join("state.db").is_file() || dir.join("index.db").is_file())
}

fn relocate_dir(source: &Path, destination: &Path) -> Result<()> {
    if source == destination {
        return Ok(());
    }
    if let Ok(meta) = fs::symlink_metadata(destination) {
        if !meta.file_type().is_dir() {
            bail!(
                "cannot relocate {} to non-directory {}",
                source.display(),
                destination.display()
            );
        }
        let mut entries = fs::read_dir(destination)
            .with_context(|| format!("reading {}", destination.display()))?;
        if entries.next().transpose()?.is_some() {
            bail!(
                "cannot relocate {} to non-empty {}",
                source.display(),
                destination.display()
            );
        }
        fs::remove_dir(destination)
            .with_context(|| format!("removing empty {}", destination.display()))?;
    }
    if let Some(parent) = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {
            let name = destination
                .file_name()
                .context("relocation target has no file name")?;
            let staging = destination.with_file_name(format!(
                ".{}-{}.tmp",
                name.to_string_lossy(),
                Uuid::new_v4()
            ));
            if let Err(error) = copy_dir_recursive(source, &staging) {
                drop(fs::remove_dir_all(&staging));
                return Err(error);
            }
            if let Err(error) = fs::rename(&staging, destination) {
                drop(fs::remove_dir_all(&staging));
                return Err(error).with_context(|| {
                    format!("moving {} to {}", staging.display(), destination.display())
                });
            }
            fs::remove_dir_all(source).with_context(|| format!("removing {}", source.display()))?;
            Ok(())
        }
        Err(error) => Err(error)
            .with_context(|| format!("moving {} to {}", source.display(), destination.display())),
    }
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(source)
        .with_context(|| format!("reading metadata of {}", source.display()))?;
    fs::create_dir(destination).with_context(|| format!("creating {}", destination.display()))?;
    fs::set_permissions(destination, meta.permissions())
        .with_context(|| format!("setting permissions on {}", destination.display()))?;
    for entry in fs::read_dir(source).with_context(|| format!("reading {}", source.display()))? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&from)
                .with_context(|| format!("reading symlink {}", from.display()))?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &to)
                .with_context(|| format!("creating symlink {}", to.display()))?;
            #[cfg(windows)]
            {
                if from.is_dir() {
                    std::os::windows::fs::symlink_dir(&target, &to)
                        .with_context(|| format!("creating symlink {}", to.display()))?;
                } else {
                    std::os::windows::fs::symlink_file(&target, &to)
                        .with_context(|| format!("creating symlink {}", to.display()))?;
                }
            }
        } else {
            let entry_meta = fs::symlink_metadata(&from)?;
            fs::copy(&from, &to)
                .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
            fs::set_permissions(&to, entry_meta.permissions())
                .with_context(|| format!("setting permissions on {}", to.display()))?;
        }
    }
    Ok(())
}

fn locked_dirs() -> Result<(PathBuf, PathBuf, [File; 2])> {
    let data = env_dir_or("UNIHISTORY_HOME", ProjectDirs::data_dir)?;
    let cache = env_dir_or("UNIHISTORY_CACHE_DIR", ProjectDirs::cache_dir)?;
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
    let host = match env::var_os("UNIHISTORY_HOST") {
        Some(host) => host.into_string(),
        None => hostname::get()?.into_string(),
    }
    .map_err(|host| anyhow!("host name {} is not valid Unicode", host.display()))?;
    if host.is_empty() || host.contains('/') {
        bail!("host name {host:?} cannot start a file name; set UNIHISTORY_HOST");
    }
    Ok(host)
}
