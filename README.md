# baton

Keep the conversations of your coding agents in one append-only history, back it up or sync it anywhere, and continue any of them in another agent.

baton reads and writes sessions of [pi](https://github.com/earendil-works/pi), [Oh My Pi](https://github.com/can1357/oh-my-pi) (`omp`), [Claude Code](https://github.com/anthropics/claude-code) (`claude`), [Codex](https://github.com/openai/codex) and [OpenCode](https://github.com/anomalyco/opencode), on Linux, macOS and Windows.

## Usage

Tagged versions are published on [Releases](https://github.com/MZWNET/baton/releases). For a preview of the latest code, download your platform's archive from the artifacts of the newest [Build](https://github.com/MZWNET/baton/actions/workflows/build.yml?query=branch%3Amaster) run.

```sh
cargo install --path crates/baton-cli

baton import                       # read new and changed sessions of every agent
baton list [--cwd] [--agent omp]
baton search <terms>
baton show <id>
baton export <id> --to claude      # write a new Claude Code session and print its id
baton resume <id> --in codex       # export, then open it in Codex
baton pack <id>... --output <file> # bundle sessions and their git repository into one file
baton unpack <file> [--into <dir>] # merge a bundle and restore its repository in a new directory
```

`<id>` is a baton session id, a unique prefix of it, or `agent:native_id` such as `omp:01a1a978`.

Imports are incremental and idempotent. A session exported to another agent and continued there flows back into the same baton session on the next import; when the baton session has moved on meanwhile, the continuation becomes a fork that records where it branched.

Bundles merge the same way imports do: unpacking one again changes nothing, and unpacking a bundle of a continuation appends it, or forks when both sides moved on. `baton pack --cwd` bundles every session of the current directory, and `--since <bundle>` packs only what an earlier bundle lacks; unpacking it takes the same `--since`.

A bundle also carries the git repository the sessions ran in: HEAD, the index and every file that is not ignored, on top of what the upstream remote already has (`--self-contained` carries the whole history, `--sessions-only` leaves the repository out). Unpacking rebuilds it in the directory given with `--into`, which must not exist yet, and checks it against the snapshot before anything changes. With `--worktree-of <clone>` it becomes a new worktree of an existing clone instead, on `baton/<branch>` when the clone already has the packed branch. Checked out submodules come back from their own remotes at the commits they were on, and Git LFS objects a server may lack go along, which then needs `git-lfs` to restore, set up already in a clone given to `--worktree-of`. Repositories in the middle of a merge or rebase, with unresolved conflicts or with changes inside a submodule are refused, and `git` has to be on `PATH`. When the project lands in another directory, the next export of each session tells the agent that it moved, so it knows the paths above still point to the old place. A directory outside any repository travels as its files that are not ignored, and comes back without a repository. What Claude Code remembers about the project goes along too, and is only written where it remembers nothing yet.

## Storage

```
<data>/sessions/<id>/events.jsonl   append-only events
<data>/sessions/<id>/meta.json      title, cwd, times and links to native sessions
<data>/blobs/<sha256>               images
```

`<data>` is `BATON_HOME`, or the platform data directory (`~/.local/share/baton` on Linux, `~/Library/Application Support/baton` on macOS, `%APPDATA%\baton\data` on Windows). Apart from `meta.json`, files are only ever added or appended to, so the directory suits incremental sync tools. Import cursors and the search index live in `BATON_CACHE_DIR` or the platform cache directory, and are rebuilt when missing.

## Worth knowing

- Agent sessions are only read during import. Exports create new sessions and never overwrite existing ones.
- Thinking is stored but never written back to an agent, tool calls are written as history and never run again, and auth, hooks and MCP settings are never touched.
- Each agent's own location variables are honored: `PI_CODING_AGENT_DIR`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME` and `XDG_DATA_HOME`.
- OpenCode sessions go through the `opencode` command, so it has to be on `PATH`.

## Credits

The session format research builds on [session-migrate](https://github.com/xhluca/session-migrate) and [omnisession](https://github.com/bvolpato/omnisession).

## License

[MIT](LICENSE)
