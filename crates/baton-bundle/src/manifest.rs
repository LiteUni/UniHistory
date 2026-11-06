use serde::{Deserialize, Serialize};

pub(crate) const MANIFEST: &str = "manifest.json";

pub(crate) const FORMAT_VERSION: u32 = 1;

// The first member of a bundle, telling what the others hold
#[derive(Serialize, Deserialize)]
pub(crate) struct Manifest {
    #[serde(rename = "v")]
    pub(crate) version: u32,
    pub(crate) created: String,
    pub(crate) sessions: Vec<String>,
}
