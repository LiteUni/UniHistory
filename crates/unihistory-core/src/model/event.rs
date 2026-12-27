use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Agent, Body, hash, time};

const FORMAT_VERSION: u32 = 1;

/// One event in a compressed session segment.
///
/// Events form a tree through `parent`, and the active branch ends at the newest leaf. An id hashes the body together with the parent id, so equal content with equal history always gets the same id, whichever agent it was imported from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// The version of the event format.
    #[serde(rename = "v")]
    pub version: u32,
    /// SHA-256 of the canonical JSON of `kind`, `payload`, and `parent`.
    pub id: String,
    /// The id of the previous event, or `None` for the first one.
    pub parent: Option<String>,
    /// When the event happened, as an RFC 3339 timestamp in UTC.
    #[serde(rename = "ts")]
    pub timestamp: String,
    /// Where the event was imported from, or `None` for an event unihistory wrote itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// What the event says.
    #[serde(flatten)]
    pub body: Body,
}

/// The native session an event was imported from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// The agent of the native session.
    pub agent: Agent,
    /// The agent's id for the native session.
    pub native_id: String,
    /// The agent's id for the entry the event came from, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_entry_id: Option<String>,
}

/// An event read from a native session, before it is placed in a chain and given an id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    /// When the event happened, as an RFC 3339 timestamp in UTC.
    pub timestamp: String,
    /// The agent's id for the entry the event came from.
    pub native_entry_id: Option<String>,
    /// What the event says.
    pub body: Body,
}

impl Event {
    pub(crate) fn id_for(parent: Option<&str>, body: &Body) -> String {
        let mut value = serde_json::to_value(body).expect("event bodies serialize to JSON");
        value["parent"] = parent.map_or(Value::Null, |parent| Value::String(parent.to_owned()));
        hash::canonical_sha256(b"", &value)
    }

    // An event unihistory writes itself, such as a note that the project of a session moved.
    pub(crate) fn authored(parent: Option<String>, body: Body) -> Self {
        Self {
            version: FORMAT_VERSION,
            id: Self::id_for(parent.as_deref(), &body),
            parent,
            timestamp: time::now(),
            origin: None,
            body,
        }
    }

    // Whether the version and id still match the body and parent, which tampering or corruption breaks.
    pub(crate) fn is_intact(&self) -> bool {
        self.version == FORMAT_VERSION
            && self.id == Self::id_for(self.parent.as_deref(), &self.body)
    }

    /// Turns drafts into a chain of events following `parent`, each event the parent of the next.
    ///
    /// ```
    /// use unihistory_core::{Agent, Assistant, Body, Draft, Event};
    ///
    /// let draft = |text: &str| Draft {
    ///     timestamp: "2026-01-01T00:00:00.000Z".into(),
    ///     native_entry_id: None,
    ///     body: Body::Assistant(Assistant { text: text.into() }),
    /// };
    /// let events = Event::chain([draft("a"), draft("b")], None, Agent::Pi, "session");
    /// assert_eq!(events[1].parent.as_deref(), Some(events[0].id.as_str()));
    /// ```
    pub fn chain(
        drafts: impl IntoIterator<Item = Draft>,
        mut parent: Option<String>,
        agent: Agent,
        native_id: &str,
    ) -> Vec<Self> {
        let mut events = Vec::new();
        for draft in drafts {
            let id = Self::id_for(parent.as_deref(), &draft.body);
            events.push(Self {
                version: FORMAT_VERSION,
                parent: parent.replace(id.clone()),
                id,
                timestamp: draft.timestamp,
                origin: Some(Origin {
                    agent,
                    native_id: native_id.to_owned(),
                    native_entry_id: draft.native_entry_id,
                }),
                body: draft.body,
            });
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::{Draft, Event};
    use crate::{Agent, Body, User};

    fn user(text: &str) -> Draft {
        Draft {
            timestamp: "2026-01-01T00:00:00.000Z".into(),
            native_entry_id: None,
            body: Body::User(User {
                text: text.into(),
                images: vec![],
            }),
        }
    }

    #[test]
    fn ids_depend_on_content_and_ancestry_only() {
        let first = Event::chain([user("a"), user("b")], None, Agent::Pi, "x");
        let mut moved = user("a");
        moved.timestamp = "2030-01-01T00:00:00.000Z".into();
        let second = Event::chain([moved, user("b")], None, Agent::Claude, "y");
        assert_eq!(
            first[1].id, second[1].id,
            "the same history imported from another agent must deduplicate"
        );
        let rooted = Event::chain([user("b")], None, Agent::Pi, "x");
        assert_ne!(
            rooted[0].id, first[1].id,
            "an id must commit to the whole history before the event"
        );
    }

    #[test]
    fn events_serialize_to_the_stored_line_format() {
        let event = &Event::chain([user("hi")], None, Agent::Omp, "n")[0];
        let line = serde_json::to_string(event).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            serde_json::json!({
                "v": 1,
                "id": event.id,
                "parent": null,
                "ts": "2026-01-01T00:00:00.000Z",
                "origin": {"agent": "omp", "native_id": "n"},
                "kind": "user",
                "payload": {"text": "hi"}
            })
        );
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), *event);
    }

    #[test]
    fn tampered_body_or_version_fails_integrity_check() {
        let mut event = Event::chain([user("hi")], None, Agent::Pi, "n").remove(0);
        let line = serde_json::to_string(&event).unwrap();
        assert!(serde_json::from_str::<Event>(&line).unwrap().is_intact());

        let authored = Event::authored(
            Some(event.id.clone()),
            Body::User(User {
                text: "note".into(),
                images: vec![],
            }),
        );
        assert!(authored.origin.is_none());
        assert!(authored.is_intact());
        let authored_line = serde_json::to_string(&authored).unwrap();
        assert!(!authored_line.contains("\"origin\""));
        assert!(
            serde_json::from_str::<Event>(&authored_line)
                .unwrap()
                .is_intact()
        );

        let mut tampered_body = event.clone();
        tampered_body.body = Body::User(User {
            text: "bye".into(),
            images: vec![],
        });
        assert!(!tampered_body.is_intact());

        event.version += 1;
        assert!(!event.is_intact());
    }
}
