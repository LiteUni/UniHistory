use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::{fs, str};

use anyhow::{Context, Result, ensure};
use unihistory_adapter_support::{files, identifiers};
use unihistory_core::{
    Adapter, Agent, Blobs, Cursor, Export, NativeRead, NativeSession, Progress, Source, Stamp,
};

use super::archive::{Archive, Target};
use super::{archive, markdown, parser, writer};

#[derive(Debug, Default)]
struct DirCache {
    seen_ids: HashSet<String>,
    next_suffix_by_stem: HashMap<String, u64>,
}

/// Conversations of [AfterChat](https://github.com/AfterThink/AfterChat-Script) exported as Markdown files, directories of Markdown files, or `.zip` archives.
///
/// Each exported turn carries a digest-guarded `<!-- unihistory:... -->` comment so untouched exports round-trip losslessly while hand-edited turns and external exports parse as standard `AfterChat` Markdown.
#[derive(Debug)]
pub struct AfterchatAdapter {
    target: Option<PathBuf>,
    archives: Mutex<HashMap<PathBuf, Arc<Archive>>>,
    dir_caches: Mutex<HashMap<PathBuf, DirCache>>,
}

impl AfterchatAdapter {
    /// An adapter for `target`, which may be a `.md` file, a directory of `.md` files, or a `.zip` archive; without one, discovering needs a path and writing fails.
    #[must_use]
    pub fn new(target: Option<PathBuf>) -> Self {
        Self {
            target,
            archives: Mutex::new(HashMap::new()),
            dir_caches: Mutex::new(HashMap::new()),
        }
    }

    fn cached_archive(&self, path: &Path) -> Option<Arc<Archive>> {
        let existing = {
            let archives = self.archives.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(archives.get(path)?)
        };
        (!existing.is_stale()).then_some(existing)
    }

    fn archive(&self, path: &Path, create: bool) -> Result<Arc<Archive>> {
        let mut archives = self.archives.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = archives.get(path)
            && !existing.is_stale()
        {
            return Ok(Arc::clone(existing));
        }
        let (canonical, exists) = archive::resolve_zip_path(path, create)?;
        let opened = if let Some(existing) = archives.get(&canonical)
            && !existing.is_stale()
        {
            Arc::clone(existing)
        } else if exists {
            Arc::new(Archive::open(canonical.clone())?)
        } else {
            Arc::new(Archive::create(canonical.clone()))
        };
        archives.insert(canonical, Arc::clone(&opened));
        archives.insert(path.to_path_buf(), Arc::clone(&opened));
        drop(archives);
        Ok(opened)
    }
}

impl Source for AfterchatAdapter {
    fn agent(&self) -> Agent {
        Agent::Afterchat
    }

    fn discover(&self, path: Option<&Path>) -> Result<Vec<NativeSession>> {
        let (target, explicit) = match (path, self.target.as_deref()) {
            (Some(path), _) => (path, true),
            (None, Some(path)) => (path, false),
            (None, None) => return Ok(Vec::new()),
        };
        match archive::classify(target, !explicit)? {
            Target::ZipArchive(zip_path) => Ok(self.archive(&zip_path, !explicit)?.sessions()),
            Target::SingleMarkdown(md_path) => {
                let bytes = archive::read_markdown_file(&md_path)?;
                let text = str::from_utf8(&bytes)
                    .with_context(|| format!("{} is not valid UTF-8", md_path.display()))?;
                ensure!(
                    parser::has_conversation_section(text),
                    "{} has no `## Conversation` section",
                    md_path.display()
                );
                let filename = md_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                let (meta, id) = parser::parse_meta_only(text, filename, &bytes);
                Ok(vec![NativeSession {
                    id,
                    stamp: Stamp::of(&md_path)?,
                    path: md_path,
                    title: meta.title,
                }])
            }
            Target::Directory(dir) => {
                if !dir.exists() {
                    ensure!(
                        !explicit,
                        "AfterChat directory {} does not exist",
                        dir.display()
                    );
                    return Ok(Vec::new());
                }
                archive::discover_directory(&dir)
            }
        }
    }

    fn read(
        &self,
        session: &NativeSession,
        _cursor: Option<&Cursor>,
        blobs: &Blobs,
    ) -> Result<NativeRead> {
        let (filename, bytes) = if let Some(archive) = self.cached_archive(&session.path)
            && let Some(entry) = archive.read_session(&session.id)?
        {
            entry
        } else {
            match archive::classify(&session.path, false)? {
                Target::ZipArchive(zip_path) => self
                    .archive(&zip_path, false)?
                    .read_session(&session.id)?
                    .with_context(|| {
                        format!("session {} not found in {}", session.id, zip_path.display())
                    })?,
                Target::SingleMarkdown(path) | Target::Directory(path) => {
                    let bytes = archive::read_markdown_file(&path)?;
                    let filename = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                        .to_owned();
                    (filename, bytes)
                }
            }
        };
        let text = str::from_utf8(&bytes)
            .with_context(|| format!("{} is not valid UTF-8", session.path.display()))?;
        let parsed = parser::parse(text, &filename, blobs)?;
        Ok(NativeRead {
            info: parsed.info,
            drafts: parsed.drafts,
            continued: false,
            progress: Progress::default(),
        })
    }
}

impl Adapter for AfterchatAdapter {
    fn write(&self, export: &Export<'_>, blobs: &Blobs) -> Result<NativeSession> {
        let target = self.target.as_deref().context(
            "AfterChat exports live outside coding agents; pass a .md file, directory, or .zip archive",
        )?;
        let native_id = identifiers::session_v4(export.seed).to_string();
        let rendered = writer::render(export, &native_id, blobs)?;
        let title_stem = export
            .title
            .filter(|title| !title.trim().is_empty())
            .unwrap_or("Untitled");
        let base_stem = format!(
            "{}-{}",
            markdown::format_filename_timestamp(export.created),
            markdown::sanitize_filename(title_stem)
        );
        match archive::classify(target, true)? {
            Target::ZipArchive(zip_path) => self.archive(&zip_path, true)?.stage_write(
                native_id,
                &base_stem,
                export.created,
                rendered.as_bytes(),
            ),
            Target::SingleMarkdown(md_path) => {
                archive::write_single_markdown(&md_path, rendered.as_bytes())?;
                Ok(NativeSession {
                    id: native_id,
                    stamp: Stamp::of(&md_path)?,
                    path: md_path,
                    title: None,
                })
            }
            Target::Directory(dir) => {
                fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
                let dir = fs::canonicalize(&dir)
                    .with_context(|| format!("resolving {}", dir.display()))?;
                let stem_key = base_stem.to_lowercase();
                let mut next_suffix = {
                    let caches = self
                        .dir_caches
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some(cache) = caches.get(&dir) {
                        ensure!(
                            !cache.seen_ids.contains(&native_id),
                            "AfterChat directory {} already contains session {native_id}",
                            dir.display()
                        );
                        cache
                            .next_suffix_by_stem
                            .get(&stem_key)
                            .copied()
                            .unwrap_or(1)
                    } else {
                        1
                    }
                };
                let mut encountered_ids = HashSet::new();
                let result = archive::write_dir_markdown(
                    &dir,
                    &native_id,
                    &base_stem,
                    rendered.as_bytes(),
                    &mut next_suffix,
                    &mut encountered_ids,
                );
                let mut caches = self
                    .dir_caches
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let cache = caches.entry(dir).or_default();
                cache.seen_ids.extend(encountered_ids);
                let path = result?;
                cache.seen_ids.insert(native_id.clone());
                cache
                    .next_suffix_by_stem
                    .entry(stem_key)
                    .and_modify(|suffix| *suffix = (*suffix).max(next_suffix))
                    .or_insert(next_suffix);
                drop(caches);
                Ok(NativeSession {
                    id: native_id,
                    stamp: Stamp::of(&path)?,
                    path,
                    title: None,
                })
            }
        }
    }

    fn remove(&self, session: &NativeSession) -> Result<()> {
        if let Some(archive) = self.cached_archive(&session.path) {
            archive.stage_remove(&session.id);
            return Ok(());
        }
        if let Target::ZipArchive(zip_path) = archive::classify(&session.path, false)? {
            self.archive(&zip_path, false)?.stage_remove(&session.id);
            return Ok(());
        }
        files::remove_file(&session.path)?;
        if let Some(parent) = session.path.parent()
            && let Some(cache) = self
                .dir_caches
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_mut(parent)
        {
            cache.seen_ids.remove(&session.id);
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        let pending: Vec<Arc<Archive>> = {
            let archives = self.archives.lock().unwrap_or_else(PoisonError::into_inner);
            archives
                .iter()
                .filter(|(path, archive)| path.as_path() == archive.path())
                .map(|(_, archive)| Arc::clone(archive))
                .collect()
        };
        for archive in pending {
            archive.flush()?;
        }
        Ok(())
    }

    // The CLI refuses to resume AfterChat before exporting anything.
    fn resume_command(&self, _session: &NativeSession, _cwd: &Path) -> Command {
        unreachable!("unihistory cannot open AfterChat, which runs in the browser")
    }
}
