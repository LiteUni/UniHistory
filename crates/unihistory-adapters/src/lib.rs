//! Adapters between [`unihistory_core`] and the native sessions of every agent in [`unihistory_core::Agent`].
//!
//! Each adapter implements [`unihistory_core::Source`], which finds sessions in the agent's own store and parses them into events, and, unless unihistory can only read the agent, [`unihistory_core::Adapter`], which writes events back as a new session the agent can resume. Use [`source`] or [`adapter`] to get them for an agent at its default location.

#![forbid(unsafe_code)]

mod detect;
mod migrate;
mod registry;

#[cfg(feature = "afterchat")]
pub use unihistory_provider_afterchat::AfterchatAdapter;
pub use unihistory_provider_antigravity::{
    AntigravityAdapter, AntigravityDesktopAdapter, AntigravityIdeAdapter,
};
pub use unihistory_provider_claude::ClaudeAdapter;
pub use unihistory_provider_codex::CodexAdapter;
pub use unihistory_provider_copilot::CopilotAdapter;
pub use unihistory_provider_cursor::{CursorAdapter, CursorIdeAdapter};
pub use unihistory_provider_devin::DevinAdapter;
pub use unihistory_provider_dsh::DshAdapter;
pub use unihistory_provider_grok::{GrokAdapter, GrokWebAdapter};
pub use unihistory_provider_hermes::HermesAdapter;
pub use unihistory_provider_kimi::KimiAdapter;
pub use unihistory_provider_mastracode::MastracodeAdapter;
pub use unihistory_provider_muse::MuseAdapter;
pub use unihistory_provider_opencode::OpencodeAdapter;
pub use unihistory_provider_openhands::OpenhandsAdapter;
pub use unihistory_provider_paseo::{Paseo, PaseoAgent, PaseoAgents};
pub use unihistory_provider_pi::PiAdapter;
pub use unihistory_provider_qwen::QwenAdapter;
pub use unihistory_provider_rikkahub::RikkahubAdapter;
pub use unihistory_provider_vibe::VibeAdapter;
pub use unihistory_provider_zcode::ZcodeAdapter;

pub use self::detect::agents_for_path;
pub use self::migrate::migrate_exports;
pub use self::registry::{adapter, is_enabled, memory_dir, source};
