use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use unihistory_adapter_support::{files, identifiers, json, program};
use unihistory_core::{
    Adapter, Agent, Blobs, Body, Cursor, Draft, Export, Info, NativeRead, NativeSession, Progress,
    Source, Stamp, time,
};
use uuid::Uuid;

use crate::parser;
use crate::writer::EventWriter;

// The exact times of the events unihistory wrote, which OpenHands ignores and its own naive timestamps cannot carry.
const RECORDED_TIMES: &str = "unihistory_times.json";

/// Conversations of [OpenHands CLI](https://github.com/OpenHands/OpenHands-CLI): `<conversation uuid hex>/events/event-<index>-<event id>.json` in its conversations directory, one file per event.
///
/// OpenHands keeps no title; subagent conversations are nested inside their parent's directory and stay out.
#[derive(Debug)]
pub struct OpenhandsAdapter {
    conversations: PathBuf,
}

impl OpenhandsAdapter {
    /// An adapter for the OpenHands conversations directory `conversations`.
    #[must_use]
    pub const fn new(conversations: PathBuf) -> Self {
        Self { conversations }
    }

    /// The conversations directory: `OPENHANDS_CONVERSATIONS_DIR`, or else `conversations` in `OPENHANDS_PERSISTENCE_DIR` or `~/.openhands`.
    ///
    /// # Errors
    ///
    /// Returns an error if `OPENHANDS_CONVERSATIONS_DIR` and `OPENHANDS_PERSISTENCE_DIR` are unset or empty and the home directory cannot be located.
    pub fn default_conversations() -> Result<PathBuf> {
        if let Some(dir) = files::env_dir("OPENHANDS_CONVERSATIONS_DIR") {
            return Ok(dir);
        }
        let persistence = match files::env_dir("OPENHANDS_PERSISTENCE_DIR") {
            Some(dir) => dir,
            None => files::home()?.join(".openhands"),
        };
        Ok(persistence.join("conversations"))
    }

    // A conversation directory is named after the conversation's UUID without dashes.
    fn probe(dir: &Path) -> Result<Option<NativeSession>> {
        if !dir.is_dir() {
            return Ok(None);
        }
        let Some(id) = dir
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| name.len() == 32)
            .and_then(|name| Uuid::parse_str(name).ok())
        else {
            return Ok(None);
        };
        let count = event_count(dir)?;
        if count == 0 {
            return Ok(None);
        }
        // Events are added as new files and never rewritten.
        let added = Stamp::of(&dir.join("events"))?;
        Ok(Some(NativeSession {
            id: id.hyphenated().to_string(),
            path: dir.to_path_buf(),
            stamp: Stamp {
                size: count as u64,
                mtime: added.mtime,
            },
            title: None,
        }))
    }
}

fn event_index(name: &OsStr) -> Option<usize> {
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "OpenHands matches lowercase .json filenames"
    )]
    name.to_str()
        .filter(|name| name.ends_with(".json"))
        .and_then(|name| name.strip_prefix("event-"))
        .and_then(|rest| rest.split('-').next())
        .and_then(|index| index.parse::<usize>().ok())
}

// Counts contiguous event indices from zero without sorting or storing every event path.
fn event_count(dir: &Path) -> Result<usize> {
    let events = dir.join("events");
    let entries = match fs::read_dir(&events) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error).with_context(|| format!("reading {}", events.display())),
    };
    let mut seen = HashSet::new();
    for entry in entries {
        if let Some(index) = event_index(&entry?.file_name()) {
            seen.insert(index);
        }
    }
    let mut count = 0;
    while seen.contains(&count) {
        count += 1;
    }
    Ok(count)
}

// The event files in index order, up to the first missing index, where OpenHands stops reading too.
fn event_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut by_index = BTreeMap::new();
    for path in files::read_dir(&dir.join("events"))? {
        if let Some(index) = path.file_name().and_then(event_index) {
            by_index.entry(index).or_insert(path);
        }
    }
    let mut found = Vec::new();
    while let Some(path) = by_index.remove(&found.len()) {
        found.push(path);
    }
    Ok(found)
}

impl Source for OpenhandsAdapter {
    fn agent(&self) -> Agent {
        Agent::Openhands
    }

    fn discover(&self, path: Option<&Path>) -> Result<Vec<NativeSession>> {
        let root = path.unwrap_or(&self.conversations);
        if root.join("events").is_dir() {
            return Ok(Self::probe(root)?.into_iter().collect());
        }
        let mut sessions = Vec::new();
        for dir in files::read_dir(root)? {
            if let Some(session) = Self::probe(&dir)? {
                sessions.push(session);
            }
        }
        Ok(sessions)
    }

    fn read(
        &self,
        session: &NativeSession,
        _cursor: Option<&Cursor>,
        blobs: &Blobs,
    ) -> Result<NativeRead> {
        let mut created = None;
        let mut fallback = String::new();
        let mut drafts = Vec::new();
        let recorded = recorded_times(&session.path)?;
        for (index, path) in event_files(&session.path)?.into_iter().enumerate() {
            let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            let event: Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?;
            if index == 0 {
                created = parser::time(&event, &recorded)?;
                fallback = created.clone().unwrap_or_else(time::now);
            }
            drafts.extend(parser::drafts(&event, &recorded, &fallback, blobs)?);
        }
        // The workspace is recorded only once OpenHands has run the conversation, and moves to wherever it resumes.
        let state = fs::read(session.path.join("base_state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let cwd = state
            .as_ref()
            .and_then(|state| json::string(&state["workspace"]["working_dir"]));
        if let Some(first) = drafts.first()
            && let Some(model) = state
                .as_ref()
                .and_then(|state| json::string(&state["agent"]["llm"]["model"]))
        {
            drafts.insert(
                0,
                Draft {
                    timestamp: first.timestamp.clone(),
                    native_entry_id: None,
                    body: Body::Meta(json!({"type": "model", "model": model})),
                },
            );
        }
        Ok(NativeRead {
            info: Info {
                cwd,
                title: None,
                created,
            },
            drafts,
            continued: false,
            progress: Progress::default(),
        })
    }
}

// The event times unihistory recorded when writing the conversation, if it did.
fn recorded_times(dir: &Path) -> Result<BTreeMap<String, String>> {
    let path = dir.join(RECORDED_TIMES);
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

impl Adapter for OpenhandsAdapter {
    // Without `base_state.json` OpenHands builds a fresh state around the events when it resumes them.
    fn write(&self, export: &Export<'_>, blobs: &Blobs) -> Result<NativeSession> {
        let id = identifiers::session_v4(export.seed);
        let mut writer = EventWriter::new(blobs);
        writer.push_events(export.created, export.events)?;
        let dir = self.conversations.join(id.simple().to_string());
        fs::create_dir_all(&self.conversations)?;
        let (events, times) = writer.finish();
        files::create_dir_with(&dir, || {
            for (index, event) in events.iter().enumerate() {
                let event_id = event["id"].as_str().expect("written events have ids");
                let path = dir
                    .join("events")
                    .join(format!("event-{index:05}-{event_id}.json"));
                files::create_new(&path, format!("{event}\n").as_bytes())?;
            }
            let times = format!("{}\n", serde_json::to_string(&times)?);
            files::create_new(&dir.join(RECORDED_TIMES), times.as_bytes())?;

            Ok(Self::probe(&dir)?.expect("a written conversation is a conversation"))
        })
    }

    fn remove(&self, _session: &NativeSession) -> Result<()> {
        bail!("OpenHands cannot safely identify which event files were created by an export")
    }

    // The workspace is wherever OpenHands runs, so it resumes in the session's directory.
    fn resume_command(&self, session: &NativeSession, cwd: &Path) -> Command {
        let mut command = program::command("openhands");
        command.arg("--resume").arg(&session.id).current_dir(cwd);
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_and_read_agree_on_unpadded_and_duplicate_indices() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = Blobs::new(dir.path().join("blobs"));
        let conversations = dir.path().join("conversations");
        let events_dir = conversations
            .join("99e61c51f6e945cc93b022fee3a459f4")
            .join("events");
        fs::create_dir_all(&events_dir).unwrap();
        for index in 0..11 {
            let event = json!({
                "id": format!("e{index}"),
                "timestamp": format!("2026-01-01T09:00:{index:02}.000000"),
                "kind": "MessageEvent",
                "source": "user",
                "llm_message": {"role": "user", "content": [{"type": "text", "text": format!("msg {index}")}]},
            });
            fs::write(
                events_dir.join(format!("event-{index}-e{index}.json")),
                event.to_string(),
            )
            .unwrap();
        }
        let duplicate = json!({
            "id": "dup",
            "timestamp": "2026-01-01T09:00:00.000000",
            "kind": "MessageEvent",
            "source": "user",
            "llm_message": {"role": "user", "content": [{"type": "text", "text": "dup 0"}]},
        });
        fs::write(events_dir.join("event-0-dup.json"), duplicate.to_string()).unwrap();

        let adapter = OpenhandsAdapter::new(conversations);
        let sessions = adapter.discover(None).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].stamp.size, 11);

        let read = adapter.read(&sessions[0], None, &blobs).unwrap();
        let texts: Vec<String> = read
            .drafts
            .iter()
            .map(|draft| draft.body.text().into_owned())
            .collect();
        let mut expected: Vec<String> = (1..11).map(|index| format!("msg {index}")).collect();
        expected.insert(0, "dup 0".to_owned());
        assert_eq!(texts, expected);
    }
}
