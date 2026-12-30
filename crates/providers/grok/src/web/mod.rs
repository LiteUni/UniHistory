mod archive;
mod parser;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use unihistory_core::{Agent, Blobs, Cursor, Info, NativeRead, NativeSession, Progress, Source};

use self::archive::{AssetReader, LoadedExport};
pub use self::archive::{has_web_export_in_dir, is_web_export_json, is_web_export_target};

#[derive(Debug, Default)]
struct CachedSlot {
    loading: Mutex<Option<Arc<LoadedExport>>>,
}

/// Read-only adapter for official [Grok](https://grok.com/) account data exports (`.zip` archive, unpacked export directory, or `prod-grok-backend.json`).
#[derive(Debug)]
pub struct GrokWebAdapter {
    target: Option<PathBuf>,
    cache: Mutex<HashMap<PathBuf, Arc<CachedSlot>>>,
}

impl GrokWebAdapter {
    /// An adapter for `target`, which may be an official `.zip` archive, an unpacked export directory, or `prod-grok-backend.json`.
    #[must_use]
    pub fn new(target: Option<PathBuf>) -> Self {
        Self {
            target,
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn slot_for(&self, path: &Path) -> Arc<CachedSlot> {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            cache
                .entry(path.to_path_buf())
                .or_insert_with(|| Arc::new(CachedSlot::default())),
        )
    }

    fn load_cached(&self, path: &Path) -> Result<Arc<LoadedExport>> {
        let slot = self.slot_for(path);
        let mut guard = slot.loading.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = guard.as_ref()
            && !existing.is_stale()
        {
            return Ok(Arc::clone(existing));
        }
        let loaded = Arc::new(archive::load(path)?);
        *guard = Some(Arc::clone(&loaded));
        drop(guard);
        if loaded.source_path != path {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            cache
                .entry(loaded.source_path.clone())
                .or_insert_with(|| Arc::clone(&slot));
        }
        Ok(loaded)
    }
}

impl Source for GrokWebAdapter {
    fn agent(&self) -> Agent {
        Agent::GrokWeb
    }

    fn discover(&self, path: Option<&Path>) -> Result<Vec<NativeSession>> {
        let Some(target) = path.or(self.target.as_deref()) else {
            return Ok(Vec::new());
        };
        Ok(self.load_cached(target)?.sessions())
    }

    fn read(
        &self,
        session: &NativeSession,
        _cursor: Option<&Cursor>,
        blobs: &Blobs,
    ) -> Result<NativeRead> {
        let loaded = self.load_cached(&session.path)?;
        let entry = loaded.conversations.get(&session.id).with_context(|| {
            format!(
                "Grok web conversation {} not found in {}",
                session.id,
                loaded.source_path.display()
            )
        })?;
        let mut assets = AssetReader::new(&loaded.assets);
        let drafts = parser::drafts(&entry.raw, entry.created.as_deref(), &mut assets, blobs)?;
        Ok(NativeRead {
            info: Info {
                cwd: None,
                title: entry.title.clone(),
                created: entry.created.clone(),
            },
            drafts,
            continued: false,
            progress: Progress::default(),
        })
    }
}
