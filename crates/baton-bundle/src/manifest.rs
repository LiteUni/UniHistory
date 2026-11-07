use serde::{Deserialize, Serialize};

use crate::memory::Memory;
use crate::workspace::Workspace;

pub(crate) const MANIFEST: &str = "manifest.json";

pub(crate) const FORMAT_VERSION: u32 = 1;

// The first member of a bundle, telling what the others hold
#[derive(Serialize, Deserialize)]
pub(crate) struct Manifest {
    #[serde(rename = "v")]
    pub(crate) version: u32,
    pub(crate) created: String,
    pub(crate) sessions: Vec<String>,
    // The SHA-256 of the bundle this one is incremental to
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace: Option<Workspace>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) memory: Vec<Memory>,
}
