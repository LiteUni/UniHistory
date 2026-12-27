use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{str, thread};

use anyhow::{Context, Result, bail};

use crate::digest;
use crate::workspace::git;

const MAX_POINTER_BYTES: u64 = 1024;
const POINTER_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/";
const OBJECT_BATCH_SIZE: usize = 4096;

/// Returns git blobs among `objects` whose contents are Git LFS pointer files.
pub(super) fn pointers(
    make_git: &dyn Fn() -> Command,
    objects: &[&str],
) -> Result<HashMap<String, Vec<u8>>> {
    let mut found = HashMap::new();
    if objects.is_empty() {
        return Ok(found);
    }
    let mut check = make_git();
    check.args([
        "cat-file",
        "--batch-check=%(objectname) %(objecttype) %(objectsize)",
    ]);
    let listed = git::pipe_stdin(check, format!("{}\n", objects.join("\n")).as_bytes())?;
    let listed = String::from_utf8_lossy(&listed);
    let small: Vec<&str> = listed
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(' ');
            let (Some(name), Some("blob"), Some(size), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return None;
            };
            size.parse::<u64>()
                .ok()
                .filter(|size| *size < MAX_POINTER_BYTES)
                .map(|_| name)
        })
        .collect();
    if small.is_empty() {
        return Ok(found);
    }

    let mut batch = make_git();
    batch.args(["cat-file", "--batch"]);
    let contents = git::pipe_stdin(batch, format!("{}\n", small.join("\n")).as_bytes())?;
    let mut rest = contents.as_slice();
    while let Some(end) = rest.iter().position(|&byte| byte == b'\n') {
        let header = String::from_utf8_lossy(&rest[..end]);
        let mut parts = header.split(' ');
        let (Some(name), Some(_kind), Some(size_text), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            break;
        };
        let size: usize = size_text.parse()?;
        let body_start = end + 1;
        let Some(body_end) = body_start.checked_add(size) else {
            bail!("Git LFS pointer batch output overflowed");
        };
        let Some(body) = rest.get(body_start..body_end) else {
            bail!("truncated Git LFS pointer batch output");
        };
        if body.starts_with(POINTER_PREFIX) {
            found.insert(name.to_owned(), body.to_vec());
        }
        rest = rest.get(body_end + 1..).unwrap_or(&[]);
    }
    Ok(found)
}

/// Collects local Git LFS object paths referenced by pointer blobs emitted by `rev_list_args`.
pub(super) fn collect_objects(
    make_git: &dyn Fn() -> Command,
    root: &Path,
    lfs_storage: &Path,
    rev_list_args: &[&str],
) -> Result<Vec<(String, PathBuf)>> {
    let mut rev_list = make_git();
    let mut child = rev_list
        .args(rev_list_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git, is it installed?")?;
    let stdout = child
        .stdout
        .take()
        .context("git rev-list stdout is piped")?;
    let mut err_pipe = child
        .stderr
        .take()
        .context("git rev-list stderr is piped")?;
    let stderr_thread = thread::spawn(move || {
        let mut stderr = String::new();
        drop(err_pipe.read_to_string(&mut stderr));
        stderr
    });
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut batch = Vec::with_capacity(OBJECT_BATCH_SIZE);
    let mut oids = BTreeSet::new();
    let scan_result = (|| -> Result<()> {
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let object = line.trim_end_matches(['\r', '\n']);
            if object.is_empty() {
                continue;
            }
            batch.push(object.to_owned());
            if batch.len() >= OBJECT_BATCH_SIZE {
                collect_pointer_oids(make_git, &batch, &mut oids)?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            collect_pointer_oids(make_git, &batch, &mut oids)?;
        }
        Ok(())
    })();
    drop(reader);
    if scan_result.is_err() {
        drop(child.kill());
    }
    let status = child.wait();
    let stderr = stderr_thread.join().unwrap_or_default();
    scan_result?;
    if !status?.success() {
        bail!("git rev-list failed: {}", stderr.trim());
    }
    if oids.is_empty() {
        return Ok(Vec::new());
    }
    let common = git::run(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let storages = [
        lfs_storage.join("objects"),
        PathBuf::from(common).join("lfs/objects"),
    ];
    let mut collected = Vec::new();
    for oid in oids {
        let relative = Path::new(&oid[..2]).join(&oid[2..4]).join(&oid);
        if let Some(path) = storages
            .iter()
            .map(|storage| storage.join(&relative))
            .find(|path| path.is_file())
        {
            collected.push((oid, path));
        }
    }
    Ok(collected)
}

fn collect_pointer_oids(
    make_git: &dyn Fn() -> Command,
    objects: &[String],
    oids: &mut BTreeSet<String>,
) -> Result<()> {
    let refs: Vec<&str> = objects.iter().map(String::as_str).collect();
    let found = pointers(make_git, &refs)?;
    for pointer in found.values() {
        if let Some(oid) = oid_of(pointer) {
            oids.insert(oid.to_owned());
        }
    }
    Ok(())
}

/// Copies verified Git LFS object files into the target repository's shared `lfs/objects` directory.
pub(super) fn install_objects(dir: &Path, lfs_objects: &BTreeMap<String, PathBuf>) -> Result<()> {
    if lfs_objects.is_empty() {
        return Ok(());
    }
    let common = PathBuf::from(git::run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    for (oid, source) in lfs_objects {
        let dest = common
            .join("lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(oid);
        if dest.exists() {
            continue;
        }
        let parent = dest.parent().context("Git LFS object has a parent dir")?;
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let temp = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("creating temporary LFS object in {}", parent.display()))?;
        let mut reader =
            File::open(source).with_context(|| format!("opening {}", source.display()))?;
        let mut writer = temp.as_file();
        io::copy(&mut reader, &mut writer)?;
        if let Err(err) = temp.persist_noclobber(&dest)
            && err.error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(err.error)
                .with_context(|| format!("installing Git LFS object {}", dest.display()));
        }
    }
    Ok(())
}

/// Fails if any `filter=lfs` file in `dir` remained an un-smudged pointer matching `worktree_commit`.
pub(super) fn verify_smudged(dir: &Path, worktree_commit: &str) -> Result<()> {
    let listed = git::run(dir, &["ls-tree", "-r", "-z", worktree_commit])?;
    let mut blobs = Vec::new();
    for entry in listed.split('\0') {
        if let Some((meta, path)) = entry.split_once('\t') {
            let mut parts = meta.split(' ');
            if let (Some(_mode), Some("blob"), Some(blob), None) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            {
                blobs.push((blob, path));
            }
        }
    }
    let mut seen_blobs = BTreeSet::new();
    let names: Vec<&str> = blobs
        .iter()
        .filter_map(|(blob, _)| seen_blobs.insert(*blob).then_some(*blob))
        .collect();
    let found = pointers(&|| git::command(dir), &names)?;

    let mut unfilled = Vec::new();
    for (blob, path) in blobs {
        let Some(pointer) = found.get(blob) else {
            continue;
        };
        let file_path = dir.join(path);
        // Skip reading large smudged files when their size already rules out matching the pointer.
        let Ok(meta) = fs::symlink_metadata(&file_path) else {
            continue;
        };
        if !meta.file_type().is_file() || u64::try_from(pointer.len()).ok() != Some(meta.len()) {
            continue;
        }
        if fs::read(&file_path).is_ok_and(|bytes| bytes == *pointer) {
            unfilled.push(path);
        }
    }
    if unfilled.is_empty() {
        return Ok(());
    }

    let mut attributes = git::command(dir);
    attributes.args(["check-attr", "-z", "--stdin", "filter"]);
    let paths: Vec<u8> = unfilled
        .iter()
        .flat_map(|path| path.bytes().chain([0]))
        .collect();
    let output = git::pipe_stdin(attributes, &paths)?;
    let fields: Vec<&[u8]> = output.split(|&byte| byte == 0).collect();
    for entry in fields.chunks(3) {
        if let [path, _, b"lfs"] = entry {
            bail!(
                "Git LFS left {} as a pointer instead of its content",
                String::from_utf8_lossy(path)
            );
        }
    }
    Ok(())
}

fn oid_of(pointer: &[u8]) -> Option<&str> {
    str::from_utf8(pointer)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("oid sha256:"))
        .filter(|oid| digest::is_sha256_hex(oid))
}
