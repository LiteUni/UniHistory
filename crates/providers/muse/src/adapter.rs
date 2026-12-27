use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};
use jiff::tz::TimeZone;
use unihistory_adapter_support::model::UNKNOWN;
use unihistory_adapter_support::{files, identifiers, program};
use unihistory_core::{
    Adapter, Agent, Blobs, Cursor, Export, NativeRead, NativeSession, Source, Stamp, journal, time,
};
use uuid::Uuid;

use crate::parser::LogParser;
use crate::writer::LogWriter;

/// Sessions of [Muse Code](https://dev.meta.ai/docs/muse-code/): `sessions/YYYY/MM/DD/<session uuid>/session.jsonl` under its data directory.
///
/// Muse keeps neither image bytes nor summaries in its logs, so unihistory writes them as marked text that Muse replays to the model and unihistory reads back; subagent logs stay out.
#[derive(Debug)]
pub struct MuseAdapter {
    root: PathBuf,
}

impl MuseAdapter {
    /// An adapter for the Muse data directory `root`.
    #[must_use]
    pub const fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The data directory: `$XDG_DATA_HOME/muse`, or else `~/.local/share/muse`, on every platform.
    ///
    /// # Errors
    ///
    /// Returns an error if `XDG_DATA_HOME` is unset or empty and the home directory cannot be located.
    pub fn default_root() -> Result<PathBuf> {
        Ok(files::xdg_data_home()?.join("muse"))
    }

    // A session directory is named after the session's UUID; subagent logs lie deeper.
    fn probe(log: &Path) -> Result<Option<NativeSession>> {
        let Some(id) = log
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .filter(|name| Uuid::parse_str(name).is_ok())
        else {
            return Ok(None);
        };
        if !log.is_file() {
            return Ok(None);
        }
        Ok(Some(NativeSession {
            id: id.to_owned(),
            path: log.to_path_buf(),
            stamp: Stamp::of(log)?,
            title: None,
        }))
    }
}

impl Source for MuseAdapter {
    fn agent(&self) -> Agent {
        Agent::Muse
    }

    fn discover(&self, path: Option<&Path>) -> Result<Vec<NativeSession>> {
        let root = path.unwrap_or(&self.root);
        if root.is_file() {
            return Ok(Self::probe(root)?.into_iter().collect());
        }
        let mut sessions = Vec::new();
        for year in files::read_dir(&root.join("sessions"))? {
            for month in files::read_dir(&year)? {
                for day in files::read_dir(&month)? {
                    for dir in files::read_dir(&day)? {
                        if let Some(session) = Self::probe(&dir.join("session.jsonl"))? {
                            sessions.push(session);
                        }
                    }
                }
            }
        }
        Ok(sessions)
    }

    fn read(
        &self,
        session: &NativeSession,
        cursor: Option<&Cursor>,
        _blobs: &Blobs,
    ) -> Result<NativeRead> {
        journal::read(&session.path, cursor, |leaf| {
            LogParser::new(&session.id, leaf)
        })
    }
}

impl Adapter for MuseAdapter {
    fn writer_version(&self) -> u32 {
        1
    }

    fn write(&self, export: &Export<'_>, _blobs: &Blobs) -> Result<NativeSession> {
        let created = export.created;
        let Some(started) = time::parse(created) else {
            bail!("session creation time `{created}` is not RFC 3339");
        };
        // Muse generates time ordered ids and files sessions under their local creation date.
        let id =
            identifiers::session_v7(export.seed, started.as_millisecond().max(0).cast_unsigned())
                .to_string();
        let model = export
            .models
            .last()
            .map_or(UNKNOWN, |model| model.split().1);
        let mut writer = LogWriter::new(&id, created, &export.cwd.to_string_lossy(), model);
        writer.push_events(export.events);
        let local = TimeZone::system().to_datetime(started);
        let path = self
            .root
            .join("sessions")
            .join(local.strftime("%Y").to_string())
            .join(local.strftime("%m").to_string())
            .join(local.strftime("%d").to_string())
            .join(&id)
            .join("session.jsonl");
        files::create_new(&path, writer.finish().as_bytes())?;
        Ok(NativeSession {
            id,
            stamp: Stamp::of(&path)?,
            path,
            title: None,
        })
    }

    fn remove(&self, session: &NativeSession) -> Result<()> {
        files::remove_file(&session.path)?;
        files::remove_empty_dir(
            session
                .path
                .parent()
                .expect("session files have a directory"),
        )
    }

    // Muse refuses to resume a session in another workspace than its own.
    fn resume_command(&self, session: &NativeSession, cwd: &Path) -> Command {
        let mut command = program::command("muse");
        command.arg("resume").arg(&session.id).current_dir(cwd);
        command
    }
}
