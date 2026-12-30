use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use unihistory_core::{Adapter, Agent, Source};

#[cfg(feature = "afterchat")]
use crate::AfterchatAdapter;
use crate::{
    AntigravityAdapter, AntigravityDesktopAdapter, AntigravityIdeAdapter, ClaudeAdapter,
    CodexAdapter, CopilotAdapter, CursorAdapter, CursorIdeAdapter, DevinAdapter, DshAdapter,
    GrokAdapter, GrokWebAdapter, HermesAdapter, KimiAdapter, MastracodeAdapter, MuseAdapter,
    OpencodeAdapter, OpenhandsAdapter, PiAdapter, QwenAdapter, RikkahubAdapter, VibeAdapter,
    ZcodeAdapter,
};

/// Whether support for `agent` is compiled into this build.
#[must_use]
pub const fn is_enabled(agent: Agent) -> bool {
    cfg!(feature = "afterchat") || !matches!(agent, Agent::Afterchat)
}

/// The source of `agent`'s sessions at the agent's default location, honoring the agent's own environment overrides such as `CODEX_HOME`.
///
/// Every agent but Paseo, which keeps no sessions of its own, has one; the source is boxed because the agent is usually only known at run time.
///
/// # Errors
///
/// Returns an error if locating the agent's default directory fails, if support for `agent` is disabled in this build, or if `agent` is [`Agent::Paseo`].
pub fn source(agent: Agent) -> Result<Box<dyn Source>> {
    let source: Box<dyn Source> = match agent {
        Agent::AntigravityDesktop => Box::new(AntigravityDesktopAdapter::new(
            AntigravityDesktopAdapter::default_root()?,
        )),
        Agent::AntigravityIde => Box::new(AntigravityIdeAdapter::new(
            AntigravityIdeAdapter::default_root()?,
            AntigravityIdeAdapter::default_user_data()?,
        )),
        Agent::CursorIde => Box::new(CursorIdeAdapter::new(CursorIdeAdapter::default_user_data()?)),
        Agent::GrokWeb => Box::new(GrokWebAdapter::new(None)),
        writable => adapter(writable)?,
    };
    Ok(source)
}

/// Where `agent` keeps project memory for `cwd` outside the project directory, if anywhere.
///
/// # Errors
///
/// Returns an error if locating the agent's default directory fails.
pub fn memory_dir(agent: Agent, cwd: &Path) -> Result<Option<PathBuf>> {
    if agent == Agent::Paseo || !is_enabled(agent) {
        return Ok(None);
    }
    Ok(source(agent)?.memory_dir(cwd))
}

/// The adapter that also writes `agent`'s sessions, at the agent's default location; fails for agents unihistory can only read, for disabled agents, and for Paseo.
///
/// # Errors
///
/// Returns an error if locating the agent's default directory fails or if `agent` is read-only, disabled in this build, or [`Agent::Paseo`].
pub fn adapter(agent: Agent) -> Result<Box<dyn Adapter>> {
    let adapter: Box<dyn Adapter> = match agent {
        Agent::Pi | Agent::Omp => Box::new(PiAdapter::new(agent, PiAdapter::default_root(agent)?)),
        Agent::Claude => Box::new(ClaudeAdapter::new(ClaudeAdapter::default_root()?)),
        Agent::Codex => Box::new(CodexAdapter::new(CodexAdapter::default_root()?)),
        Agent::Opencode | Agent::Kilo => Box::new(OpencodeAdapter::new(
            agent,
            OpencodeAdapter::default_data(agent)?,
        )),
        Agent::Hermes => Box::new(HermesAdapter::new(HermesAdapter::default_home()?)),
        Agent::Mastracode => Box::new(MastracodeAdapter::new(MastracodeAdapter::default_db()?)),
        Agent::Devin => Box::new(DevinAdapter::new(DevinAdapter::default_db()?)),
        Agent::Copilot => Box::new(CopilotAdapter::new(CopilotAdapter::default_root()?)),
        Agent::Grok => Box::new(GrokAdapter::new(GrokAdapter::default_root()?)),
        Agent::Openhands => Box::new(OpenhandsAdapter::new(
            OpenhandsAdapter::default_conversations()?,
        )),
        Agent::Vibe => Box::new(VibeAdapter::new(VibeAdapter::default_sessions()?)),
        Agent::Qwen => Box::new(QwenAdapter::new(QwenAdapter::default_root()?)),
        Agent::Kimi => Box::new(KimiAdapter::new(KimiAdapter::default_root()?)),
        Agent::Muse => Box::new(MuseAdapter::new(MuseAdapter::default_root()?)),
        Agent::Antigravity => {
            Box::new(AntigravityAdapter::new(AntigravityAdapter::default_root()?))
        }
        Agent::Cursor => Box::new(CursorAdapter::new(CursorAdapter::default_root()?)),
        Agent::Dsh => Box::new(DshAdapter::new(DshAdapter::default_home()?)),
        // RikkaHub keeps its conversations on the phone, so only a backup handed to the adapter holds any.
        Agent::Rikkahub => Box::new(RikkahubAdapter::new(None)),
        // AfterChat exports live in Markdown files or ZIP archives handed to the adapter.
        #[cfg(feature = "afterchat")]
        Agent::Afterchat => Box::new(AfterchatAdapter::new(None)),
        #[cfg(not(feature = "afterchat"))]
        Agent::Afterchat => bail!(
            "afterchat support is disabled in this build; rebuild with the `afterchat` Cargo feature"
        ),
        Agent::Zcode => Box::new(ZcodeAdapter::new(
            ZcodeAdapter::default_db()?,
            ZcodeAdapter::default_artifacts()?,
        )),
        Agent::AntigravityDesktop | Agent::AntigravityIde | Agent::CursorIde | Agent::GrokWeb => {
            bail!("unihistory can only read {agent} sessions")
        }
        Agent::Paseo => bail!(
            "Paseo keeps no sessions of its own; unihistory reads and writes its agents through the sessions of their providers"
        ),
    };
    Ok(adapter)
}
