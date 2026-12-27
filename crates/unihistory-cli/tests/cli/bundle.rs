use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use super::support::{
    Home, append, ask, entry, header, isolate_git, jsonl, last_claude_uuid, write_pi,
};

const GIT_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "test"),
    ("GIT_AUTHOR_EMAIL", "test@example.com"),
    ("GIT_COMMITTER_NAME", "test"),
    ("GIT_COMMITTER_EMAIL", "test@example.com"),
];

const GIT_ALLOW_FILE: [(&str, &str); 3] = [
    ("GIT_CONFIG_COUNT", "1"),
    ("GIT_CONFIG_KEY_0", "protocol.file.allow"),
    ("GIT_CONFIG_VALUE_0", "always"),
];

fn answer(id: &str, parent: &str, second: u32, text: &str) -> Value {
    entry(
        id,
        Some(parent),
        second,
        &json!({"role": "assistant", "content": [{"type": "text", "text": text}], "stopReason": "stop"}),
    )
}

fn os_vars<'a>(vars: &'a [(&'a str, &'a str)]) -> Vec<(&'a str, &'a OsStr)> {
    vars.iter()
        .map(|&(key, value)| (key, OsStr::new(value)))
        .collect()
}

fn unihistory_with(home: &Home, args: &[&str], vars: &[(&str, &str)]) -> String {
    home.unihistory_with_env(args, &os_vars(vars))
}

fn unihistory_in(home: &Home, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> String {
    let output = home.unihistory_output_in(cwd, args, &os_vars(vars));
    assert!(
        output.status.success(),
        "unihistory {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

// Continues a session in Claude Code with one more exchange and imports it back.
fn continue_in_claude(home: &Home, session: &str, question: &str, answer_text: &str) {
    let claude_id = home.export(session, "claude");
    let transcript = home.claude_transcript(&claude_id);
    let last = last_claude_uuid(&transcript);
    let record = |uuid: &str, parent: &str, kind: &str, content: Value| {
        json!({
            "type": kind,
            "uuid": uuid,
            "parentUuid": parent,
            "sessionId": claude_id,
            "isSidechain": false,
            "timestamp": "2026-01-02T00:00:00.000Z",
            "message": {"role": kind, "content": content}
        })
    };
    append(
        &transcript,
        &[
            record("q", &last, "user", json!(question)),
            record(
                "a",
                "q",
                "assistant",
                json!([{"type": "text", "text": answer_text}]),
            ),
        ],
    );
    home.unihistory(&["import", "--agent", "claude"]);
}

fn native_directory(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        dir.to_path_buf()
    } else {
        fs::canonicalize(dir).unwrap()
    }
}

fn claude_project_key(cwd: &str) -> String {
    cwd.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command.current_dir(dir).args(args).envs(GIT_IDENTITY);
    isolate_git(&mut command, &dir.join(".isolated-gitconfig"));
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn git_at(home: &Home, dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(args)
        .env("HOME", home.dir.path())
        .env("USERPROFILE", home.dir.path());
    isolate_git(&mut command, &home.path("gitconfig"));
    command.envs(GIT_IDENTITY).envs(GIT_ALLOW_FILE);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn git_directory(repository: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(dir: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, files);
            } else {
                files.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }
    let mut files = Vec::new();
    walk(&repository.join(".git"), &mut files);
    files.sort();
    files
}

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

fn write_pi_named(home: &Home, file_name: &str, records: &[Value]) {
    let dir = home.path(".pi/agent/sessions/--work--");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(file_name), jsonl(records)).unwrap();
}

fn members(bundle: &Path) -> HashMap<String, Vec<u8>> {
    let decoded = zstd::stream::decode_all(fs::File::open(bundle).unwrap()).unwrap();
    let mut archive = tar::Archive::new(decoded.as_slice());
    let mut entries = HashMap::new();
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        entries.insert(name, bytes);
    }
    entries
}

fn tamper(bundle: &Path, name: &str, edit: impl Fn(&str, Vec<u8>) -> Vec<u8>) -> PathBuf {
    let decoded = zstd::stream::decode_all(fs::File::open(bundle).unwrap()).unwrap();
    let mut archive = tar::Archive::new(decoded.as_slice());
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
        header.set_cksum();
        builder
            .append_data(&mut header, &member, bytes.as_slice())
            .unwrap();
    }
    let tar_bytes = builder.into_inner().unwrap();
    let tampered = bundle.with_file_name(name);
    fs::write(&tampered, zstd::bulk::compress(&tar_bytes, 1).unwrap()).unwrap();
    tampered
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
    sender.unihistory(&["import"]);
    let session = sender.sessions(&[]).remove(0);
    let bundle = sender.path("first.unihistory");
    let bundle = bundle.to_str().unwrap();
    sender.unihistory(&["pack", &session[..8], "--sessions-only", "--output", bundle]);

    let first = Home::new();
    // Validate `--in` and `--backup` before unpacking anything.
    let bad_backup = first.run(&["unpack", bundle, "--in", "claude", "--backup", "x.zip"]);
    assert!(
        !bad_backup.status.success() && !first.path("unihistory/sessions").exists(),
        "unexpected --backup must fail before unpacking"
    );
    let missing_backup = first.run(&["unpack", bundle, "--in", "rikkahub"]);
    assert!(
        !missing_backup.status.success() && !first.path("unihistory/sessions").exists(),
        "missing --backup must fail before unpacking"
    );

    assert!(
        first
            .unihistory(&["unpack", bundle])
            .contains(&format!("new     {session}"))
    );
    assert!(
        first
            .unihistory(&["unpack", bundle])
            .contains(&format!("same    {session}")),
        "unpacking twice changes nothing"
    );
    assert!(
        first
            .unihistory(&["show", &session])
            .contains("first answer")
    );
    continue_in_claude(&first, &session, "second question", "second answer");
    let reply = first.path("reply.unihistory");
    let reply = reply.to_str().unwrap();
    first.unihistory(&["pack", &session, "--sessions-only", "--output", reply]);

    let output = sender.unihistory(&["unpack", reply]);
    assert!(
        output.contains(&format!("update  {session}  +2")),
        "a session that stayed put takes the continuation: {output}"
    );
    assert!(
        sender
            .unihistory(&["show", &session])
            .contains("second answer")
    );

    let parse_fork = |output: &str| {
        output
            .lines()
            .find_map(|line| line.strip_prefix("fork    "))
            .unwrap_or_else(|| panic!("expected a fork: {output}"))
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    };

    let second = Home::new();
    second.unihistory(&["unpack", bundle]);
    continue_in_claude(&second, &session, "other question", "other answer");
    let fork = parse_fork(&second.unihistory(&["unpack", reply]));
    assert!(
        second
            .unihistory(&["unpack", reply])
            .contains(&format!("same    {session}")),
        "a branch that already forked goes to the same fork"
    );

    let third = Home::new();
    third.unihistory(&["unpack", bundle]);
    continue_in_claude(&third, &session, "third question", "third answer");
    let third_fork = parse_fork(&third.unihistory(&["unpack", reply]));
    assert_eq!(
        third_fork, fork,
        "independent receivers derive the same deterministic fork id"
    );

    let shown = second.unihistory(&["show", &fork]);
    assert!(
        shown.contains(&format!("forked   from {session}"))
            && shown.contains("second answer")
            && !shown.contains("other answer"),
        "{shown}"
    );
    assert!(
        second
            .unihistory(&["show", &session])
            .contains("other answer")
    );
}

#[test]
fn an_edited_bundle_is_refused() {
    let home = Home::new();
    write_pi(&home, &[header("/work"), ask("a1", None, 1, "question")]);
    home.unihistory(&["import"]);
    let session = home.sessions(&[]).remove(0);
    let events_dir = home.path(&format!("unihistory/sessions/{session}/events"));
    let segment = fs::read_dir(&events_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "zst"))
        .expect("event segment exists");
    let decoded = zstd::stream::decode_all(fs::File::open(&segment).unwrap()).unwrap();
    let edited = String::from_utf8(decoded)
        .unwrap()
        .replace("question", "edited");
    fs::write(
        &segment,
        zstd::bulk::compress(edited.as_bytes(), 1).unwrap(),
    )
    .unwrap();
    let bundle = home.path("edited.unihistory");
    home.unihistory(&[
        "pack",
        &session,
        "--sessions-only",
        "--output",
        bundle.to_str().unwrap(),
    ]);

    let receiver = Home::new();
    let output = receiver.run(&["unpack", bundle.to_str().unwrap()]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("does not match its contents"),
        "{error}"
    );
    assert!(
        !receiver.path("unihistory/sessions").exists(),
        "nothing is merged"
    );
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn assert_relocation_notes(receiver: &Home, session: &str, source_sub: &Path, restored: &Path) {
    let shown = receiver.unihistory(&["show", session]);
    assert!(
        shown.contains(&format!("cwd      {}", restored.join("sub").display())),
        "the session moves along with its repository: {shown}"
    );
    assert!(
        shown.contains(&format!("moved    from {}", source_sub.display())),
        "show prints the previous project directory: {shown}"
    );
    let note = "Note from unihistory: the project directory moved from";
    let claude_id = receiver.export(session, "claude");
    let transcript = fs::read_to_string(receiver.claude_transcript(&claude_id)).unwrap();
    assert_eq!(
        transcript.matches(note).count(),
        1,
        "the agent learns that the paths above moved"
    );
    receiver.unihistory(&["import"]);
    assert!(
        !receiver.unihistory(&["show", session]).contains(note),
        "reading the export back leaves the note out, so later bundles still merge"
    );
    let again = receiver.export(session, "claude");
    let transcript = fs::read_to_string(receiver.claude_transcript(&again)).unwrap();
    assert_eq!(
        transcript.matches(note).count(),
        1,
        "every export tells the agent"
    );
}

#[test]
fn bundles_restore_the_exact_repository_state_in_a_new_directory() {
    let sender = Home::new();
    let repository = dirty_repository(&sender);
    fs::write(repository.join("intended.txt"), "intended\n").unwrap();
    git(&repository, &["add", "--intent-to-add", "intended.txt"]);
    sender.unihistory(&["import"]);
    let session = sender.sessions(&[]).remove(0);
    let before = git_directory(&repository);
    let bundle = sender.path("work.unihistory");
    sender.unihistory(&["pack", &session, "--output", path_str(&bundle)]);
    assert!(
        git_directory(&repository) == before,
        "packing writes nothing to the repository"
    );

    let receiver = Home::new();
    let target = receiver.path("restored");
    let output = receiver.unihistory(&["unpack", path_str(&bundle), "--into", path_str(&target)]);
    assert!(
        output.contains("restored ")
            && output.contains("  from ")
            && output.contains(&format!("new     {session}")),
        "{output}"
    );
    let status = |dir: &Path| git(dir, &["status", "--porcelain=v2", "--branch"]);
    assert_eq!(status(&target), status(&repository));
    assert!(!target.join("build").exists(), "ignored files stay behind");
    assert_eq!(
        fs::read_to_string(target.join("sub/b.txt")).unwrap(),
        "two, edited\n"
    );
    let restored = native_directory(&target);
    let source_sub = native_directory(&repository.join("sub"));
    assert_relocation_notes(&receiver, &session, &source_sub, &restored);

    let error = receiver.run(&["unpack", path_str(&bundle), "--into", path_str(&target)]);
    assert!(
        !error.status.success(),
        "an existing directory is never written into"
    );

    let listed = sender.path("listed.unihistory");
    let output = sender.unihistory(&[
        "pack",
        "--cwd",
        path_str(&source_sub),
        "--sessions-only",
        "--output",
        path_str(&listed),
    ]);
    assert_eq!(
        output.trim(),
        session,
        "--cwd packs the sessions of a directory"
    );

    let whole = sender.path("whole.unihistory");
    sender.unihistory(&[
        "pack",
        &session,
        "--self-contained",
        "--output",
        path_str(&whole),
    ]);
    fs::remove_dir_all(sender.path("origin.git")).unwrap();
    let elsewhere = receiver.path("elsewhere");
    receiver.unihistory(&["unpack", path_str(&whole), "--into", path_str(&elsewhere)]);
    assert_eq!(
        status(&elsewhere),
        status(&repository),
        "a self-contained bundle needs no remote"
    );
    let shown = receiver.unihistory(&["show", &session]);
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
    let mut merge_cmd = Command::new("git");
    merge_cmd
        .current_dir(&repository)
        .args(["merge", "other"])
        .envs(GIT_IDENTITY);
    isolate_git(&mut merge_cmd, &home.path("gitconfig"));
    let merge = merge_cmd.output().unwrap();
    assert!(
        !merge.status.success(),
        "the merge has to stop on a conflict"
    );
    home.unihistory(&["import"]);
    let session = home.sessions(&[]).remove(0);
    let output = home.run(&[
        "pack",
        &session,
        "--output",
        home.path("x.unihistory").to_str().unwrap(),
    ]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("in progress"),
        "{error}"
    );
    assert!(!home.path("x.unihistory").exists());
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
    let claude_project = sender
        .path(".claude/projects")
        .join(claude_project_key(cwd));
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
    let record = json!({
        "type": "user",
        "uuid": "u1",
        "parentUuid": null,
        "isSidechain": false,
        "cwd": cwd,
        "timestamp": "2026-01-01T00:00:00.000Z",
        "message": {"role": "user", "content": "remember this"}
    });
    fs::write(
        claude_project.join("0b6f1e9c-6a1d-4c49-9c55-1c0e36a3b9d1.jsonl"),
        jsonl(&[record]),
    )
    .unwrap();
    sender.unihistory(&["import"]);
    let session = sender.sessions(&[]).remove(0);
    let bundle = sender.path("plain.unihistory");
    sender.unihistory(&["pack", &session, "--output", bundle.to_str().unwrap()]);

    let receiver = Home::new();
    let target = receiver.path("restored");
    let output = receiver.unihistory(&[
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
    let existing = receiver
        .path(".claude/projects")
        .join(claude_project_key(again.to_str().unwrap()))
        .join("memory");
    fs::create_dir_all(&existing).unwrap();
    fs::write(existing.join("MEMORY.md"), "mine\n").unwrap();
    let output = receiver.run(&[
        "unpack",
        bundle.to_str().unwrap(),
        "--into",
        again.to_str().unwrap(),
    ]);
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

#[test]
fn a_tampered_workspace_bundle_changes_nothing() {
    let sender = Home::new();
    dirty_repository(&sender);
    sender.unihistory(&["import"]);
    let session = sender.sessions(&[]).remove(0);
    let bundle = sender.path("work.unihistory");
    sender.unihistory(&["pack", &session, "--output", bundle.to_str().unwrap()]);
    let edited = tamper(&bundle, "edited.unihistory", |member, bytes| {
        if !member.ends_with("events.jsonl") {
            return bytes;
        }
        String::from_utf8(bytes)
            .unwrap()
            .replace("where were we", "somewhere else")
            .into_bytes()
    });

    let receiver = Home::new();
    let target = receiver.path("restored");
    let output = receiver.run(&[
        "unpack",
        edited.to_str().unwrap(),
        "--into",
        target.to_str().unwrap(),
    ]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("does not match its contents"),
        "{error}"
    );
    assert!(
        !target.exists() && !receiver.path("unihistory/sessions").exists(),
        "a bad event is refused before the workspace is restored"
    );
}

#[test]
fn bundles_restore_into_a_worktree_of_an_existing_clone() {
    let sender = Home::new();
    let repository = dirty_repository(&sender);
    sender.unihistory(&["import"]);
    let session = sender.sessions(&[]).remove(0);
    let bundle = sender.path("work.unihistory");
    sender.unihistory(&["pack", &session, "--output", bundle.to_str().unwrap()]);

    let receiver = Home::new();
    let clone = receiver.path("clone");
    git(
        receiver.dir.path(),
        &[
            "clone",
            "--quiet",
            sender.path("origin.git").to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    let branch = git(&repository, &["branch", "--show-current"])
        .trim()
        .to_owned();
    if git(&clone, &["branch", "--list", &branch]).is_empty() {
        git(&clone, &["branch", &branch]);
    }
    git(
        &clone,
        &[
            "worktree",
            "add",
            "--quiet",
            receiver.path("away").to_str().unwrap(),
        ],
    );
    fs::rename(receiver.path("away"), receiver.path("put away")).unwrap();

    let broken = tamper(&bundle, "broken.unihistory", |member, bytes| {
        if member == "workspace/repo.bundle" {
            bytes[..bytes.len() / 2].to_vec()
        } else {
            bytes
        }
    });
    let state = || {
        (
            git(&clone, &["worktree", "list", "--porcelain"]),
            git(&clone, &["for-each-ref"]),
        )
    };
    let crowded = state();
    let target = receiver.path("my worktree.lock");
    let refused = receiver.run(&[
        "unpack",
        broken.to_str().unwrap(),
        "--into",
        target.to_str().unwrap(),
        "--worktree-of",
        clone.to_str().unwrap(),
    ]);
    assert!(
        !refused.status.success() && state() == crowded && !target.exists(),
        "a failed restore changes nothing, not even records of other worktrees"
    );

    let before = git(&clone, &["for-each-ref"]);
    let output = receiver.unihistory(&[
        "unpack",
        bundle.to_str().unwrap(),
        "--into",
        target.to_str().unwrap(),
        "--worktree-of",
        clone.to_str().unwrap(),
    ]);
    assert!(
        output.contains(&format!("branch   unihistory/{branch}")),
        "a branch the clone already has stays untouched: {output}"
    );
    let status = |dir: &Path| {
        git(dir, &["status", "--porcelain=v2", "--branch"]).replace(
            &format!("# branch.head unihistory/{branch}\n"),
            &format!("# branch.head {branch}\n"),
        )
    };
    assert_eq!(status(&target), status(&repository));
    let after = git(&clone, &["for-each-ref"]);
    assert_eq!(
        after
            .lines()
            .filter(|line| !line.ends_with(&format!("refs/heads/unihistory/{branch}")))
            .collect::<Vec<_>>(),
        before.lines().collect::<Vec<_>>(),
        "the clone only gains the new branch"
    );
    assert!(git(&clone, &["worktree", "list"]).contains("my worktree.lock"));
}

fn repository_with_submodule(sender: &Home) -> (PathBuf, String, PathBuf) {
    let library = sender.path("library.git");
    let work = sender.path("library");
    git_at(
        sender,
        sender.dir.path(),
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            path_str(&library),
        ],
    );
    git_at(
        sender,
        sender.dir.path(),
        &["clone", "--quiet", path_str(&library), path_str(&work)],
    );
    fs::write(work.join("lib.txt"), "one\n").unwrap();
    git_at(sender, &work, &["add", "--all"]);
    git_at(sender, &work, &["commit", "--quiet", "-m", "one"]);
    git_at(sender, &work, &["push", "--quiet", "origin", "HEAD:main"]);
    let repository = sender.path("repository");
    git_at(
        sender,
        sender.dir.path(),
        &["init", "--quiet", "-b", "main", path_str(&repository)],
    );
    git_at(
        sender,
        &repository,
        &[
            "submodule",
            "add",
            "--quiet",
            "--name",
            "shared library",
            path_str(&library),
            "lib",
        ],
    );
    git_at(
        sender,
        &repository,
        &["commit", "--quiet", "-m", "with a submodule"],
    );
    fs::write(work.join("lib.txt"), "two\n").unwrap();
    git_at(sender, &work, &["commit", "--quiet", "-am", "two"]);
    git_at(sender, &work, &["push", "--quiet", "origin", "HEAD:main"]);
    git_at(
        sender,
        &repository.join("lib"),
        &["pull", "--quiet", "origin", "main"],
    );
    let cwd = native_directory(&repository);
    write_pi(
        sender,
        &[header(path_str(&cwd)), ask("a1", None, 1, "where were we")],
    );
    sender.unihistory(&["import"]);
    let session = sender.sessions(&[]).remove(0);
    let bundle = sender.path("work.unihistory");
    sender.unihistory(&["pack", &session, "--output", path_str(&bundle)]);
    (repository, session, bundle)
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end test verifies submodule capture, remote restore, and LFS absence"
)]
fn bundles_restore_submodules_from_their_remotes() {
    let sender = Home::new();
    let (repository, session, bundle) = repository_with_submodule(&sender);

    let receiver = Home::new();
    let target = receiver.path("restored");
    unihistory_with(
        &receiver,
        &["unpack", path_str(&bundle), "--into", path_str(&target)],
        &GIT_ALLOW_FILE,
    );
    let status = |dir: &Path| git_at(&receiver, dir, &["status", "--porcelain=v2", "--branch"]);
    assert_eq!(status(&target), status(&repository));
    assert_eq!(
        fs::read_to_string(target.join("lib/lib.txt")).unwrap(),
        "two\n"
    );

    let other = Home::new();
    let clone = other.path("clone");
    git_at(
        &other,
        other.dir.path(),
        &["clone", "--quiet", path_str(&repository), path_str(&clone)],
    );
    let worktree = other.path("worktree");
    let clone_state = || {
        (
            fs::read_to_string(clone.join(".git/config")).unwrap(),
            git_at(&other, &clone, &["worktree", "list", "--porcelain"]),
            git_at(&other, &clone, &["for-each-ref"]),
        )
    };
    let before = clone_state();
    // Submodule `file://` fetches stay blocked unless `protocol.file.allow=always` is opted in.
    let blocked = other.run(&[
        "unpack",
        path_str(&bundle),
        "--into",
        path_str(&worktree),
        "--worktree-of",
        path_str(&clone),
    ]);
    assert!(
        !blocked.status.success(),
        "file:// submodule update must be refused without protocol.file.allow=always"
    );
    assert!(
        clone_state() == before && !worktree.exists(),
        "a blocked submodule restore leaves the clone as it was"
    );

    // Make the submodule remote unreachable after worktree creation and branch setup begin.
    let library = sender.path("library.git");
    let library_aside = sender.path("library.git.aside");
    fs::rename(&library, &library_aside).unwrap();
    let failed = other.unihistory_output(
        &[
            "unpack",
            path_str(&bundle),
            "--into",
            path_str(&worktree),
            "--worktree-of",
            path_str(&clone),
        ],
        &os_vars(&GIT_ALLOW_FILE),
    );
    fs::rename(&library_aside, &library).unwrap();
    assert!(
        !failed.status.success(),
        "an unreachable submodule remote fails the restore"
    );
    assert!(
        clone_state() == before && !worktree.exists(),
        "a failed restore leaves the clone as it was"
    );

    unihistory_with(
        &other,
        &[
            "unpack",
            path_str(&bundle),
            "--into",
            path_str(&worktree),
            "--worktree-of",
            path_str(&clone),
        ],
        &GIT_ALLOW_FILE,
    );
    let renamed =
        status(&worktree).replace("# branch.head unihistory/main\n", "# branch.head main\n");
    assert_eq!(renamed, status(&repository));
    assert_eq!(
        fs::read_to_string(worktree.join("lib/lib.txt")).unwrap(),
        "two\n"
    );

    fs::write(repository.join("lib/lib.txt"), "local\n").unwrap();
    let output = sender.run(&[
        "pack",
        &session,
        "--output",
        path_str(&sender.path("dirty.unihistory")),
    ]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && error.contains("changes in a submodule"),
        "{error}"
    );
}

#[test]
fn bundles_carry_git_lfs_objects_the_receiver_cannot_fetch() {
    let lfs = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .unwrap();
    assert!(
        lfs.status.success(),
        "git-lfs must be installed in the test environment: {}",
        String::from_utf8_lossy(&lfs.stderr)
    );
    let sender = Home::new();
    git_at(
        &sender,
        sender.dir.path(),
        &["lfs", "install", "--skip-repo"],
    );
    let repository = sender.path("repository");
    git_at(
        &sender,
        sender.dir.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            repository.to_str().unwrap(),
        ],
    );
    git_at(&sender, &repository, &["lfs", "track", "*.bin"]);
    fs::write(repository.join("large.bin"), "committed\n").unwrap();
    git_at(&sender, &repository, &["add", "--all"]);
    git_at(&sender, &repository, &["commit", "--quiet", "-m", "large"]);
    let pointer = git_at(&sender, &repository, &["cat-file", "-p", "HEAD:large.bin"]);
    fs::write(repository.join("pointer.txt"), pointer).unwrap();
    fs::write(repository.join("large.bin"), "staged!!!\n").unwrap();
    git_at(&sender, &repository, &["add", "large.bin"]);
    fs::write(repository.join("large.bin"), "edited!!!\n").unwrap();
    fs::write(repository.join("new.bin"), "untracked\n").unwrap();
    let cwd = native_directory(&repository);
    write_pi(
        &sender,
        &[
            header(cwd.to_str().unwrap()),
            ask("a1", None, 1, "where were we"),
        ],
    );
    sender.unihistory(&["import"]);
    let session = sender.sessions(&[]).remove(0);
    let objects = |dir: &Path| {
        let mut files = git_directory(dir);
        files.retain(|(path, _)| !path.ends_with("lfs/tmp"));
        files
    };
    let before = objects(&repository);
    let bundle = sender.path("work.unihistory");
    sender.unihistory(&["pack", &session, "--output", bundle.to_str().unwrap()]);
    assert!(
        objects(&repository) == before,
        "packing keeps Git LFS objects out of the repository"
    );
    let carried = members(&bundle)
        .into_keys()
        .filter(|name| name.starts_with("lfs/"))
        .count();
    assert_eq!(
        carried, 4,
        "the committed, staged, edited and new contents go along"
    );

    let receiver = Home::new();
    let target = receiver.path("restored");
    let unfilled = receiver.unihistory_output(
        &[
            "unpack",
            bundle.to_str().unwrap(),
            "--into",
            target.to_str().unwrap(),
        ],
        &os_vars(&[("GIT_LFS_SKIP_SMUDGE", "1")]),
    );
    assert!(
        !unfilled.status.success() && !target.exists(),
        "pointer files never pass for content"
    );
    receiver.unihistory(&[
        "unpack",
        bundle.to_str().unwrap(),
        "--into",
        target.to_str().unwrap(),
    ]);
    assert_eq!(
        fs::read_to_string(target.join("large.bin")).unwrap(),
        "edited!!!\n"
    );
    assert_eq!(
        fs::read_to_string(target.join("new.bin")).unwrap(),
        "untracked\n"
    );
    let status =
        |home: &Home, dir: &Path| git_at(home, dir, &["status", "--porcelain=v2", "--branch"]);
    assert_eq!(status(&receiver, &target), status(&sender, &repository));
    git_at(&receiver, &target, &["lfs", "fsck"]);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end test verifies incremental pack/unpack across commits and sessions"
)]
fn incremental_bundles_carry_only_what_the_earlier_one_lacks() {
    let sender = Home::new();
    let repository = dirty_repository(&sender);
    sender.unihistory(&["import"]);
    let session = sender.sessions(&[]).remove(0);
    let first = sender.path("first.unihistory");
    sender.unihistory(&["pack", &session, "--output", first.to_str().unwrap()]);
    fs::write(repository.join("a.txt"), "one more time\n").unwrap();
    git(&repository, &["commit", "--quiet", "-am", "later"]);
    append(&sender.pi_file(), &[answer("a2", "a1", 2, "right here")]);
    sender.unihistory(&["import"]);
    let second = sender.path("second.unihistory");
    sender.unihistory(&[
        "pack",
        &session,
        "--since",
        first.to_str().unwrap(),
        "--output",
        second.to_str().unwrap(),
    ]);
    let carried = members(&second);
    let events = &carried[&format!("sessions/{session}/events.jsonl")];
    assert_eq!(
        std::str::from_utf8(events).unwrap().lines().count(),
        1,
        "only the new event goes along"
    );
    let manifest: Value = serde_json::from_slice(&members(&first)["manifest.json"]).unwrap();
    let earlier_head = manifest["workspace"]["head"].as_str().unwrap();
    let repository_bundle = String::from_utf8_lossy(&carried["workspace/repo.bundle"]).into_owned();
    assert!(
        repository_bundle.contains(&format!("\n-{earlier_head}")),
        "the git bundle builds on the earlier snapshot instead of repeating its commits"
    );

    let receiver = Home::new();
    receiver.unihistory(&[
        "unpack",
        path_str(&first),
        "--into",
        path_str(&receiver.path("first")),
    ]);
    let target = receiver.path("restored");
    let alone = receiver.run(&["unpack", path_str(&second), "--into", path_str(&target)]);
    assert!(
        !alone.status.success(),
        "an incremental bundle needs the earlier one"
    );
    let output = receiver.unihistory(&[
        "unpack",
        path_str(&second),
        "--since",
        path_str(&first),
        "--into",
        path_str(&target),
    ]);
    assert!(
        output.contains(&format!("update  {session}  +1")),
        "the continuation appends to the session the first bundle brought: {output}"
    );
    let status = |dir: &Path| git(dir, &["status", "--porcelain=v2", "--branch"]);
    assert_eq!(status(&target), status(&repository));
    assert!(
        receiver
            .unihistory(&["show", &session])
            .contains("right here")
    );

    let complete = sender.path("complete.unihistory");
    let unchanged = sender.path("unchanged.unihistory");
    let bare = sender.path("bare.unihistory");
    let on_bare = sender.path("on-bare.unihistory");
    sender.unihistory(&["pack", &session, "--output", path_str(&complete)]);
    sender.unihistory(&[
        "pack",
        &session,
        "--since",
        path_str(&complete),
        "--output",
        path_str(&unchanged),
    ]);
    sender.unihistory(&[
        "pack",
        &session,
        "--sessions-only",
        "--output",
        path_str(&bare),
    ]);
    sender.unihistory(&[
        "pack",
        &session,
        "--since",
        path_str(&bare),
        "--output",
        path_str(&on_bare),
    ]);
    let other = Home::new();
    other.unihistory(&[
        "unpack",
        path_str(&on_bare),
        "--since",
        path_str(&bare),
        "--into",
        path_str(&other.path("restored")),
    ]);
    assert_eq!(status(&other.path("restored")), status(&repository));
}

fn write_claude_session(home: &Home, cwd: &str, id: &str, text: &str) -> PathBuf {
    let file = home
        .path(".claude/projects")
        .join(claude_project_key(cwd))
        .join(format!("{id}.jsonl"));
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        &file,
        jsonl(&[json!({
            "type": "user",
            "uuid": "u1",
            "parentUuid": null,
            "sessionId": id,
            "cwd": cwd,
            "timestamp": "2026-01-01T00:00:00.000Z",
            "message": {"role": "user", "content": text}
        })]),
    )
    .unwrap();
    file
}

fn assert_materialized_relocated(receiver: &Home, target: &Path, unrelated: &Path) {
    let restored = native_directory(target);
    let note = "Note from unihistory: the project directory moved from";
    let mut seen_cwds = Vec::new();
    for path in receiver.claude_transcripts() {
        if path == unrelated {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text.matches(note).count(),
            1,
            "materialized transcript includes relocation note: {text}"
        );
        let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        seen_cwds.push(PathBuf::from(first["cwd"].as_str().unwrap()));
    }
    seen_cwds.sort();
    let mut expected = vec![restored.clone(), restored.join("sub")];
    expected.sort();
    assert_eq!(
        seen_cwds, expected,
        "sessions materialize into the restored workspace rather than UNIHISTORY_PROJECTS"
    );
}

#[test]
fn pack_import_subtree_and_unpack_in_claude_relocate_over_matching_clone() {
    let sender = Home::new();
    let repository = dirty_repository(&sender);
    let root_cwd = native_directory(&repository);
    let sub_cwd = native_directory(&repository.join("sub"));
    let mut root_header = header(root_cwd.to_str().unwrap());
    root_header["id"] = json!("pi-root");
    write_pi_named(
        &sender,
        "2026-01-01T00-00-01-000Z_pi-root.jsonl",
        &[root_header, ask("r1", None, 10, "root question")],
    );
    let bundle = sender.path("handoff.unihistory");
    let packed_stdout = unihistory_in(
        &sender,
        &repository,
        &["pack", "--import", "-o", bundle.to_str().unwrap()],
        &[],
    );
    let packed_ids: Vec<&str> = packed_stdout.lines().collect();
    assert_eq!(
        packed_ids.len(),
        2,
        "pack --import defaults to the current subtree and prints only session ids: {packed_stdout}"
    );
    for id in &packed_ids {
        assert!(
            id.len() == 36 && id.split('-').count() == 5,
            "stdout must contain only session ids: {packed_stdout}"
        );
    }

    let receiver = Home::new();
    // Place an unrelated unimported Claude session on disk to confirm `unpack --in` skips importing it.
    let unrelated = write_claude_session(
        &receiver,
        "/unrelated",
        "99999999-9999-4999-8999-999999999999",
        "unrelated session",
    );
    let other_projects = receiver.path("other-projects");
    let other_clone = other_projects.join("repo-clone");
    fs::create_dir_all(&other_projects).unwrap();
    git(
        &other_projects,
        &[
            "clone",
            "--quiet",
            sender.path("origin.git").to_str().unwrap(),
            other_clone.to_str().unwrap(),
        ],
    );
    fs::create_dir_all(other_clone.join("sub")).unwrap();
    let target = receiver.path("restored");
    let output = unihistory_with(
        &receiver,
        &[
            "unpack",
            bundle.to_str().unwrap(),
            "--into",
            target.to_str().unwrap(),
            "--in",
            "claude",
        ],
        &[("UNIHISTORY_PROJECTS", other_projects.to_str().unwrap())],
    );
    assert!(
        output.contains("restored ") && output.contains("claude: 2 exported"),
        "{output}"
    );

    assert_eq!(
        receiver.sessions(&[]).len(),
        2,
        "unpack --in must not import unrelated native sessions"
    );
    assert_materialized_relocated(&receiver, &target, &unrelated);
    assert!(
        receiver
            .unihistory(&["show", packed_ids[0]])
            .contains(&format!("moved    from {}", root_cwd.display()))
            || receiver
                .unihistory(&["show", packed_ids[0]])
                .contains(&format!("moved    from {}", sub_cwd.display()))
    );
}

fn setup_worktree_with_paseo_and_readonly_links(sender: &Home) -> (PathBuf, String) {
    let origin = sender.path("origin.git");
    let main_repo = sender.path("main-repo");
    git(
        sender.dir.path(),
        &["init", "--quiet", "--bare", "-b", "main", path_str(&origin)],
    );
    git(
        sender.dir.path(),
        &["clone", "--quiet", path_str(&origin), path_str(&main_repo)],
    );
    fs::write(main_repo.join("base.txt"), "base\n").unwrap();
    git(&main_repo, &["add", "--all"]);
    git(&main_repo, &["commit", "--quiet", "-m", "base"]);
    git(
        &main_repo,
        &["push", "--quiet", "-u", "origin", "HEAD:main"],
    );

    let wt = sender.path("sender-wt");
    git(
        &main_repo,
        &["worktree", "add", "--quiet", "-b", "wt", path_str(&wt)],
    );
    fs::write(wt.join("wt.txt"), "from worktree\n").unwrap();
    let wt_cwd = native_directory(&wt);
    let claude_id = "11111111-1111-4111-8111-111111111111";
    write_claude_session(sender, path_str(&wt_cwd), claude_id, "worktree session");
    let paseo_record = sender.path(".paseo/agents/work/paseo-1.json");
    fs::create_dir_all(paseo_record.parent().unwrap()).unwrap();
    fs::write(
        paseo_record,
        json!({
            "id": "paseo-1",
            "provider": "claude",
            "cwd": wt_cwd,
            "title": "Linked Paseo",
            "persistence": {
                "provider": "claude",
                "sessionId": claude_id,
                "nativeHandle": claude_id
            }
        })
        .to_string(),
    )
    .unwrap();
    sender.unihistory(&["import", "--agent", "claude"]);
    sender.unihistory(&["import", "--agent", "paseo"]);
    let wt_session = sender.sessions(&[]).remove(0);
    // Attach an antigravity-desktop link to verify memory lookup skips read-only agents cleanly.
    let record_path = sender.path(&format!(
        "unihistory/sessions/{wt_session}/records/{}-018cc251-f400-7000-8000-0000000000ff.json",
        sender.host()
    ));
    fs::write(
        record_path,
        json!({
            "link": {
                "host": sender.host(),
                "agent": "antigravity-desktop",
                "native_id": "ag-1",
                "path": "/missing",
                "exported_events": 1,
                "direction": "import"
            }
        })
        .to_string(),
    )
    .unwrap();
    (wt, wt_session)
}

#[test]
fn packs_sessions_with_readonly_or_paseo_links_from_worktree_and_unborn_branch() {
    let sender = Home::new();
    let (wt, wt_session) = setup_worktree_with_paseo_and_readonly_links(&sender);
    let wt_bundle = sender.path("wt.unihistory");
    sender.unihistory(&["pack", &wt_session, "--output", path_str(&wt_bundle)]);
    let receiver = Home::new();
    let wt_restored = receiver.path("wt-restored");
    receiver.unihistory(&[
        "unpack",
        path_str(&wt_bundle),
        "--into",
        path_str(&wt_restored),
    ]);
    let status = |dir: &Path| git(dir, &["status", "--porcelain=v2", "--branch"]);
    assert_eq!(status(&wt_restored), status(&wt));
    assert_eq!(
        fs::read_to_string(wt_restored.join("wt.txt")).unwrap(),
        "from worktree\n"
    );

    let unborn = sender.path("unborn");
    git(
        sender.dir.path(),
        &["init", "--quiet", "-b", "main", path_str(&unborn)],
    );
    fs::write(unborn.join("draft.txt"), "not committed yet\n").unwrap();
    git(&unborn, &["add", "draft.txt"]);
    let unborn_cwd = native_directory(&unborn);
    let mut unborn_header = header(path_str(&unborn_cwd));
    unborn_header["id"] = json!("pi-unborn");
    write_pi_named(
        &sender,
        "2026-01-01T00-00-02-000Z_pi-unborn.jsonl",
        &[unborn_header, ask("u1", None, 20, "unborn question")],
    );
    let unborn_bundle = sender.path("unborn.unihistory");
    unihistory_in(
        &sender,
        &unborn,
        &["pack", "--import", "-o", path_str(&unborn_bundle)],
        &[],
    );
    let unborn_restored = receiver.path("unborn-restored");
    receiver.unihistory(&[
        "unpack",
        path_str(&unborn_bundle),
        "--into",
        path_str(&unborn_restored),
    ]);
    assert_eq!(status(&unborn_restored), status(&unborn));
    assert_eq!(
        fs::read_to_string(unborn_restored.join("draft.txt")).unwrap(),
        "not committed yet\n"
    );
}
