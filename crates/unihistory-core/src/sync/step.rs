use std::collections::{HashMap, HashSet};

use crate::{Body, Cursor, Draft, Event, Session, replay};

// What to do with the drafts of a native read
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(super) enum Step {
    // Nothing new; the native session ends at this event
    Synced(Option<String>),
    Append {
        base: Option<String>,
        drafts: Vec<Draft>,
    },
    Fork {
        base: Option<String>,
        drafts: Vec<Draft>,
    },
}

// The drafts continue `base`, past any thinking and meta events stored after it, such as a model `reimport` backfilled
pub(super) fn continuation(session: &Session, base: Option<String>, drafts: Vec<Draft>) -> Step {
    if drafts.is_empty() {
        return Step::Synced(base);
    }
    match session.leaf() {
        leaf if leaf == base.as_deref() => Step::Append { base, drafts },
        Some(leaf) if trails(session, leaf, base.as_deref()) => Step::Append {
            base: Some(leaf.to_owned()),
            drafts,
        },
        _ => Step::Fork { base, drafts },
    }
}

// The session was imported from this native session, so their events share ids, apart from thinking and meta events only one side has
pub(super) fn reimport(session: &Session, cursor: Option<&Cursor>, drafts: Vec<Draft>) -> Step {
    let mut non_replayable_children: HashMap<Option<&str>, Vec<&str>> = HashMap::new();
    for event in session.events() {
        if !event.body.replayable() {
            non_replayable_children
                .entry(event.parent.as_deref())
                .or_default()
                .push(event.id.as_str());
        }
    }
    let mut position = None;
    let mut matched = 0;
    for (index, draft) in drafts.iter().enumerate() {
        match matching(
            session,
            &non_replayable_children,
            position.as_deref(),
            &draft.body,
        ) {
            Some(id) => {
                position = Some(id);
                matched = index + 1;
            }
            // An older unihistory did not read it
            None if !draft.body.replayable() => {}
            None => break,
        }
    }
    let leaf = session.leaf();
    // A continuation must not branch off trailing thinking or meta events
    if let Some(leaf) = leaf
        && trails(session, leaf, position.as_deref())
    {
        position = Some(leaf.to_owned());
    }
    let backfill = position.as_deref().and_then(|position| {
        let (index, native) = drafts[..matched]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, draft)| replay::model(&draft.body).map(|model| (index, model)))?;
        let path = session.path_to(position);
        let stored = path
            .iter()
            .rev()
            .find_map(|event| replay::model(&event.body));
        let last = path.last()?;
        (Some(native) != stored).then_some((index, &last.timestamp))
    });
    if matched == drafts.len() && (backfill.is_none() || leaf != position.as_deref()) {
        return Step::Synced(position);
    }
    let base = position;
    // Only this native session moved the leaf, so its own branch switches become branches here too
    let owned =
        leaf == base.as_deref() || cursor.is_some_and(|cursor| leaf == cursor.event.as_deref());
    let drafts: Vec<Draft> = drafts
        .into_iter()
        .enumerate()
        .filter_map(|(index, mut draft)| match backfill {
            Some((model_index, timestamp)) if index == model_index => {
                // Keep the backfill after its base when leaves are ordered by timestamp
                draft.timestamp.clone_from(timestamp);
                Some(draft)
            }
            _ => (index >= matched).then_some(draft),
        })
        .collect();
    if owned {
        Step::Append { base, drafts }
    } else {
        Step::Fork { base, drafts }
    }
}

// The stored event with `body` that continues `position`, possibly past stored thinking and meta events.
fn matching(
    session: &Session,
    non_replayable_children: &HashMap<Option<&str>, Vec<&str>>,
    position: Option<&str>,
    body: &Body,
) -> Option<String> {
    let mut stack = vec![position];
    let mut visited = HashSet::new();
    while let Some(current) = stack.pop() {
        if !visited.insert(current) {
            continue;
        }
        let id = Event::id_for(current, body);
        if session.contains(&id) {
            return Some(id);
        }
        if let Some(children) = non_replayable_children.get(&current) {
            stack.extend(children.iter().rev().copied().map(Some));
        }
    }
    None
}

// Whether `leaf` follows `position` past stored thinking and meta events only.
fn trails(session: &Session, leaf: &str, position: Option<&str>) -> bool {
    let mut current = session.event(leaf);
    let mut visited = HashSet::new();
    while let Some(event) = current {
        if !visited.insert(event.id.as_str()) || event.body.replayable() {
            return false;
        }
        if event.parent.as_deref() == position {
            return true;
        }
        current = event
            .parent
            .as_deref()
            .and_then(|parent| session.event(parent));
    }
    false
}

// The native session was exported from here, so its prefix only matches after replay normalization
pub(super) fn backflow(
    session: &Session,
    exported: usize,
    reached: Option<&str>,
    note: Option<&str>,
    note_after: Option<usize>,
    drafts: Vec<Draft>,
) -> Step {
    let path = reached.map_or_else(|| session.path(), |event| session.path_to(event));
    let ours = replay::events(&path);
    let Some(start) = align(&drafts, &ours, exported, note, note_after) else {
        // An emptied native session has nothing left to copy
        if drafts.is_empty() {
            return Step::Synced(None);
        }
        return Step::Fork { base: None, drafts };
    };
    let drafts: Vec<Draft> = drafts.into_iter().skip(start).collect();
    let base = reached.map_or_else(
        || {
            if ours.len() > exported {
                exported.checked_sub(1).map(|index| ours[index].id.clone())
            } else {
                session.leaf().map(String::from)
            }
        },
        |reached| Some(reached.to_owned()),
    );
    continuation(session, base, drafts)
}

fn is_note(draft: &Draft, note: Option<&str>) -> bool {
    matches!((&draft.body, note), (Body::User(user), Some(note)) if user.text == note)
}

// Index just past the native drafts that replay the first `exported` events (excluding the relocation note at `note_after`).
fn align(
    drafts: &[Draft],
    ours: &[&Event],
    exported: usize,
    note: Option<&str>,
    note_after: Option<usize>,
) -> Option<usize> {
    if ours.len() < exported {
        return None;
    }
    let start = drafts
        .iter()
        .rposition(|draft| draft.body.is_reset())
        .map_or(0, |index| index + 1);
    let mut theirs = Vec::with_capacity(exported);
    let mut skipped_note = false;
    for (index, draft) in drafts.iter().enumerate().skip(start) {
        if theirs.len() == exported {
            break;
        }
        if !skipped_note && note_after == Some(theirs.len()) && is_note(draft, note) {
            skipped_note = true;
            continue;
        }
        if draft.body.replayable() {
            theirs.push(index);
        }
    }
    if theirs.len() < exported {
        return None;
    }
    let matches = replay::digest(theirs.iter().map(|&index| &drafts[index].body))
        == replay::digest(ours[..exported].iter().map(|event| &event.body));
    if !matches {
        return None;
    }
    let mut next = theirs.last().map_or(start, |&last| last + 1);
    if !skipped_note
        && note_after == Some(exported)
        && drafts.get(next).is_some_and(|draft| is_note(draft, note))
    {
        next += 1;
    }
    Some(next)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Step, backflow, continuation, reimport};
    use crate::{Agent, Assistant, Body, Draft, Event, Session, SessionMeta, User};

    fn drafts(bodies: &[Body]) -> Vec<Draft> {
        bodies
            .iter()
            .map(|body| Draft {
                timestamp: "2026-01-01T00:00:00.000Z".into(),
                native_entry_id: None,
                body: body.clone(),
            })
            .collect()
    }

    fn user(text: &str) -> Body {
        Body::User(User {
            text: text.into(),
            images: vec![],
        })
    }

    fn assistant(text: &str) -> Body {
        Body::Assistant(Assistant { text: text.into() })
    }

    fn model() -> Body {
        Body::Meta(json!({"type": "model", "model": "m"}))
    }

    // A session imported with `bodies`, and the ids of its events
    fn stored(bodies: &[Body]) -> (Session, Vec<String>) {
        let mut read = drafts(bodies);
        for (index, draft) in read.iter_mut().enumerate() {
            draft.timestamp = format!("2026-01-01T00:00:{index:02}.000Z");
        }
        let events = Event::chain(read, None, Agent::Pi, "native");
        let ids = events.iter().map(|event| event.id.clone()).collect();
        let meta = SessionMeta {
            id: "session".into(),
            title: None,
            cwd: None,
            project: None,
            created: String::new(),
            updated: String::new(),
            parent: None,
            links: vec![],
            moved_from: None,
        };
        (Session::new(meta, events), ids)
    }

    #[test]
    fn a_skipped_model_is_backfilled_after_the_last_match() {
        let (session, ids) = stored(&[user("u"), assistant("a")]);
        let read = drafts(&[user("u"), model(), assistant("a")]);
        let mut expected = drafts(&[model()]);
        expected[0].timestamp = "2026-01-01T00:00:01.000Z".into();
        assert_eq!(
            reimport(&session, None, read),
            Step::Append {
                base: Some(ids[1].clone()),
                drafts: expected,
            }
        );
    }

    #[test]
    fn a_model_already_stored_at_the_leaf_is_not_backfilled() {
        let (session, ids) = stored(&[
            user("u"),
            Body::Meta(json!({"type": "model", "model": "old"})),
            assistant("a"),
            model(),
        ]);
        let read = drafts(&[user("u"), model(), assistant("a")]);
        assert_eq!(
            reimport(&session, None, read),
            Step::Synced(Some(ids[3].clone()))
        );
    }

    #[test]
    fn a_stored_meta_the_drafts_lack_is_passed_over() {
        let (session, ids) = stored(&[user("u"), model(), assistant("a")]);
        let read = drafts(&[user("u"), assistant("a")]);
        assert_eq!(
            reimport(&session, None, read),
            Step::Synced(Some(ids[2].clone()))
        );
    }

    #[test]
    fn new_drafts_after_a_skipped_meta_continue_the_last_match() {
        let (session, ids) = stored(&[user("u"), assistant("a")]);
        let read = drafts(&[user("u"), model(), assistant("a"), user("u2")]);
        let mut expected = drafts(&[model(), user("u2")]);
        expected[0].timestamp = "2026-01-01T00:00:01.000Z".into();
        assert_eq!(
            reimport(&session, None, read),
            Step::Append {
                base: Some(ids[1].clone()),
                drafts: expected,
            }
        );
    }

    #[test]
    fn a_skipped_model_does_not_fork_an_older_native_branch() {
        let (session, ids) = stored(&[user("u"), assistant("a"), user("x")]);
        let read = drafts(&[user("u"), model(), assistant("a")]);
        assert_eq!(
            reimport(&session, None, read),
            Step::Synced(Some(ids[1].clone()))
        );
    }

    #[test]
    fn new_drafts_continue_a_trailing_stored_meta() {
        let (session, ids) = stored(&[user("u"), assistant("a"), model()]);
        let read = drafts(&[user("u"), assistant("a"), user("u2")]);
        assert_eq!(
            reimport(&session, None, read),
            Step::Append {
                base: Some(ids[2].clone()),
                drafts: drafts(&[user("u2")]),
            }
        );
    }

    #[test]
    fn diverging_drafts_fork_where_they_leave_the_session() {
        let (session, ids) = stored(&[user("u"), assistant("a"), user("u2"), assistant("a2")]);
        let read = drafts(&[user("u"), assistant("a"), user("u3"), assistant("a3")]);
        assert_eq!(
            reimport(&session, None, read),
            Step::Fork {
                base: Some(ids[1].clone()),
                drafts: drafts(&[user("u3"), assistant("a3")]),
            }
        );
    }

    #[test]
    fn an_incremental_read_continues_a_trailing_stored_meta() {
        let (session, ids) = stored(&[user("u"), assistant("a"), model()]);
        let read = drafts(&[user("u2")]);
        assert_eq!(
            continuation(&session, Some(ids[1].clone()), read),
            Step::Append {
                base: Some(ids[2].clone()),
                drafts: drafts(&[user("u2")]),
            }
        );
    }

    #[test]
    fn a_backflow_continues_a_trailing_stored_meta() {
        let (session, ids) = stored(&[user("u"), assistant("a"), model()]);
        let read = drafts(&[user("u"), assistant("a"), user("u2")]);
        assert_eq!(
            backflow(&session, 2, Some(ids[1].as_str()), None, None, read),
            Step::Append {
                base: Some(ids[2].clone()),
                drafts: drafts(&[user("u2")]),
            }
        );
    }

    #[test]
    fn a_backflow_skips_the_relocation_note_with_or_without_followup() {
        let (session, ids) = stored(&[user("u"), assistant("a")]);
        let note = "Note from unihistory: moved.";

        let note_only = drafts(&[user("u"), assistant("a"), user(note)]);
        assert_eq!(
            backflow(
                &session,
                2,
                Some(ids[1].as_str()),
                Some(note),
                Some(2),
                note_only
            ),
            Step::Synced(Some(ids[1].clone()))
        );

        let with_followup = drafts(&[user("u"), assistant("a"), user(note), user("u2")]);
        assert_eq!(
            backflow(
                &session,
                2,
                Some(ids[1].as_str()),
                Some(note),
                Some(2),
                with_followup
            ),
            Step::Append {
                base: Some(ids[1].clone()),
                drafts: drafts(&[user("u2")]),
            }
        );

        // Second full backflow after exported_events grew past the original note position.
        let (continued, continued_ids) = stored(&[user("u"), assistant("a"), user("u2")]);
        let second_full_read = drafts(&[
            user("u"),
            assistant("a"),
            user(note),
            user("u2"),
            user("u3"),
        ]);
        assert_eq!(
            backflow(
                &continued,
                3,
                Some(continued_ids[2].as_str()),
                Some(note),
                Some(2),
                second_full_read
            ),
            Step::Append {
                base: Some(continued_ids[2].clone()),
                drafts: drafts(&[user("u3")]),
            }
        );

        let different_user = drafts(&[user("u"), assistant("a"), user("real followup")]);
        assert_eq!(
            backflow(
                &session,
                2,
                Some(ids[1].as_str()),
                Some(note),
                Some(2),
                different_user
            ),
            Step::Append {
                base: Some(ids[1].clone()),
                drafts: drafts(&[user("real followup")]),
            }
        );
    }

    #[test]
    fn an_incremental_read_forks_where_the_session_moved_on() {
        let (session, ids) = stored(&[user("u"), assistant("a"), user("u3")]);
        let read = drafts(&[user("u2")]);
        assert_eq!(
            continuation(&session, Some(ids[1].clone()), read),
            Step::Fork {
                base: Some(ids[1].clone()),
                drafts: drafts(&[user("u2")]),
            }
        );
    }
}
