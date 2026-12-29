//! End-to-end checks for `afterchat` import, export, materialization, unpacking, resume, and lookup.
#![cfg(feature = "afterchat")]

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::support::{Home, append, ask, entry, header, write_pi};

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

// Writes a stored-method ZIP archive without requiring a zip dev-dependency.
fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut archive = Vec::new();
    let mut central = Vec::new();
    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).unwrap();
        let size = u32::try_from(data.len()).unwrap();
        let crc = crc32(data);
        let offset = u32::try_from(archive.len()).unwrap();

        archive.extend_from_slice(b"PK\x03\x04");
        archive.extend_from_slice(&20_u16.to_le_bytes());
        archive.extend_from_slice(&0x0800_u16.to_le_bytes());
        archive.extend_from_slice(&0_u16.to_le_bytes());
        archive.extend_from_slice(&0_u16.to_le_bytes());
        archive.extend_from_slice(&0x0021_u16.to_le_bytes());
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0_u16.to_le_bytes());
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(data);

        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&0x0800_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0x0021_u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let count = u16::try_from(entries.len()).unwrap();
    let cd_size = u32::try_from(central.len()).unwrap();
    let cd_offset = u32::try_from(archive.len()).unwrap();
    archive.extend_from_slice(&central);
    archive.extend_from_slice(b"PK\x05\x06");
    archive.extend_from_slice(&0_u16.to_le_bytes());
    archive.extend_from_slice(&0_u16.to_le_bytes());
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&count.to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0_u16.to_le_bytes());
    fs::write(path, archive).unwrap();
}

// Reads entry names from the ZIP central directory so compressed entries need no decoder.
fn zip_entry_names(path: &Path) -> Vec<String> {
    let bytes = fs::read(path).unwrap();
    let eocd = bytes
        .windows(4)
        .rposition(|window| window == b"PK\x05\x06")
        .expect("ZIP end of central directory exists");
    let count = usize::from(u16::from_le_bytes(
        bytes[eocd + 10..eocd + 12].try_into().unwrap(),
    ));
    let mut pos = usize::try_from(u32::from_le_bytes(
        bytes[eocd + 16..eocd + 20].try_into().unwrap(),
    ))
    .unwrap();
    let mut names = Vec::with_capacity(count);
    for _ in 0..count {
        assert_eq!(
            &bytes[pos..pos + 4],
            b"PK\x01\x02",
            "expected central directory header"
        );
        let name_len = usize::from(u16::from_le_bytes(
            bytes[pos + 28..pos + 30].try_into().unwrap(),
        ));
        let extra_len = usize::from(u16::from_le_bytes(
            bytes[pos + 30..pos + 32].try_into().unwrap(),
        ));
        let comment_len = usize::from(u16::from_le_bytes(
            bytes[pos + 32..pos + 34].try_into().unwrap(),
        ));
        names.push(String::from_utf8(bytes[pos + 46..pos + 46 + name_len].to_vec()).unwrap());
        pos += 46 + name_len + extra_len + comment_len;
    }
    names.sort();
    names
}

fn md_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    files.sort();
    files
}

fn answer(id: &str, parent: &str, second: u32, text: &str) -> Value {
    entry(
        id,
        Some(parent),
        second,
        &json!({"role": "assistant", "content": [{"type": "text", "text": text}], "stopReason": "stop"}),
    )
}

fn sample_markdown(
    url: &str,
    question: &str,
    thought: &str,
    response: &str,
    reference: &str,
) -> String {
    format!(
        "## Metadata\n\n\
         - **Model:** `gemini-2.5-pro`\n\
         - **Time:** 2026-01-01 00:00:00 +00:00\n\
         - **URL:** {url}\n\n\
         ## Conversation\n\n\
         ### ⚙️ System\n\n\
         System prompt should be skipped.\n\n\
         ### 🧑‍💻 User\n\n\
         {question}\n\n\
         ### 🤖 Assistant\n\n\
         #### 🤔 Thought Process\n\n\
         {thought}\n\n\
         #### 💡 Response\n\n\
         {response}\n\n\
         ### References\n\n\
         {reference}\n"
    )
}

fn seed_pi_session(home: &Home) -> String {
    write_pi(
        home,
        &[
            header("/work"),
            ask("a1", None, 1, "first question"),
            answer("a2", "a1", 2, "first answer"),
        ],
    );
    home.unihistory(&["import", "--agent", "pi"]);
    home.sessions(&[]).remove(0)
}

#[test]
fn import_single_markdown_and_resolve_by_native_id() {
    let home = Home::new();
    let file = home.path("chat.md");
    fs::write(
        &file,
        sample_markdown(
            "https://gemini.google.com/u/0/app/abc123",
            "Single question",
            "Single thought",
            "Single answer",
            "- [Doc](https://example.com/doc)",
        ),
    )
    .unwrap();

    let missing = home.run(&["show", "afterchat:gemini.google.com/app/abc123"]);
    let missing_err = String::from_utf8_lossy(&missing.stderr);
    assert!(
        !missing.status.success() && missing_err.contains("import --agent afterchat --path"),
        "expected import guidance before importing: {missing_err}"
    );

    home.unihistory(&[
        "import",
        "--agent",
        "afterchat",
        "--path",
        file.to_str().unwrap(),
    ]);
    let sessions = home.sessions(&["--agent", "afterchat"]);
    assert_eq!(sessions.len(), 1, "expected one imported session");

    let shown = home.unihistory(&["show", "afterchat:gemini.google.com/app/abc123"]);
    assert!(
        shown.contains(&sessions[0])
            && shown.contains("Single question")
            && shown.contains("Single thought")
            && shown.contains("Single answer")
            && shown.contains("**References**")
            && !shown.contains("System prompt"),
        "unexpected show output: {shown}"
    );
}

#[test]
fn import_directory_skips_stray_markdown_and_export_failures() {
    let home = Home::new();
    let dir = home.path("exports");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("chat.md"),
        sample_markdown(
            "https://gemini.google.com/app/dir1",
            "Directory question",
            "Directory thought",
            "Directory answer",
            "- [Ref](https://example.com/ref)",
        ),
    )
    .unwrap();
    fs::write(dir.join("README.md"), "# Notes\n\nNot a conversation.\n").unwrap();
    fs::write(
        dir.join("export-failures.md"),
        sample_markdown(
            "https://gemini.google.com/app/failures",
            "Should be ignored",
            "Ignored thought",
            "Ignored answer",
            "- [Ignored](https://example.com/ignored)",
        ),
    )
    .unwrap();

    home.unihistory(&[
        "import",
        "--agent",
        "afterchat",
        "--path",
        dir.to_str().unwrap(),
    ]);
    let sessions = home.sessions(&["--agent", "afterchat"]);
    assert_eq!(sessions.len(), 1, "expected only the valid conversation");
    let shown = home.unihistory(&["show", &sessions[0]]);
    assert!(
        shown.contains("Directory question")
            && !shown.contains("Should be ignored")
            && !shown.contains("Not a conversation"),
        "unexpected directory import output: {shown}"
    );
}

#[test]
fn import_zip_deduplicates_urls_and_skips_non_conversations() {
    let home = Home::new();
    let archive = home.path("exports.zip");
    let short = sample_markdown(
        "https://gemini.google.com/u/0/app/dup42",
        "Short question",
        "Short thought",
        "Short answer",
        "- [Short](https://example.com/s)",
    );
    let long = sample_markdown(
        "https://gemini.google.com/app/dup42/",
        "Longer question from archive",
        "Longer thought from archive",
        "Longer answer from archive with extra detail",
        "- [Long](https://example.com/l)",
    );
    let failures = sample_markdown(
        "https://gemini.google.com/app/failures",
        "Failure report body",
        "Failure thought",
        "Failure answer",
        "- [Fail](https://example.com/f)",
    );
    write_zip(
        &archive,
        &[
            ("a-short.md", short.as_bytes()),
            ("b-long.md", long.as_bytes()),
            ("nested/export-failures.md", failures.as_bytes()),
            ("notes.txt", b"plain text note"),
        ],
    );

    home.unihistory(&[
        "import",
        "--agent",
        "afterchat",
        "--path",
        archive.to_str().unwrap(),
    ]);
    let sessions = home.sessions(&["--agent", "afterchat"]);
    assert_eq!(sessions.len(), 1, "duplicate URLs should yield one session");
    let count = home.event_count(&sessions[0]);
    let shown = home.unihistory(&["show", &sessions[0]]);
    assert!(
        shown.contains("Longer question from archive")
            && shown.contains("Longer thought from archive")
            && shown.contains("Longer answer from archive with extra detail")
            && shown.contains("**References**")
            && shown.contains("- [Long](https://example.com/l)")
            && !shown.contains("Short answer")
            && !shown.contains("Failure report body")
            && !shown.contains("System prompt"),
        "unexpected zip import output: {shown}"
    );

    home.unihistory(&[
        "import",
        "--agent",
        "afterchat",
        "--path",
        archive.to_str().unwrap(),
    ]);
    assert_eq!(home.sessions(&["--agent", "afterchat"]), sessions);
    assert_eq!(
        home.event_count(&sessions[0]),
        count,
        "re-importing the same zip should be idempotent"
    );
}

fn export_afterchat(home: &Home, session: &str, target: &Path) -> String {
    home.unihistory(&[
        "export",
        session,
        "--to",
        "afterchat",
        "--path",
        target.to_str().unwrap(),
    ])
    .trim()
    .to_owned()
}

#[test]
fn export_supports_file_directory_and_zip_and_validates_path_flag() {
    let home = Home::new();
    let session = seed_pi_session(&home);

    let bad_paseo = home.run(&[
        "export",
        &session,
        "--to",
        "paseo",
        "--provider",
        "claude",
        "--path",
        "x.zip",
    ]);
    let bad_paseo_err = String::from_utf8_lossy(&bad_paseo.stderr);
    assert!(
        !bad_paseo.status.success()
            && bad_paseo_err.contains("--path is only valid with afterchat")
            && !home.path(".claude").exists(),
        "expected paseo --path rejection: {bad_paseo_err}"
    );
    let missing_path = home.run(&["export", &session, "--to", "afterchat"]);
    assert!(
        !missing_path.status.success()
            && String::from_utf8_lossy(&missing_path.stderr)
                .contains("--path is required with afterchat"),
        "expected missing --path rejection"
    );

    let file = home.path("single.md");
    let file_id = export_afterchat(&home, &session, &file);
    let original = fs::read_to_string(&file).unwrap();
    assert!(
        original.contains("## Metadata") && original.contains("## Conversation"),
        "expected AfterChat Markdown sections: {original}"
    );
    let overwrite = home.run(&[
        "export",
        &session,
        "--to",
        "afterchat",
        "--path",
        file.to_str().unwrap(),
    ]);
    assert!(
        !overwrite.status.success(),
        "export must refuse overwriting an existing .md file"
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        original,
        "refused overwrite must leave the file unchanged"
    );

    let dir = home.path("export-dir");
    let dir_id = export_afterchat(&home, &session, &dir);
    assert_eq!(md_files(&dir).len(), 1, "expected one exported .md file");

    let archive = home.path("export.zip");
    let zip_id = export_afterchat(&home, &session, &archive);
    let names = zip_entry_names(&archive);
    assert_eq!(names.len(), 1, "expected one entry in export.zip");
    assert!(
        Path::new(&names[0])
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("md")),
        "expected a Markdown archive entry: {}",
        names[0]
    );

    for (target, native_id) in [(&file, &file_id), (&dir, &dir_id), (&archive, &zip_id)] {
        let fresh = Home::new();
        fresh.unihistory(&[
            "import",
            "--agent",
            "afterchat",
            "--path",
            target.to_str().unwrap(),
        ]);
        let shown = fresh.unihistory(&["show", &format!("afterchat:{native_id}")]);
        assert!(
            shown.contains("first question") && shown.contains("first answer"),
            "round-trip through {} lost conversation: {shown}",
            target.display()
        );
    }
}

fn check_materialize_roundtrip(name: &str, is_zip: bool) {
    let home = Home::new();
    seed_pi_session(&home);
    let target = home.path(name);
    let path_arg = target.to_str().unwrap();

    let first = home.unihistory(&["materialize", "--in", "afterchat", "--path", path_arg]);
    assert!(
        first.contains("afterchat: 1 exported, 0 refreshed, 0 removed, 0 up to date, 0 skipped"),
        "unexpected first materialize summary: {first}"
    );
    let second = home.unihistory(&["materialize", "--in", "afterchat", "--path", path_arg]);
    assert!(
        second.contains("afterchat: 0 exported, 0 refreshed, 0 removed, 1 up to date, 0 skipped"),
        "unexpected idempotent materialize summary: {second}"
    );

    append(
        &home.pi_file(),
        &[
            ask("a3", Some("a2"), 3, "continued question"),
            answer("a4", "a3", 4, "continued answer"),
        ],
    );
    home.unihistory(&["import", "--agent", "pi"]);
    let third = home.unihistory(&["materialize", "--in", "afterchat", "--path", path_arg]);
    assert!(
        third.contains("afterchat: 0 exported, 1 refreshed, 1 removed, 0 up to date, 0 skipped"),
        "unexpected refresh materialize summary: {third}"
    );

    if is_zip {
        assert_eq!(
            zip_entry_names(&target).len(),
            1,
            "obsolete export entry should be removed from zip"
        );
    } else {
        assert_eq!(
            md_files(&target).len(),
            1,
            "obsolete export file should be removed from directory"
        );
    }

    let fresh = Home::new();
    fresh.unihistory(&["import", "--agent", "afterchat", "--path", path_arg]);
    let sessions = fresh.sessions(&["--agent", "afterchat"]);
    assert_eq!(sessions.len(), 1, "expected one materialized session");
    let shown = fresh.unihistory(&["show", &sessions[0]]);
    assert!(
        shown.contains("first question")
            && shown.contains("continued question")
            && shown.contains("continued answer"),
        "materialized output missing messages: {shown}"
    );
}

#[test]
fn materialize_validates_targets_and_refreshes_zip_and_directory() {
    let home = Home::new();
    seed_pi_session(&home);

    let missing = home.run(&["materialize", "--in", "claude", "--in", "afterchat"]);
    assert!(
        !missing.status.success() && !home.path(".claude").exists(),
        "missing --path must fail before writing other agents"
    );
    let single_md = home.path("single.md");
    let md_target = home.run(&[
        "materialize",
        "--in",
        "claude",
        "--in",
        "afterchat",
        "--path",
        single_md.to_str().unwrap(),
    ]);
    assert!(
        !md_target.status.success() && !home.path(".claude").exists() && !single_md.exists(),
        "single .md target must fail before writing"
    );
    let corrupt = home.path("corrupt.zip");
    fs::write(&corrupt, "not a zip").unwrap();
    let bad_zip = home.run(&[
        "materialize",
        "--in",
        "afterchat",
        "--path",
        corrupt.to_str().unwrap(),
    ]);
    assert!(
        !bad_zip.status.success(),
        "corrupt zip target must fail materialize"
    );

    check_materialize_roundtrip("archive.zip", true);
    check_materialize_roundtrip("archive-dir", false);
}

#[test]
fn unpack_validates_path_before_merging_and_materializes_targets() {
    let sender = Home::new();
    let session = seed_pi_session(&sender);
    let bundle = sender.path("chat.unihistory");
    sender.unihistory(&[
        "pack",
        &session,
        "--sessions-only",
        "--output",
        bundle.to_str().unwrap(),
    ]);

    let receiver = Home::new();
    for args in [
        vec!["unpack", bundle.to_str().unwrap(), "--in", "afterchat"],
        vec![
            "unpack",
            bundle.to_str().unwrap(),
            "--in",
            "afterchat",
            "--path",
            "single.md",
        ],
        vec![
            "unpack",
            bundle.to_str().unwrap(),
            "--in",
            "claude",
            "--path",
            "out.zip",
        ],
    ] {
        let output = receiver.run(&args);
        assert!(
            !output.status.success() && !receiver.path("unihistory/sessions").exists(),
            "invalid unpack args {args:?} must fail before merging"
        );
    }

    let archive = receiver.path("unpacked.zip");
    receiver.unihistory(&[
        "unpack",
        bundle.to_str().unwrap(),
        "--in",
        "afterchat",
        "--path",
        archive.to_str().unwrap(),
    ]);
    assert_eq!(zip_entry_names(&archive).len(), 1, "expected one zip entry");
    let from_zip = Home::new();
    from_zip.unihistory(&[
        "import",
        "--agent",
        "afterchat",
        "--path",
        archive.to_str().unwrap(),
    ]);
    let zip_sessions = from_zip.sessions(&["--agent", "afterchat"]);
    assert_eq!(zip_sessions.len(), 1, "expected one session from zip");
    assert!(
        from_zip
            .unihistory(&["show", &zip_sessions[0]])
            .contains("first answer"),
        "unpacked zip should contain the session"
    );

    let dir_receiver = Home::new();
    let dir = dir_receiver.path("unpacked-dir");
    dir_receiver.unihistory(&[
        "unpack",
        bundle.to_str().unwrap(),
        "--in",
        "afterchat",
        "--path",
        dir.to_str().unwrap(),
    ]);
    assert_eq!(md_files(&dir).len(), 1, "expected one unpacked .md file");
    let from_dir = Home::new();
    from_dir.unihistory(&[
        "import",
        "--agent",
        "afterchat",
        "--path",
        dir.to_str().unwrap(),
    ]);
    let dir_sessions = from_dir.sessions(&["--agent", "afterchat"]);
    assert_eq!(dir_sessions.len(), 1, "expected one session from directory");
    assert!(
        from_dir
            .unihistory(&["show", &dir_sessions[0]])
            .contains("first answer"),
        "unpacked directory should contain the session"
    );
}

#[test]
fn resume_refuses_afterchat_without_exporting() {
    let home = Home::new();
    let session = seed_pi_session(&home);
    let records = home.path(&format!("unihistory/sessions/{session}/records"));
    let before = fs::read_dir(&records).unwrap().count();
    let output = home.run(&["resume", &session, "--in", "afterchat"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success()
            && stderr.contains("unihistory export --to afterchat --path <path>"),
        "unexpected resume refusal: {stderr}"
    );
    assert_eq!(
        fs::read_dir(&records).unwrap().count(),
        before,
        "refused resume must record no export"
    );
}

#[test]
fn import_path_without_agent_detects_afterchat_and_rejects_invalid_inputs() {
    let home = Home::new();
    let archive = home.path("exports.zip");
    let md_in_zip = sample_markdown(
        "https://chat.deepseek.com/a/chat/s/01625477-ad60-45f1-ace5-9dd1ed7a3947",
        "Zip question",
        "Zip thought",
        "Zip answer",
        "- [Ref](https://example.com/zip)",
    );
    write_zip(&archive, &[("chat.md", md_in_zip.as_bytes())]);

    let zip_run = home.run(&["import", "--path", archive.to_str().unwrap()]);
    assert!(
        zip_run.status.success() && zip_run.stderr.is_empty(),
        "zip import without --agent should succeed silently: stdout={} stderr={}",
        String::from_utf8_lossy(&zip_run.stdout),
        String::from_utf8_lossy(&zip_run.stderr)
    );
    assert!(
        String::from_utf8_lossy(&zip_run.stdout)
            .contains("1 new, 0 updated, 0 forked, 0 unchanged"),
        "expected one new session from zip: {}",
        String::from_utf8_lossy(&zip_run.stdout)
    );

    let single = home.path("single.md");
    fs::write(
        &single,
        sample_markdown(
            "https://gemini.google.com/app/autodetect-single",
            "Single auto question",
            "Single auto thought",
            "Single auto answer",
            "- [Ref](https://example.com/single)",
        ),
    )
    .unwrap();
    let md_run = home.run(&["import", "--path", single.to_str().unwrap()]);
    assert!(
        md_run.status.success() && md_run.stderr.is_empty(),
        "markdown import without --agent should succeed silently: stderr={}",
        String::from_utf8_lossy(&md_run.stderr)
    );

    let dir = home.path("exports-dir");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("chat.md"),
        sample_markdown(
            "https://gemini.google.com/app/autodetect-dir",
            "Dir auto question",
            "Dir auto thought",
            "Dir auto answer",
            "- [Ref](https://example.com/dir)",
        ),
    )
    .unwrap();
    let dir_run = home.run(&["import", "--path", dir.to_str().unwrap()]);
    assert!(
        dir_run.status.success() && dir_run.stderr.is_empty(),
        "directory import without --agent should succeed silently: stderr={}",
        String::from_utf8_lossy(&dir_run.stderr)
    );
    assert_eq!(
        home.sessions(&["--agent", "afterchat"]).len(),
        3,
        "expected zip, markdown, and directory sessions to import without --agent"
    );

    let corrupt = home.path("corrupt.zip");
    fs::write(&corrupt, b"not a zip").unwrap();
    let other_zip = home.path("other.zip");
    write_zip(&other_zip, &[("notes.txt", b"hello")]);
    let bad_md = home.path("bad.md");
    fs::write(&bad_md, "## Metadata\n\nNo conversation here.\n").unwrap();
    let plain = home.path("notes.txt");
    fs::write(&plain, b"plain text").unwrap();

    for (target, expected) in [
        (&corrupt, "reading"),
        (&other_zip, "rikka_hub.db"),
        (&bad_md, "afterchat:"),
        (&plain, "no supported agent recognizes"),
    ] {
        let output = home.run(&["import", "--path", target.to_str().unwrap()]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success()
                && stdout.is_empty()
                && stderr.lines().count() == 1
                && stderr.contains(expected),
            "unexpected failure output for {}: status={} stdout={stdout:?} stderr={stderr:?}",
            target.display(),
            output.status
        );
    }
}
