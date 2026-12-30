use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use unihistory_core::{Agent, UniHistory};

use crate::commands::{export, import, list, materialize, migrate, pack, resume, show, unpack};
use crate::resolve;

#[derive(Parser)]
#[command(
    name = "unihistory",
    version,
    about = "Keep coding agent conversations in one append-only history and continue them in any agent"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Import native sessions, reading only what changed since the last import.
    Import {
        /// Only this agent.
        #[arg(long)]
        agent: Option<Agent>,
        #[expect(
            clippy::doc_markdown,
            reason = "clap renders doc comments literally in --help"
        )]
        /// A session file, a RikkaHub backup, a Grok web export, an AfterChat file or archive, or an agent home to scan instead of the default one.
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// List sessions, most recently updated first.
    List {
        /// Only sessions from this directory, the current one when given without a value.
        #[arg(long, num_args = 0..=1, default_missing_value = ".", value_parser = resolve::directory)]
        cwd: Option<PathBuf>,
        /// Only sessions linked to this agent.
        #[arg(long)]
        agent: Option<Agent>,
    },
    /// Print the active history of a session.
    Show {
        #[expect(
            clippy::doc_markdown,
            reason = "clap renders doc comments literally in --help"
        )]
        /// Session id, a unique prefix of it, or agent:native_id.
        id: String,
    },
    /// Write a session as a new native session and print its native id.
    Export {
        #[expect(
            clippy::doc_markdown,
            reason = "clap renders doc comments literally in --help"
        )]
        /// Session id, a unique prefix of it, or agent:native_id.
        id: String,
        #[arg(long)]
        to: Agent,
        /// Provider to register in Paseo.
        #[arg(long)]
        provider: Option<Agent>,
        /// RikkaHub backup to add the session to, created when it does not exist.
        #[arg(long)]
        backup: Option<PathBuf>,
        #[expect(
            clippy::doc_markdown,
            reason = "clap renders doc comments literally in --help"
        )]
        /// AfterChat Markdown file, directory, or ZIP archive to write the session to, created when it does not exist.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Project directory of the native session, the session's own by default.
        #[arg(long, value_parser = resolve::directory)]
        cwd: Option<PathBuf>,
    },
    /// Export a session, then open it in the agent.
    Resume {
        #[expect(
            clippy::doc_markdown,
            reason = "clap renders doc comments literally in --help"
        )]
        /// Session id, a unique prefix of it, or agent:native_id.
        id: String,
        #[arg(long = "in", value_name = "AGENT")]
        agent: Agent,
        /// Provider to register in Paseo.
        #[arg(long)]
        provider: Option<Agent>,
        /// Project directory of the native session, the session's own by default.
        #[arg(long, value_parser = resolve::directory)]
        cwd: Option<PathBuf>,
    },
    /// Copy all sessions into the selected agents' native stores.
    Materialize {
        /// Agent to materialize into; may be repeated.
        #[arg(long = "in", value_name = "AGENT", required = true)]
        agents: Vec<Agent>,
        /// RikkaHub backup to add the sessions to, created when it does not exist.
        #[arg(long)]
        backup: Option<PathBuf>,
        #[expect(
            clippy::doc_markdown,
            reason = "clap renders doc comments literally in --help"
        )]
        /// AfterChat directory or ZIP archive to write the sessions to, created when it does not exist.
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Bundle sessions into one file that another data directory can unpack.
    Pack {
        #[expect(
            clippy::doc_markdown,
            reason = "clap renders doc comments literally in --help"
        )]
        /// Session ids, unique prefixes of them, or agent:native_id.
        ids: Vec<String>,
        /// Also every session from this directory tree, the current one when given without a value.
        #[arg(long, num_args = 0..=1, default_missing_value = ".", value_parser = resolve::directory)]
        cwd: Option<PathBuf>,
        /// Import sessions from every agent before selecting and packing.
        #[arg(long)]
        import: bool,
        /// The bundle to write, which must not exist yet.
        #[arg(short, long)]
        output: PathBuf,
        /// Leave out the git repository the sessions ran in.
        #[arg(long)]
        sessions_only: bool,
        /// Carry the whole history of the repository instead of fetching what its upstream remote has.
        #[arg(long, conflicts_with = "sessions_only")]
        self_contained: bool,
        /// Carry only what this earlier bundle lacks.
        #[arg(long)]
        since: Option<PathBuf>,
    },
    /// Merge the sessions of a bundle into this data directory and restore their repository.
    Unpack {
        /// The bundle to read.
        file: PathBuf,
        /// A new directory to restore the repository in.
        #[arg(long)]
        into: Option<PathBuf>,
        /// Add the repository as a new worktree of this existing clone instead of cloning it anew.
        #[arg(long, requires = "into", value_parser = resolve::directory)]
        worktree_of: Option<PathBuf>,
        /// The earlier bundle an incremental one was packed on top of.
        #[arg(long)]
        since: Option<PathBuf>,
        /// Only merge the sessions.
        #[arg(long, conflicts_with = "into")]
        sessions_only: bool,
        /// Agent to materialize the unpacked sessions into; may be repeated.
        #[arg(long = "in", value_name = "AGENT")]
        agents: Vec<Agent>,
        /// RikkaHub backup to add the sessions to, created when it does not exist.
        #[arg(long)]
        backup: Option<PathBuf>,
        #[expect(
            clippy::doc_markdown,
            reason = "clap renders doc comments literally in --help"
        )]
        /// AfterChat directory or ZIP archive to write the sessions to, created when it does not exist.
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Convert a data directory written by an older unihistory to the current layout.
    Migrate,
}

impl Cli {
    pub(crate) fn run(self) -> Result<()> {
        // Opening fails on the old layout that migrating converts.
        if matches!(self.command, Command::Migrate) {
            return migrate::run();
        }
        let mut unihistory = UniHistory::open()?;
        match self.command {
            Command::Import { agent, path } => import::run(&mut unihistory, agent, path.as_deref()),
            Command::List { cwd, agent } => list::run(&unihistory, cwd.as_deref(), agent),
            Command::Show { id } => show::run(&unihistory, &id),
            Command::Export {
                id,
                to,
                provider,
                backup,
                path,
                cwd,
            } => export::run(
                &unihistory,
                &id,
                to,
                provider,
                backup.as_deref(),
                path.as_deref(),
                cwd.as_deref(),
            ),
            Command::Resume {
                id,
                agent,
                provider,
                cwd,
            } => resume::run(unihistory, &id, agent, provider, cwd.as_deref()),
            Command::Materialize {
                agents,
                backup,
                path,
            } => materialize::run(&mut unihistory, &agents, backup.as_deref(), path.as_deref()),
            Command::Pack {
                ids,
                cwd,
                import,
                output,
                sessions_only,
                self_contained,
                since,
            } => {
                let contents = unihistory_bundle::Contents {
                    workspace: !sessions_only,
                    self_contained,
                    since,
                };
                pack::run(
                    &mut unihistory,
                    &ids,
                    cwd.as_deref(),
                    import,
                    &output,
                    &contents,
                )
            }
            Command::Unpack {
                file,
                into,
                worktree_of,
                since,
                sessions_only,
                agents,
                backup,
                path,
            } => {
                let destination = unihistory_bundle::Destination {
                    into: into.as_deref(),
                    worktree_of: worktree_of.as_deref(),
                    since: since.as_deref(),
                    sessions_only,
                };
                unpack::run(
                    &mut unihistory,
                    &file,
                    &destination,
                    &agents,
                    backup.as_deref(),
                    path.as_deref(),
                )
            }
            Command::Migrate => unreachable!("migrate runs without opening"),
        }
    }
}
