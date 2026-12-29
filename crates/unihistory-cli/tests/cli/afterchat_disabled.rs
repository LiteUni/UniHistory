//! Checks for CLI behavior when built with `--no-default-features` (no `afterchat`).

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::support::{Home, ask, header, write_pi};

    #[test]
    fn import_all_skips_disabled_afterchat_and_explicit_commands_fail() {
        let home = Home::new();
        let empty_import = home.run(&["import"]);
        assert!(
            empty_import.status.success(),
            "import should skip disabled afterchat: {}",
            String::from_utf8_lossy(&empty_import.stderr)
        );

        let file = home.path("chat.md");
        fs::write(&file, "## Metadata\n\n## Conversation\n").unwrap();
        let import = home.run(&[
            "import",
            "--agent",
            "afterchat",
            "--path",
            file.to_str().unwrap(),
        ]);
        let import_err = String::from_utf8_lossy(&import.stderr);
        assert!(
            !import.status.success() && import_err.contains("afterchat support is disabled"),
            "expected disabled error on import: {import_err}"
        );
        let auto_import = home.run(&["import", "--path", file.to_str().unwrap()]);
        let auto_import_err = String::from_utf8_lossy(&auto_import.stderr);
        assert!(
            !auto_import.status.success()
                && auto_import_err.contains("afterchat support is disabled"),
            "expected disabled error on auto-detected import: {auto_import_err}"
        );

        write_pi(&home, &[header("/work"), ask("a1", None, 1, "question")]);
        home.unihistory(&["import"]);
        let session = home.sessions(&[]).remove(0);

        let export = home.run(&["export", &session, "--to", "afterchat"]);
        let export_err = String::from_utf8_lossy(&export.stderr);
        assert!(
            !export.status.success() && export_err.contains("afterchat support is disabled"),
            "expected disabled error on export: {export_err}"
        );

        let materialize = home.run(&["materialize", "--in", "afterchat", "--path", "out.md"]);
        let materialize_err = String::from_utf8_lossy(&materialize.stderr);
        assert!(
            !materialize.status.success()
                && materialize_err.contains("afterchat support is disabled"),
            "expected disabled error on materialize: {materialize_err}"
        );
    }
}
