use serde::{Deserialize, Serialize};

use crate::memory::MemoryEntry;
use crate::workspace::Workspace;

pub(crate) const MANIFEST: &str = "manifest.json";
pub(crate) const FORMAT_VERSION: u32 = 1;

/// The first member of a bundle, describing everything else it carries.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Manifest {
    #[serde(rename = "v")]
    pub(crate) version: u32,
    pub(crate) created: String,
    pub(crate) sessions: Vec<String>,
    /// SHA-256 of the complete bundle this incremental bundle builds on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace: Option<Workspace>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) memory: Vec<MemoryEntry>,
}
