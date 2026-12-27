use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, thread};

use anyhow::{Context, Result, anyhow, bail};

pub(super) const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "unihistory"),
    ("GIT_AUTHOR_EMAIL", "unihistory@localhost"),
    ("GIT_COMMITTER_NAME", "unihistory"),
    ("GIT_COMMITTER_EMAIL", "unihistory@localhost"),
];

const INHERITED_ENV: [&str; 8] = [
    "GIT_ALLOW_PROTOCOL",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
];

const BASE_PROTOCOL_CONFIG: [(&str, &str); 6] = [
    ("protocol.allow", "never"),
    ("protocol.git.allow", "always"),
    ("protocol.http.allow", "always"),
    ("protocol.https.allow", "always"),
    ("protocol.ssh.allow", "always"),
    ("protocol.file.allow", "user"),
];

/// Builds a `git` command in `dir` isolated from inherited repository environment variables.
pub(super) fn command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for name in INHERITED_ENV {
        command.env_remove(name);
    }
    apply_protocol_config(&mut command);
    command.current_dir(dir);
    command
}

fn apply_protocol_config(command: &mut Command) {
    let count = env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut file_allow: Vec<(usize, OsString)> = Vec::new();
    for (key, value) in env::vars_os() {
        let Some(name) = key.to_str() else {
            continue;
        };
        if let Some(index_text) = name.strip_prefix("GIT_CONFIG_KEY_") {
            command.env_remove(&key);
            if let Ok(index) = index_text.parse::<usize>()
                && index < count
                && value
                    .to_string_lossy()
                    .eq_ignore_ascii_case("protocol.file.allow")
                && let Some(entry_value) = env::var_os(format!("GIT_CONFIG_VALUE_{index}"))
            {
                file_allow.push((index, entry_value));
            }
        } else if name.starts_with("GIT_CONFIG_VALUE_") {
            command.env_remove(&key);
        }
    }
    file_allow.sort_by_key(|(index, _)| *index);
    let total = BASE_PROTOCOL_CONFIG.len() + file_allow.len();
    command.env("GIT_CONFIG_COUNT", total.to_string());
    for (index, (key, value)) in BASE_PROTOCOL_CONFIG.iter().enumerate() {
        command.env(format!("GIT_CONFIG_KEY_{index}"), key);
        command.env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
    for (offset, (_, value)) in file_allow.into_iter().enumerate() {
        let index = BASE_PROTOCOL_CONFIG.len() + offset;
        command.env(format!("GIT_CONFIG_KEY_{index}"), "protocol.file.allow");
        command.env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
}

pub(super) fn detached_command(store: &Path, dir: &Path, index: &Path) -> Command {
    let mut command = command(dir);
    command
        .env("GIT_DIR", store)
        .env("GIT_WORK_TREE", dir)
        .env("GIT_INDEX_FILE", index)
        .envs(IDENTITY);
    command
}

pub(super) fn detached(store: &Path, dir: &Path, index: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = detached_command(store, dir, index);
    cmd.args(args);
    output(cmd)
}

pub(super) fn run(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = command(dir);
    cmd.args(args);
    output(cmd)
}

pub(super) fn probe(dir: &Path, args: &[&str]) -> Result<Option<String>> {
    let result = command(dir)
        .args(args)
        .output()
        .context("running git, is it installed?")?;
    if !result.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&result.stdout)
            .trim_end_matches(['\r', '\n'])
            .to_owned(),
    ))
}

pub(super) fn output(mut cmd: Command) -> Result<String> {
    let result = cmd.output().context("running git, is it installed?")?;
    if !result.status.success() {
        let args: Vec<&OsStr> = cmd.get_args().collect();
        let rendered_args = redact_credentials(&args.join(OsStr::new(" ")).to_string_lossy());
        let stderr = redact_credentials(String::from_utf8_lossy(&result.stderr).trim());
        bail!("git {rendered_args} failed: {stderr}");
    }
    Ok(String::from_utf8_lossy(&result.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

/// Strips credentials from HTTP(S)/FTP(S) URLs while keeping SSH usernames intact.
pub(super) fn strip_url_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let lower = scheme.to_ascii_lowercase();
    if !matches!(lower.as_str(), "http" | "https" | "ftp" | "ftps") {
        return url.to_owned();
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_part = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let tail = &rest[authority_end..];
    let cleaned_tail = strip_sensitive_query(tail);
    format!("{scheme}://{host_part}{cleaned_tail}")
}

fn strip_sensitive_query(tail: &str) -> String {
    let (before_frag, frag) = tail
        .find('#')
        .map_or((tail, ""), |index| (&tail[..index], &tail[index..]));
    let Some((path, query)) = before_frag.split_once('?') else {
        return tail.to_owned();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| !pair.is_empty() && !is_sensitive_param(pair))
        .collect();
    if kept.is_empty() {
        format!("{path}{frag}")
    } else {
        format!("{path}?{}{frag}", kept.join("&"))
    }
}

fn is_sensitive_param(pair: &str) -> bool {
    let key = pair
        .split_once('=')
        .map_or(pair, |(key, _)| key)
        .to_ascii_lowercase();
    matches!(
        key.as_str(),
        "token"
            | "access_token"
            | "private_token"
            | "auth"
            | "password"
            | "pass"
            | "key"
            | "secret"
            | "sig"
            | "signature"
            | "x-amz-signature"
            | "x-amz-security-token"
            | "x-amz-credential"
    )
}

const fn is_url_delimiter(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\'' | '"' | '<' | '>' | '(' | ')' | ',')
}

fn redact_credentials(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut start = 0;
    let mut in_delim = false;
    let mut initialized = false;
    for (index, ch) in text.char_indices() {
        let delim = is_url_delimiter(ch);
        if !initialized {
            in_delim = delim;
            initialized = true;
            continue;
        }
        if delim != in_delim {
            let chunk = &text[start..index];
            if in_delim {
                result.push_str(chunk);
            } else {
                result.push_str(&strip_url_credentials(chunk));
            }
            start = index;
            in_delim = delim;
        }
    }
    if initialized {
        let chunk = &text[start..];
        if in_delim {
            result.push_str(chunk);
        } else {
            result.push_str(&strip_url_credentials(chunk));
        }
    }
    result
}

/// Runs `cmd` while feeding `input` on a dedicated thread so full pipes cannot deadlock.
pub(super) fn pipe_stdin(mut cmd: Command, input: &[u8]) -> Result<Vec<u8>> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git, is it installed?")?;
    let mut stdin = child.stdin.take().context("git stdin is piped")?;
    let payload = input.to_vec();
    let writer = thread::spawn(move || stdin.write_all(&payload));
    let result = child.wait_with_output()?;
    let write_result = writer
        .join()
        .map_err(|_| anyhow!("stdin writer thread panicked"))?;
    if !result.status.success() {
        bail!(
            "git failed: {}",
            redact_credentials(String::from_utf8_lossy(&result.stderr).trim())
        );
    }
    write_result?;
    Ok(result.stdout)
}

pub(super) fn fetch(dir: &Path, bundle: &Path, namespace: &str) -> Result<()> {
    let refspec = format!("refs/unihistory/*:{namespace}/*");
    run(
        dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "-c",
            "fetch.recurseSubmodules=false",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            path_str(bundle)?,
            &refspec,
        ],
    )?;
    Ok(())
}

pub(super) fn forget_refs(dir: &Path, prefix: &str) -> Result<()> {
    let refs = run(dir, &["for-each-ref", "--format=%(refname)", prefix])?;
    for name in refs.lines() {
        run(dir, &["update-ref", "-d", name])?;
    }
    Ok(())
}

pub(super) fn branch_of(dir: &Path) -> Result<Option<String>> {
    let full = probe(dir, &["symbolic-ref", "--quiet", "HEAD"])?;
    Ok(full.and_then(|full| full.strip_prefix("refs/heads/").map(str::to_owned)))
}

pub(super) fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("{} is not valid UTF-8", path.display()))
}

pub(super) fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::{redact_credentials, strip_url_credentials};

    #[test]
    fn strips_http_credentials_and_tokens_while_keeping_ssh_urls() {
        assert_eq!(
            strip_url_credentials("https://user:secret@github.com/org/repo.git"),
            "https://github.com/org/repo.git"
        );
        assert_eq!(
            strip_url_credentials("http://tok@host:8080/repo.git?access_token=abc&keep=1#frag"),
            "http://host:8080/repo.git?keep=1#frag"
        );
        assert_eq!(
            strip_url_credentials("https://github.com/org/repo.git?token=secret"),
            "https://github.com/org/repo.git"
        );
        assert_eq!(
            strip_url_credentials("ssh://git@github.com:22/org/repo.git"),
            "ssh://git@github.com:22/org/repo.git"
        );
        assert_eq!(
            strip_url_credentials("git@github.com:org/repo.git"),
            "git@github.com:org/repo.git"
        );
        assert_eq!(
            redact_credentials("fatal: repository 'https://user:pass@host/repo.git/' not found"),
            "fatal: repository 'https://host/repo.git/' not found"
        );
        assert_eq!(
            redact_credentials("failed (https://host/repo?token=secret), ssh://git@host/repo"),
            "failed (https://host/repo), ssh://git@host/repo"
        );
    }
}
