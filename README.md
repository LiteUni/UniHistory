# UniHistory

Keep the conversations of your coding agents in one append-only history, back it up or sync it anywhere, and continue any of them in another agent. Runs on Linux, macOS, and Windows.

## Supported agents

| Agent | `--agent` / `--to` / `--in` | Read / Write |
| --- | --- | --- |
| [pi](https://github.com/earendil-works/pi) | `pi` | Read / Write |
| [Oh My Pi](https://github.com/can1357/oh-my-pi) | `omp` | Read / Write |
| [Claude Code](https://github.com/anthropics/claude-code) | `claude` | Read / Write |
| [Codex](https://github.com/openai/codex) | `codex` | Read / Write |
| [OpenCode](https://github.com/anomalyco/opencode) | `opencode` | Read / Write |
| [Kilo Code](https://github.com/Kilo-Org/kilocode) | `kilo` | Read / Write |
| [Hermes Agent](https://github.com/NousResearch/hermes-agent) | `hermes` | Read / Write |
| [MastraCode](https://github.com/mastra-ai/mastra/tree/main/mastracode) | `mastracode` | Read / Write |
| [Devin CLI](https://docs.devin.ai/cli) | `devin` | Read / Write |
| [GitHub Copilot CLI](https://github.com/github/copilot-cli) | `copilot` | Read / Write |
| [Grok Build](https://github.com/xai-org/grok-build) | `grok` | Read / Write |
| [Grok](https://grok.com/) | `grok-web` | Read only |
| [OpenHands CLI](https://github.com/OpenHands/OpenHands-CLI) | `openhands` | Read / Write |
| [Mistral Vibe](https://github.com/mistralai/mistral-vibe) | `vibe` | Read / Write |
| [Qwen Code](https://github.com/QwenLM/qwen-code) | `qwen` | Read / Write |
| [Kimi Code](https://github.com/MoonshotAI/kimi-code) | `kimi` | Read / Write |
| [Muse Code](https://dev.meta.ai/docs/muse-code/) | `muse` | Read / Write |
| [Antigravity CLI](https://antigravity.google/docs/cli/) | `antigravity` | Read / Write |
| [Cursor Agent](https://cursor.com/cli) | `cursor` | Read / Write |
| [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) | `dsh` | Read / Write |
| [Antigravity](https://antigravity.google/) desktop app | `antigravity-desktop` | Read only |
| [Antigravity](https://antigravity.google/) IDE | `antigravity-ide` | Read only |
| [Cursor](https://cursor.com/) editor | `cursor-ide` | Read only |
| [Paseo](https://github.com/getpaseo/paseo) | `paseo` | Read / Write |
| [RikkaHub](https://github.com/rikkahub/rikkahub) | `rikkahub` | Read / Write |
| [ZCode](https://github.com/zai-org/ZCode) | `zcode` | Read / Write |
| [AfterChat](https://github.com/AfterThink/AfterChat-Script) | `afterchat` | Read / Write |

## Install

- Tagged versions are on [Releases](https://github.com/LiteUni/UniHistory/releases).
- Preview builds are in the artifacts of the newest [Build](https://github.com/LiteUni/UniHistory/actions/workflows/build.yml?query=branch%3Amaster) workflow run.
- Nix: `nix profile add github:LiteUni/UniHistory`, or use the flake's `overlays.default` (`pkgs.unihistory`).
- From source: `cargo install --path crates/unihistory-cli`.

## Usage

```sh
unihistory import [--agent omp] [--path <path>]      # read new and changed sessions
unihistory import --agent rikkahub --path <file>     # read the conversations of a RikkaHub backup
unihistory import --agent grok-web --path <path>     # read conversations from an official Grok data export
unihistory import --agent afterchat --path <path>    # read AfterChat Markdown files or a ZIP export
unihistory list [--cwd [<dir>]] [--agent omp]
unihistory show <id>
unihistory export <id> --to claude [--cwd <dir>]     # write a new Claude Code session and print its id
unihistory export <id> --to paseo --provider claude  # write it for Claude Code, then register it in Paseo
unihistory export <id> --to rikkahub --backup <file> # add the session to a RikkaHub backup
unihistory export <id> --to afterchat --path <path>  # write the session to an AfterChat file, directory, or ZIP archive
unihistory resume <id> --in codex [--cwd <dir>]      # export, then open it in Codex
unihistory materialize --in omp --in claude [--path <path>] # write every session into each agent, in the matching local project
unihistory pack [<id>...] [--cwd [<dir>]] [--import] -o <file> [--sessions-only | --self-contained] [--since <file>]
unihistory unpack <file> [--into <dir> [--worktree-of <dir>]] [--since <file>] [--sessions-only] [--in <agent>] [--backup <file>] [--path <path>]
unihistory migrate                                   # upgrade a data directory written by an older unihistory to the current format
```

`<id>` is a unihistory session id, a unique prefix of it, or `agent:native_id` such as `omp:01a1a978`. For `rikkahub:<id>`, import the backup first; for `grok-web:<id>`, import the export first; for `afterchat:<id>`, import the file, directory, or archive first.

### Syncing and continuing

- Imports are incremental and idempotent. With `--path` and no `--agent`, unihistory detects the matching agent for a file, archive, or store directory; pass `--agent` when a file format is shared between agents.
- A session exported to another agent and continued there flows back into the same unihistory session on the next import, as a fork if the unihistory session moved on meanwhile.
- `unihistory materialize --in <agent>` (repeatable) imports that agent, then writes every session it lacks on this machine so its resume list shows them; rerunning writes nothing new, except that if a newer unihistory writes that agent's sessions differently, it replaces any copy an older unihistory wrote there that was not continued in the agent.
- The data directory only ever gains files and session ids derive from the native session, so machines sync by copying files between data directories (for example through a git repository); a session continued on two machines keeps both branches, the newest is active and `unihistory show` lists the others.
- `export`, `resume`, and `materialize` place a session in the checkout under `UNIHISTORY_PROJECTS` with the same git identity (the git remote, `origin` preferred, or the root commit when either side has no remote, where the directory inside the repository already exists), falling back to `UNIHISTORY_PATH_MAP` and then the recorded directory; `list --cwd` also matches sessions recorded under another machine's path of the same repository.
- `unihistory pack` bundles sessions (every session in the current directory tree when neither `<id>` nor `--cwd` is given) into a zstd-compressed tar archive, printing only the packed session ids on stdout. Pass `--import` to import every agent first. Unless `--sessions-only` is given, the archive also carries the workspace state (`HEAD`, index, non-ignored files, submodule commits, Git LFS objects, and local agent memory) while leaving the sender's repository untouched; `--self-contained` includes full history instead of relying on the upstream remote, and `--since <file>` carries only what an earlier complete bundle lacks.
- `unihistory unpack` verifies the bundle and its workspace snapshot before merging sessions or writing to `--into <dir>` (or adding a new worktree under `--worktree-of <dir>`). Restoring a bundle with Git LFS objects requires `git-lfs`. Pass `--in <agent>` (repeatable) to materialize the unpacked sessions into those agents at the restored path, `--backup <file>` when `--in rikkahub` is selected, and `--path <path>` when `--in afterchat` is selected.

## Configuration

| Variable | Purpose |
| --- | --- |
| `UNIHISTORY_HOME` | Data directory; defaults to `~/.local/share/unihistory` (Linux), `~/Library/Application Support/unihistory` (macOS), `%APPDATA%\unihistory\data` (Windows) |
| `UNIHISTORY_HOST` | Identifies this machine in the synced data; defaults to the host name |
| `UNIHISTORY_CACHE_DIR` | Import cursors and the session index (rebuilt when missing); defaults to the platform cache directory |
| `UNIHISTORY_PROJECTS` | `PATH`-separated directories searched up to three levels deep for matching git checkouts |
| `UNIHISTORY_PATH_MAP` | `PATH`-separated `from=to` path prefix pairs used when no checkout matches (for example `/root/repos=/Users/me/repos`) |
| `RAYON_NUM_THREADS` | Limits the threads used by imports, `materialize`, and session index rebuilds, which use all CPU cores by default |
| `TZ` | Time zone for RikkaHub, AfterChat, and OpenHands timestamps that lack a UTC offset; defaults to the system zone |

Each agent's own location variables are honored, such as `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `PASEO_HOME`, `XDG_DATA_HOME`, and `XDG_CONFIG_HOME`.

## Worth knowing

- Agent sessions are only read during import; exports create new sessions and never overwrite existing ones.
- Before running `unihistory materialize --in codex`, close older Codex versions that do not use the shared `session_index.jsonl.lock` for title updates.
- Thinking is stored but never written back, tool calls are written as history and never run again, and auth, hooks, and MCP settings are untouched.
- Sessions exported to Claude Code, OpenCode, Kilo Code, DeepSeek Harness, pi, Oh My Pi, Grok Build, Devin, and ZCode keep the model each message was written with, as far as the source agent recorded it; Hermes and Muse Code get the session's last model, and Codex sessions carry no model and resume on Codex's own configured model. A provider or model the source agent did not record is left out or written as `<synthetic>`. Agents that resume on a session's model resume on its last one, and when the local install lacks that model the agent handles it as it handles a model it no longer offers: interactive Oh My Pi falls back to its default model, and it refuses to open the session with `-p` or in RPC or ACP mode.
- OpenCode and Kilo Code sessions go through the `opencode` and `kilo` commands on `PATH`, and the project directory must exist to receive a session.
- Paseo keeps no conversations of its own: unihistory imports a Paseo agent through its provider's session (Claude Code, Codex, OpenCode, Pi, Oh My Pi), so the chat stays one unihistory session.
- `export --to paseo` and `resume --in paseo` take `--provider`, while `materialize --in paseo` restores every session that was a Paseo agent somewhere under each provider it was registered with; registering goes through `paseo` and a running Paseo daemon, and when the daemon is not running `materialize --in paseo` writes only the provider sessions and warns that registration and deletion are skipped.
- DeepSeek Harness cannot open a session by id, so `unihistory resume --in dsh` starts `dsh web`, where the session is listed under its workspace or Ungrouped.
- RikkaHub runs on Android, so unihistory reads backups exported from the app; `--backup <file>` with `export` or `materialize` adds sessions to that backup and creates it when missing, and `resume` cannot open RikkaHub. Restoring a backup in the app replaces all of its conversations, so add sessions to a backup made right before restoring.
- Official Grok data exports are read from a `.zip` archive, unpacked export directory, or `prod-grok-backend.json` via `--path <path>`; `grok-web` is read only, so `export`, `materialize`, and `resume` cannot target it.
- AfterChat uses static Markdown files, directories, or ZIP archives: `import` and `export` accept a `.md` file, directory, or `.zip` archive via `--path <path>` (exporting never overwrites an existing `.md` file), `materialize` and `unpack` accept a directory or `.zip` archive, and `resume` cannot open AfterChat.
- ZCode sessions are read from and written to its CLI database `~/.zcode/cli/db/db.sqlite` (or `ZCODE_SESSION_DB_PATH`), so run `zcode` once before writing a session there. ZCode resumes on the session's last model only when the source agent recorded its provider, and otherwise asks for a model.

## Credits

The session format research builds on [session-migrate](https://github.com/xhluca/session-migrate) and [omnisession](https://github.com/bvolpato/omnisession). The AfterChat format implementation builds on [AfterChat-Script](https://github.com/AfterThink/AfterChat-Script) and [AfterChat-Converter](https://github.com/AfterThink/AfterChat-Converter).

## License

Core crates and all providers except `afterchat` are licensed under [MIT](LICENSE). [crates/providers/afterchat](crates/providers/afterchat/LICENSE) is licensed under GNU AGPL-3.0. Default builds include `afterchat` (`MIT AND AGPL-3.0-only`). For a pure-MIT build without `afterchat`, run `cargo build --locked --release -p unihistory-cli --no-default-features` (or `--workspace --no-default-features --exclude unihistory-provider-afterchat`), or set `enableAfterchat = false` in Nix.
