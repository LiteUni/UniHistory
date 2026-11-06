//! End-to-end runs of the `baton` binary against isolated agent stores: incremental imports, backflow, forks and search.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

struct Home {
    dir: TempDir,
}

impl Home {
    fn new() -> Home {
        let home = Home {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(home.project()).unwrap();
        home
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn project(&self) -> PathBuf {
        self.path("project")
    }

    // Agents keep their stores under HOME on Unix and USERPROFILE on Windows
    fn baton(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_baton"))
            .args(args)
            .current_dir(self.project())
            .env("HOME", self.dir.path())
            .env("USERPROFILE", self.dir.path())
            .env("BATON_HOME", self.path("baton"))
            .env("BATON_CACHE_DIR", self.path("cache"))
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("XDG_DATA_HOME")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "baton {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn sessions(&self) -> Vec<String> {
        self.baton(&["list"])
            .lines()
            .map(|line| line.split_whitespace().next().unwrap().to_owned())
            .collect()
    }

    fn event_count(&self, session: &str) -> usize {
        fs::read_to_string(self.path(&format!("baton/sessions/{session}/events.jsonl")))
            .unwrap()
            .lines()
            .count()
    }

    fn pi_file(&self) -> PathBuf {
        self.path(".pi/agent/sessions/--work--/2026-01-01T00-00-00-000Z_pi-1.jsonl")
    }

    // Exports into the project directory, where baton runs, and returns the native id
    fn export(&self, session: &str, agent: &str) -> String {
        self.baton(&["export", session, "--to", agent, "--cwd", "."])
            .trim()
            .to_owned()
    }

    // Exports only ever go into the project directory, so Claude Code has a single project
    fn claude_transcript(&self, id: &str) -> PathBuf {
        let project = fs::read_dir(self.path(".claude/projects"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        project.join(format!("{id}.jsonl"))
    }
}

fn jsonl(records: &[Value]) -> String {
    records.iter().map(|record| format!("{record}\n")).collect()
}

fn append(path: &Path, records: &[Value]) {
    use std::io::Write;

    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(jsonl(records).as_bytes()).unwrap();
}

fn header(cwd: &str) -> Value {
    json!({"type": "session", "version": 3, "id": "pi-1", "timestamp": "2026-01-01T00:00:00.000Z", "cwd": cwd})
}

fn entry(id: &str, parent: Option<&str>, second: u32, message: Value) -> Value {
    json!({"type": "message", "id": id, "parentId": parent, "timestamp": format!("2026-01-01T00:00:{second:02}.000Z"), "message": message})
}

fn ask(id: &str, parent: Option<&str>, second: u32, text: &str) -> Value {
    entry(id, parent, second, json!({"role": "user", "content": text}))
}

fn answer(id: &str, parent: &str, second: u32, text: &str) -> Value {
    entry(
        id,
        Some(parent),
        second,
        json!({"role": "assistant", "content": [{"type": "text", "text": text}], "stopReason": "stop"}),
    )
}

fn write_pi(home: &Home, records: &[Value]) {
    fs::create_dir_all(home.pi_file().parent().unwrap()).unwrap();
    fs::write(home.pi_file(), jsonl(records)).unwrap();
}

#[test]
fn import_reads_appended_lines_once_and_follows_branches() {
    let home = Home::new();
    write_pi(
        &home,
        &[
            header("/work"),
            ask("a1", None, 1, "first question"),
            answer("a2", "a1", 2, "first answer"),
        ],
    );
    assert!(home.baton(&["import"]).contains("1 new"));
    assert!(
        home.path("cache/state.db").is_file(),
        "cursors live in BATON_CACHE_DIR"
    );
    assert!(
        home.baton(&["import"])
            .contains("0 new, 0 updated, 0 forked, 1 unchanged")
    );
    let session = home.sessions().remove(0);

    append(
        &home.pi_file(),
        &[
            ask("a3", Some("a2"), 3, "second question"),
            answer("a4", "a3", 4, "second answer"),
        ],
    );
    let output = home.baton(&["import"]);
    assert!(
        output.contains(&format!("update  {session}  +2")),
        "{output}"
    );
    assert_eq!(home.event_count(&session), 4);

    append(
        &home.pi_file(),
        &[ask("b1", Some("a2"), 5, "branch question")],
    );
    assert!(home.baton(&["import"]).contains("+1"));
    let shown = home.baton(&["show", &session]);
    assert!(
        shown.contains("branch question") && !shown.contains("second question"),
        "{shown}"
    );

    let text = fs::read_to_string(home.pi_file()).unwrap();
    fs::write(
        home.pi_file(),
        text.replace("\"cwd\":\"/work\"", "\"cwd\":\"/moved\""),
    )
    .unwrap();
    assert!(home.baton(&["import"]).contains("0 updated"));
    assert_eq!(home.event_count(&session), 5);
}

#[test]
fn exported_sessions_flow_back_and_a_diverged_source_forks() {
    let home = Home::new();
    write_pi(
        &home,
        &[
            header("/work"),
            ask("a1", None, 1, "question one"),
            answer("a2", "a1", 2, "answer one"),
        ],
    );
    home.baton(&["import"]);
    let session = home.sessions().remove(0);
    let claude_id = home.export(&session, "claude");
    let output = home.baton(&["import"]);
    assert!(output.contains("0 new, 0 updated, 0 forked"), "{output}");

    let transcript = home.claude_transcript(&claude_id);
    let last = fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .filter_map(|line| {
            serde_json::from_str::<Value>(line).ok()?["uuid"]
                .as_str()
                .map(String::from)
        })
        .next_back()
        .unwrap();
    let project = home.project();
    let record = |uuid: &str, parent: &str, kind: &str, content: Value| {
        json!({"type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": claude_id, "isSidechain": false,
               "cwd": project, "timestamp": "2026-01-02T00:00:00.000Z", "message": {"role": kind, "content": content}})
    };
    append(
        &transcript,
        &[
            record("c1", &last, "user", json!("question two")),
            record(
                "c2",
                "c1",
                "assistant",
                json!([{"type": "text", "text": "answer two"}]),
            ),
        ],
    );
    let output = home.baton(&["import", "--agent", "claude"]);
    assert!(
        output.contains(&format!("update  {session}  +2")),
        "{output}"
    );
    assert!(home.baton(&["show", &session]).contains("answer two"));

    append(
        &home.pi_file(),
        &[ask("a3", Some("a2"), 3, "pi only question")],
    );
    let output = home.baton(&["import", "--agent", "pi"]);
    let fork = output
        .lines()
        .find_map(|line| line.strip_prefix("fork    "))
        .unwrap_or_else(|| panic!("expected a fork: {output}"))
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    let shown = home.baton(&["show", &fork]);
    assert!(
        shown.contains(&format!("forked   from {session}")),
        "{shown}"
    );
    assert!(
        shown.contains("pi only question")
            && shown.contains("answer one")
            && !shown.contains("answer two")
    );
    assert!(
        home.baton(&["import"])
            .contains("0 new, 0 updated, 0 forked")
    );
    assert!(
        home.baton(&["show", &format!("claude:{}", &claude_id[..8])])
            .contains(&session)
    );
}

#[test]
fn exports_record_the_absolute_project_directory() {
    let home = Home::new();
    write_pi(&home, &[header("/work"), ask("a1", None, 1, "question")]);
    home.baton(&["import"]);
    let session = home.sessions().remove(0);
    let claude_id = home.export(&session, "claude");
    let text = fs::read_to_string(home.claude_transcript(&claude_id)).unwrap();
    let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let cwd = first["cwd"].as_str().unwrap();
    assert!(
        Path::new(cwd).is_absolute() && cwd.ends_with("project"),
        "`--cwd .` reaches the agent as the project directory: {cwd}"
    );
}

#[test]
fn an_emptied_export_leaves_its_session_alone() {
    let home = Home::new();
    write_pi(
        &home,
        &[
            header("/work"),
            ask("a1", None, 1, "question"),
            answer("a2", "a1", 2, "answer"),
        ],
    );
    home.baton(&["import"]);
    let session = home.sessions().remove(0);
    let claude_id = home.export(&session, "claude");
    fs::write(home.claude_transcript(&claude_id), "").unwrap();
    let output = home.baton(&["import"]);
    assert!(
        output.contains("0 new, 0 updated, 0 forked, 2 unchanged"),
        "{output}"
    );
    assert_eq!(home.event_count(&session), 2);
}

#[test]
fn every_file_agent_reads_its_own_export_back_unchanged() {
    let home = Home::new();
    let image = "cGl4ZWxz";
    write_pi(
        &home,
        &[
            header("/work"),
            entry(
                "a1",
                None,
                1,
                json!({"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image", "data": image, "mimeType": "image/png"}]}),
            ),
            entry(
                "a2",
                Some("a1"),
                2,
                json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hmm", "thinkingSignature": "sig"},
                {"type": "text", "text": "reading"},
                {"type": "toolCall", "id": "call|1", "name": "read", "arguments": {"path": "a"}},
                {"type": "toolCall", "id": "call|2", "name": "bash", "arguments": {"command": "false"}},
            ], "stopReason": "toolUse"}),
            ),
            entry(
                "a3",
                Some("a2"),
                3,
                json!({"role": "toolResult", "toolCallId": "call|1", "toolName": "read", "content": [{"type": "text", "text": "contents"}, {"type": "image", "data": image, "mimeType": "image/png"}], "isError": false}),
            ),
            entry(
                "a4",
                Some("a3"),
                4,
                json!({"role": "toolResult", "toolCallId": "call|2", "toolName": "bash", "content": [{"type": "text", "text": "failed"}], "isError": true}),
            ),
            json!({"type": "compaction", "id": "c1", "parentId": "a4", "timestamp": "2026-01-01T00:00:05.000Z", "summary": "summary", "firstKeptEntryId": "a1", "tokensBefore": 1}),
            ask("a5", Some("c1"), 6, "after compaction"),
            answer("a6", "a5", 7, "done"),
            json!({"type": "session_info", "id": "s1", "parentId": "a6", "timestamp": "2026-01-01T00:00:08.000Z", "name": "Round trip"}),
        ],
    );
    home.baton(&["import"]);
    let session = home.sessions().remove(0);
    for agent in ["pi", "omp", "claude", "codex"] {
        home.export(&session, agent);
    }
    let output = home.baton(&["import"]);
    assert!(
        output.contains("0 new, 0 updated, 0 forked, 5 unchanged"),
        "{output}"
    );
    let listed = home.baton(&["list", "--agent", "codex"]);
    assert!(
        listed.contains(&session) && listed.contains("Round trip"),
        "{listed}"
    );
}

#[test]
fn sessions_are_searchable_and_resolvable_by_prefix() {
    let home = Home::new();
    write_pi(
        &home,
        &[
            header("/work"),
            ask("a1", None, 1, "where is the 配置文件"),
            answer("a2", "a1", 2, "in the repo"),
        ],
    );
    home.baton(&["import"]);
    let session = home.sessions().remove(0);
    assert!(home.baton(&["search", "配置文件"]).contains(&session));
    assert!(home.baton(&["search", "WHERE", "the"]).contains(&session));
    assert!(
        home.baton(&["search", "配置", "where"]).contains(&session),
        "terms shorter than a trigram are still found"
    );
    assert!(home.baton(&["search", "nowhere"]).is_empty());
    assert!(
        home.baton(&["search", "%"]).is_empty(),
        "a wildcard character in a term only matches itself"
    );
    assert!(home.baton(&["list", "--agent", "pi"]).contains(&session));
    assert!(!home.baton(&["list", "--agent", "codex"]).contains(&session));
    assert!(
        home.baton(&["show", &session[..13]])
            .contains("where is the")
    );
    assert!(
        home.baton(&["show", "pi:pi-1"])
            .contains(&format!("id       {session}"))
    );
}

// Continues a session in Claude Code with one more exchange and imports it back
fn continue_in_claude(home: &Home, session: &str, question: &str, answer: &str) {
    let claude_id = home.export(session, "claude");
    let transcript = home.claude_transcript(&claude_id);
    let last = fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .filter_map(|line| {
            serde_json::from_str::<Value>(line).ok()?["uuid"]
                .as_str()
                .map(String::from)
        })
        .next_back()
        .unwrap();
    let record = |uuid: &str, parent: &str, kind: &str, content: Value| {
        json!({"type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": claude_id, "isSidechain": false,
               "timestamp": "2026-01-02T00:00:00.000Z", "message": {"role": kind, "content": content}})
    };
    append(
        &transcript,
        &[
            record("q", &last, "user", json!(question)),
            record(
                "a",
                "q",
                "assistant",
                json!([{"type": "text", "text": answer}]),
            ),
        ],
    );
    home.baton(&["import", "--agent", "claude"]);
}

#[test]
fn bundles_carry_sessions_between_data_directories_and_merge_back() {
    let sender = Home::new();
    write_pi(
        &sender,
        &[
            header("/work"),
            ask("a1", None, 1, "first question"),
            answer("a2", "a1", 2, "first answer"),
        ],
    );
    sender.baton(&["import"]);
    let session = sender.sessions().remove(0);
    let bundle = sender.path("first.baton");
    let bundle = bundle.to_str().unwrap();
    sender.baton(&["pack", &session[..8], "--sessions-only", "--output", bundle]);

    let first = Home::new();
    assert!(
        first
            .baton(&["unpack", bundle])
            .contains(&format!("new     {session}"))
    );
    assert!(
        first
            .baton(&["unpack", bundle])
            .contains(&format!("same    {session}")),
        "unpacking twice changes nothing"
    );
    assert!(first.baton(&["show", &session]).contains("first answer"));
    continue_in_claude(&first, &session, "second question", "second answer");
    let reply = first.path("reply.baton");
    let reply = reply.to_str().unwrap();
    first.baton(&["pack", &session, "--sessions-only", "--output", reply]);

    let output = sender.baton(&["unpack", reply]);
    assert!(
        output.contains(&format!("update  {session}  +2")),
        "a session that stayed put takes the continuation: {output}"
    );
    assert!(sender.baton(&["show", &session]).contains("second answer"));

    let second = Home::new();
    second.baton(&["unpack", bundle]);
    continue_in_claude(&second, &session, "other question", "other answer");
    let output = second.baton(&["unpack", reply]);
    let fork = output
        .lines()
        .find_map(|line| line.strip_prefix("fork    "))
        .unwrap_or_else(|| panic!("expected a fork: {output}"))
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    assert!(
        second
            .baton(&["unpack", reply])
            .contains(&format!("same    {session}")),
        "a branch that already forked goes to the same fork"
    );
    let shown = second.baton(&["show", &fork]);
    assert!(
        shown.contains(&format!("forked   from {session}"))
            && shown.contains("second answer")
            && !shown.contains("other answer"),
        "{shown}"
    );
    assert!(second.baton(&["show", &session]).contains("other answer"));
}

#[test]
fn an_edited_bundle_is_refused() {
    let home = Home::new();
    write_pi(&home, &[header("/work"), ask("a1", None, 1, "question")]);
    home.baton(&["import"]);
    let session = home.sessions().remove(0);
    let events = home.path(&format!("baton/sessions/{session}/events.jsonl"));
    let text = fs::read_to_string(&events).unwrap();
    fs::write(&events, text.replace("question", "edited")).unwrap();
    let bundle = home.path("edited.baton");
    home.baton(&[
        "pack",
        &session,
        "--sessions-only",
        "--output",
        bundle.to_str().unwrap(),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args(["unpack", bundle.to_str().unwrap()])
        .env("BATON_HOME", home.path("other"))
        .env("BATON_CACHE_DIR", home.path("other-cache"))
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("does not match its contents"),
        "{error}"
    );
    assert!(!home.path("other/sessions").exists(), "nothing is merged");
}

// A directory the way agents record it: with symbolic links resolved on Unix, like macOS's /var, and without the `\\?\` prefix canonical paths get on Windows
fn native_directory(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        dir.to_path_buf()
    } else {
        fs::canonicalize(dir).unwrap()
    }
}

// Runs git in `dir` with an identity of its own, since HOME holds no configuration
fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// Every file of the git directory with its contents, to tell whether anything was written there
fn git_directory(repository: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(dir: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, files);
            } else {
                let contents = fs::read(&path).unwrap();
                files.push((path, contents));
            }
        }
    }
    let mut files = Vec::new();
    walk(&repository.join(".git"), &mut files);
    files.sort();
    files
}

// A repository with a pushed commit, an unpushed one, and staged, unstaged, untracked and ignored changes, plus a pi session in its `sub` directory
fn dirty_repository(home: &Home) -> PathBuf {
    let origin = home.path("origin.git");
    let repository = home.path("repository");
    git(
        home.dir.path(),
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(
        home.dir.path(),
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            repository.to_str().unwrap(),
        ],
    );
    fs::create_dir_all(repository.join("sub")).unwrap();
    fs::write(repository.join(".gitignore"), "build/\n").unwrap();
    fs::write(repository.join("a.txt"), "one\n").unwrap();
    fs::write(repository.join("sub/b.txt"), "two\n").unwrap();
    git(&repository, &["add", "--all"]);
    git(&repository, &["commit", "--quiet", "-m", "pushed"]);
    git(
        &repository,
        &["push", "--quiet", "-u", "origin", "HEAD:main"],
    );
    fs::write(repository.join("a.txt"), "one more\n").unwrap();
    git(&repository, &["commit", "--quiet", "-am", "unpushed"]);
    fs::write(repository.join("staged.txt"), "staged\n").unwrap();
    git(&repository, &["add", "staged.txt"]);
    fs::write(repository.join("sub/b.txt"), "two, edited\n").unwrap();
    fs::write(repository.join("untracked.txt"), "untracked\n").unwrap();
    fs::create_dir_all(repository.join("build")).unwrap();
    fs::write(repository.join("build/output"), "ignored\n").unwrap();
    let cwd = native_directory(&repository.join("sub"));
    write_pi(
        home,
        &[
            header(cwd.to_str().unwrap()),
            ask("a1", None, 1, "where were we"),
        ],
    );
    repository
}

#[test]
fn bundles_restore_the_exact_repository_state_in_a_new_directory() {
    let sender = Home::new();
    let repository = dirty_repository(&sender);
    fs::write(repository.join("intended.txt"), "intended\n").unwrap();
    git(&repository, &["add", "--intent-to-add", "intended.txt"]);
    sender.baton(&["import"]);
    let session = sender.sessions().remove(0);
    let before = git_directory(&repository);
    let bundle = sender.path("work.baton");
    sender.baton(&["pack", &session, "--output", bundle.to_str().unwrap()]);
    assert!(
        git_directory(&repository) == before,
        "packing writes nothing to the repository"
    );

    let receiver = Home::new();
    let target = receiver.path("restored");
    let output = receiver.baton(&[
        "unpack",
        bundle.to_str().unwrap(),
        "--into",
        target.to_str().unwrap(),
    ]);
    assert!(
        output.contains("restored ") && output.contains(&format!("new     {session}")),
        "{output}"
    );
    let status = |dir: &Path| git(dir, &["status", "--porcelain=v2", "--branch"]);
    assert_eq!(status(&target), status(&repository));
    assert!(!target.join("build").exists(), "ignored files stay behind");
    assert_eq!(
        fs::read_to_string(target.join("sub/b.txt")).unwrap(),
        "two, edited\n"
    );
    let shown = receiver.baton(&["show", &session]);
    let restored = native_directory(&target);
    assert!(
        shown.contains(&format!("cwd      {}", restored.join("sub").display())),
        "the session moves along with its repository: {shown}"
    );

    let error = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "unpack",
            bundle.to_str().unwrap(),
            "--into",
            target.to_str().unwrap(),
        ])
        .env("BATON_HOME", receiver.path("baton"))
        .env("BATON_CACHE_DIR", receiver.path("cache"))
        .output()
        .unwrap();
    assert!(
        !error.status.success(),
        "an existing directory is never written into"
    );

    let whole = sender.path("whole.baton");
    sender.baton(&[
        "pack",
        &session,
        "--self-contained",
        "--output",
        whole.to_str().unwrap(),
    ]);
    fs::remove_dir_all(sender.path("origin.git")).unwrap();
    let elsewhere = receiver.path("elsewhere");
    receiver.baton(&[
        "unpack",
        whole.to_str().unwrap(),
        "--into",
        elsewhere.to_str().unwrap(),
    ]);
    assert_eq!(
        status(&elsewhere),
        status(&repository),
        "a self-contained bundle needs no remote"
    );
    let shown = receiver.baton(&["show", &session]);
    assert!(
        shown.contains(&format!(
            "cwd      {}",
            native_directory(&elsewhere).join("sub").display()
        )),
        "a known session continues where its workspace was restored last: {shown}"
    );
}

#[test]
fn a_repository_in_the_middle_of_a_merge_is_not_packed() {
    let home = Home::new();
    let repository = dirty_repository(&home);
    git(&repository, &["stash", "--include-untracked", "--quiet"]);
    git(
        &repository,
        &["checkout", "--quiet", "-b", "other", "HEAD~1"],
    );
    fs::write(repository.join("a.txt"), "conflicting\n").unwrap();
    git(&repository, &["commit", "--quiet", "-am", "other"]);
    git(&repository, &["checkout", "--quiet", "-"]);
    let merge = Command::new("git")
        .current_dir(&repository)
        .args(["merge", "other"])
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        !merge.status.success(),
        "the merge has to stop on a conflict"
    );
    home.baton(&["import"]);
    let session = home.sessions().remove(0);
    let output = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "pack",
            &session,
            "--output",
            home.path("x.baton").to_str().unwrap(),
        ])
        .env("BATON_HOME", home.path("baton"))
        .env("BATON_CACHE_DIR", home.path("cache"))
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("in progress"),
        "{error}"
    );
    assert!(!home.path("x.baton").exists());
}

#[test]
fn bundles_restore_plain_directories_with_what_their_agents_remember() {
    let sender = Home::new();
    let project = sender.path("plain");
    fs::create_dir_all(project.join("notes")).unwrap();
    fs::create_dir_all(project.join("cache")).unwrap();
    fs::write(project.join(".gitignore"), "cache/\n").unwrap();
    fs::write(project.join("notes/todo.md"), "ship it\n").unwrap();
    fs::write(project.join("cache/blob"), "ignored\n").unwrap();
    let cwd = native_directory(&project);
    let cwd = cwd.to_str().unwrap();
    // Claude Code keeps its memory of a project next to the transcripts, under a key made from the path
    let key: String = cwd
        .chars()
        .map(|char| {
            if char.is_ascii_alphanumeric() {
                char
            } else {
                '-'
            }
        })
        .collect();
    let claude_project = sender.path(".claude/projects").join(key);
    fs::create_dir_all(claude_project.join("memory/topics")).unwrap();
    fs::write(
        claude_project.join("memory/MEMORY.md"),
        "- [style](topics/style.md)\n",
    )
    .unwrap();
    fs::write(
        claude_project.join("memory/topics/style.md"),
        "short commits\n",
    )
    .unwrap();
    let record = json!({"type": "user", "uuid": "u1", "parentUuid": null, "isSidechain": false, "cwd": cwd,
                        "timestamp": "2026-01-01T00:00:00.000Z", "message": {"role": "user", "content": "remember this"}});
    fs::write(
        claude_project.join("0b6f1e9c-6a1d-4c49-9c55-1c0e36a3b9d1.jsonl"),
        jsonl(&[record]),
    )
    .unwrap();
    sender.baton(&["import"]);
    let session = sender.sessions().remove(0);
    let bundle = sender.path("plain.baton");
    sender.baton(&["pack", &session, "--output", bundle.to_str().unwrap()]);

    let receiver = Home::new();
    let target = receiver.path("restored");
    let output = receiver.baton(&[
        "unpack",
        bundle.to_str().unwrap(),
        "--into",
        target.to_str().unwrap(),
    ]);
    assert!(output.contains("memory   "), "{output}");
    assert_eq!(
        fs::read_to_string(target.join("notes/todo.md")).unwrap(),
        "ship it\n"
    );
    assert!(!target.join("cache").exists(), "ignored files stay behind");
    assert!(
        !target.join(".git").exists(),
        "a plain directory stays plain"
    );
    let remembered: Vec<PathBuf> = fs::read_dir(receiver.path(".claude/projects"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("memory/topics/style.md"))
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(
        remembered.len(),
        1,
        "memory follows the directory to its new key"
    );
    assert_eq!(
        fs::read_to_string(&remembered[0]).unwrap(),
        "short commits\n"
    );

    let again = native_directory(receiver.dir.path()).join("again");
    let key: String = again
        .to_str()
        .unwrap()
        .chars()
        .map(|char| {
            if char.is_ascii_alphanumeric() {
                char
            } else {
                '-'
            }
        })
        .collect();
    let existing = receiver.path(".claude/projects").join(key).join("memory");
    fs::create_dir_all(&existing).unwrap();
    fs::write(existing.join("MEMORY.md"), "mine\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "unpack",
            bundle.to_str().unwrap(),
            "--into",
            again.to_str().unwrap(),
        ])
        .env("HOME", receiver.dir.path())
        .env("USERPROFILE", receiver.dir.path())
        .env("BATON_HOME", receiver.path("baton"))
        .env("BATON_CACHE_DIR", receiver.path("cache"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("never overwritten"),
        "{error}"
    );
    assert!(
        !again.exists(),
        "nothing is restored when memory is in the way"
    );
    assert_eq!(
        fs::read_to_string(existing.join("MEMORY.md")).unwrap(),
        "mine\n"
    );
}

// Rewrites the members of a bundle into a copy named `name`, the way a tampered bundle would arrive
fn tamper(bundle: &Path, name: &str, edit: impl Fn(&str, Vec<u8>) -> Vec<u8>) -> PathBuf {
    use std::io::Read;

    use ruzstd::decoding::StreamingDecoder;
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};

    let file = fs::File::open(bundle).unwrap();
    let mut archive = tar::Archive::new(StreamingDecoder::new(file).unwrap());
    let mut builder = tar::Builder::new(Vec::new());
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let member = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        let bytes = edit(&member, bytes);
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, &member, bytes.as_slice())
            .unwrap();
    }
    let tar = builder.into_inner().unwrap();
    let tampered = bundle.with_file_name(name);
    fs::write(
        &tampered,
        compress_to_vec(tar.as_slice(), CompressionLevel::Fastest),
    )
    .unwrap();
    tampered
}

#[test]
fn a_tampered_workspace_bundle_changes_nothing() {
    let sender = Home::new();
    dirty_repository(&sender);
    sender.baton(&["import"]);
    let session = sender.sessions().remove(0);
    let bundle = sender.path("work.baton");
    sender.baton(&["pack", &session, "--output", bundle.to_str().unwrap()]);
    let edited = tamper(&bundle, "edited.baton", |member, bytes| {
        if !member.ends_with("events.jsonl") {
            return bytes;
        }
        let text = String::from_utf8(bytes).unwrap();
        text.replace("where were we", "somewhere else").into_bytes()
    });

    let receiver = Home::new();
    let target = receiver.path("restored");
    let output = Command::new(env!("CARGO_BIN_EXE_baton"))
        .args([
            "unpack",
            edited.to_str().unwrap(),
            "--into",
            target.to_str().unwrap(),
        ])
        .env("HOME", receiver.dir.path())
        .env("USERPROFILE", receiver.dir.path())
        .env("BATON_HOME", receiver.path("baton"))
        .env("BATON_CACHE_DIR", receiver.path("cache"))
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("does not match its contents"),
        "{error}"
    );
    assert!(
        !target.exists() && !receiver.path("baton/sessions").exists(),
        "a bad event is refused before the workspace is restored"
    );
}
