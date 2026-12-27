//! Adapters between [`unihistory_core`] and the native sessions of every agent in [`unihistory_core::Agent`].
//!
//! Each adapter implements [`unihistory_core::Source`], which finds sessions in the agent's own store and parses them into events, and, unless unihistory can only read the agent, [`unihistory_core::Adapter`], which writes events back as a new session the agent can resume. Use [`source`] or [`adapter`] to get them for an agent at its default location.

#![forbid(unsafe_code)]

mod antigravity;
mod claude;
mod codex;
mod copilot;
mod cursor;
mod devin;
mod dsh;
mod grok;
mod hermes;
mod kimi;
mod mastracode;
mod migrate;
mod muse;
mod opencode;
mod openhands;
mod paseo;
mod pi;
mod qwen;
mod registry;
mod rikkahub;
mod support;
mod vibe;
mod zcode;

pub use self::antigravity::{AntigravityAdapter, AntigravityDesktopAdapter, AntigravityIdeAdapter};
pub use self::claude::ClaudeAdapter;
pub use self::codex::CodexAdapter;
pub use self::copilot::CopilotAdapter;
pub use self::cursor::{CursorAdapter, CursorIdeAdapter};
pub use self::devin::DevinAdapter;
pub use self::dsh::DshAdapter;
pub use self::grok::GrokAdapter;
pub use self::hermes::HermesAdapter;
pub use self::kimi::KimiAdapter;
pub use self::mastracode::MastracodeAdapter;
pub use self::migrate::migrate_exports;
pub use self::muse::MuseAdapter;
pub use self::opencode::OpencodeAdapter;
pub use self::openhands::OpenhandsAdapter;
pub use self::paseo::{Paseo, PaseoAgent, PaseoAgents};
pub use self::pi::PiAdapter;
pub use self::qwen::QwenAdapter;
pub use self::registry::{adapter, memory_dir, source};
pub use self::rikkahub::RikkahubAdapter;
pub use self::vibe::VibeAdapter;
pub use self::zcode::ZcodeAdapter;
