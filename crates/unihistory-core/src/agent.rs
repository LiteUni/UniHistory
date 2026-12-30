use std::{fmt, str};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error returned when parsing an unknown agent name.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("unknown agent `{value}`, expected one of: {}", agent_names())]
pub struct ParseAgentError {
    value: String,
}

fn agent_names() -> String {
    Agent::ALL.map(Agent::name).join(", ")
}

/// A coding agent whose sessions unihistory reads, and writes unless it can only read them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Agent {
    /// [pi](https://github.com/earendil-works/pi), which keeps sessions under `~/.pi/agent`.
    Pi,
    /// [Oh My Pi](https://github.com/can1357/oh-my-pi), a fork of pi that keeps sessions under `~/.omp/agent`.
    Omp,
    /// [Claude Code](https://github.com/anthropics/claude-code), which keeps sessions under `~/.claude/projects`.
    Claude,
    /// [Codex](https://github.com/openai/codex), which keeps rollouts under `~/.codex/sessions`.
    Codex,
    /// [OpenCode](https://github.com/anomalyco/opencode), which keeps sessions in its SQLite database.
    Opencode,
    /// [Kilo Code](https://github.com/Kilo-Org/kilocode), a fork of OpenCode that keeps sessions in its SQLite database.
    Kilo,
    /// [Hermes Agent](https://github.com/NousResearch/hermes-agent), which keeps sessions in `~/.hermes/state.db`.
    Hermes,
    /// [MastraCode](https://github.com/mastra-ai/mastra/tree/main/mastracode), which keeps threads in its SQLite database `mastra.db`.
    Mastracode,
    /// [Devin CLI](https://docs.devin.ai/cli), which keeps sessions in `~/.local/share/devin/cli/sessions.db`.
    Devin,
    /// [GitHub Copilot CLI](https://github.com/github/copilot-cli), which keeps sessions under `~/.copilot/session-state`.
    Copilot,
    /// [Grok Build](https://github.com/xai-org/grok-build), which keeps sessions under `~/.grok/sessions`.
    Grok,
    /// [Grok](https://grok.com/), whose official data exports unihistory reads conversations from; read only.
    GrokWeb,
    /// [OpenHands CLI](https://github.com/OpenHands/OpenHands-CLI), which keeps conversations under `~/.openhands/conversations`.
    Openhands,
    /// [Mistral Vibe](https://github.com/mistralai/mistral-vibe), which keeps sessions under `~/.vibe/logs/session`.
    Vibe,
    /// [Qwen Code](https://github.com/QwenLM/qwen-code), which keeps chats under `~/.qwen/projects`.
    Qwen,
    /// [Kimi Code](https://github.com/MoonshotAI/kimi-code), which keeps sessions under `~/.kimi-code/sessions`.
    Kimi,
    /// [Muse Code](https://dev.meta.ai/docs/muse-code/), which keeps sessions under `~/.local/share/muse/sessions`.
    Muse,
    /// [Antigravity CLI](https://antigravity.google/docs/cli/), which keeps conversations under `~/.gemini/antigravity-cli`.
    Antigravity,
    /// The [Antigravity](https://antigravity.google/) desktop app, which keeps conversations under `~/.gemini/antigravity`; read only.
    AntigravityDesktop,
    /// The [Antigravity](https://antigravity.google/) IDE, which keeps conversation logs under `~/.gemini/antigravity-ide`; read only.
    AntigravityIde,
    /// [Cursor Agent](https://cursor.com/cli), which keeps chats under `~/.cursor/chats`.
    Cursor,
    /// [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness), which keeps sessions under `~/.dsh/sessions`.
    Dsh,
    /// The [Cursor](https://cursor.com/) editor, which keeps chats in its global state database; read only.
    CursorIde,
    /// [Paseo](https://github.com/getpaseo/paseo), which registers sessions from other agents.
    Paseo,
    /// [RikkaHub](https://github.com/rikkahub/rikkahub), an Android app whose backups unihistory reads conversations from and adds them to.
    Rikkahub,
    /// [ZCode](https://github.com/zai-org/ZCode), which keeps sessions in its SQLite database `~/.zcode/cli/db/db.sqlite`.
    Zcode,
    /// [AfterChat](https://github.com/AfterThink/AfterChat-Script), a userscript whose Markdown and ZIP exports unihistory reads conversations from and writes them to.
    Afterchat,
}

impl Agent {
    /// Every supported agent, in the order imports visit them.
    pub const ALL: [Self; 27] = [
        Self::Pi,
        Self::Omp,
        Self::Claude,
        Self::Codex,
        Self::Opencode,
        Self::Kilo,
        Self::Hermes,
        Self::Mastracode,
        Self::Devin,
        Self::Copilot,
        Self::Grok,
        Self::GrokWeb,
        Self::Openhands,
        Self::Vibe,
        Self::Qwen,
        Self::Kimi,
        Self::Muse,
        Self::Antigravity,
        Self::AntigravityDesktop,
        Self::AntigravityIde,
        Self::Cursor,
        Self::Dsh,
        Self::CursorIde,
        Self::Paseo,
        Self::Rikkahub,
        Self::Zcode,
        Self::Afterchat,
    ];

    /// The name used on the command line, in `agent:native_id` references, and in stored events.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Omp => "omp",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Kilo => "kilo",
            Self::Hermes => "hermes",
            Self::Mastracode => "mastracode",
            Self::Devin => "devin",
            Self::Copilot => "copilot",
            Self::Grok => "grok",
            Self::GrokWeb => "grok-web",
            Self::Openhands => "openhands",
            Self::Vibe => "vibe",
            Self::Qwen => "qwen",
            Self::Kimi => "kimi",
            Self::Muse => "muse",
            Self::Antigravity => "antigravity",
            Self::AntigravityDesktop => "antigravity-desktop",
            Self::AntigravityIde => "antigravity-ide",
            Self::Cursor => "cursor",
            Self::Dsh => "dsh",
            Self::CursorIde => "cursor-ide",
            Self::Paseo => "paseo",
            Self::Rikkahub => "rikkahub",
            Self::Zcode => "zcode",
            Self::Afterchat => "afterchat",
        }
    }
}

impl fmt::Display for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl str::FromStr for Agent {
    type Err = ParseAgentError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|agent| agent.name() == value)
            .ok_or_else(|| ParseAgentError {
                value: value.to_owned(),
            })
    }
}
