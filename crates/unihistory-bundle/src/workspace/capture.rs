use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};

use crate::digest;
use crate::workspace::{Base, Earlier, Remote, Workspace, git, lfs};

const UPSTREAM: &str = "@{upstream}";

const IN_PROGRESS: [&str; 6] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
];

fn git_location(cwd: &Path) -> Result<Option<(PathBuf, String)>> {
    let Some(top) = git::probe(cwd, &["rev-parse", "--show-toplevel"])? else {
        return Ok(None);
    };
    let prefix = git::run(cwd, &["rev-parse", "--show-prefix"])?;
    let directory = prefix.trim_end_matches('/').to_owned();
    let depth = directory.split('/').filter(|part| !part.is_empty()).count();
    let mut candidate = Some(cwd);
    for _ in 0..depth {
        candidate = candidate.and_then(Path::parent);
    }
    let top_canonical = fs::canonicalize(&top).ok();
    let root = match (candidate, &top_canonical) {
        (Some(ancestor), Some(expected))
            if fs::canonicalize(ancestor).ok().as_ref() == Some(expected) =>
        {
            ancestor.components().collect()
        }
        _ => Path::new(&top).components().collect(),
    };
    Ok(Some((root, directory)))
}

/// Returns the repository root holding `cwd` and the relative subdirectory, or `cwd` itself outside git.
pub(crate) fn locate(cwd: &Path) -> Result<(PathBuf, String)> {
    if !cwd.is_dir() {
        bail!("{} no longer exists", cwd.display());
    }
    Ok(git_location(cwd)?.unwrap_or_else(|| (cwd.to_path_buf(), String::new())))
}

/// Snapshots the repository or plain directory at `cwd` into `bundle`, returning any Git LFS objects found.
pub(crate) fn capture(
    cwd: &Path,
    self_contained: bool,
    earlier: Option<&Earlier<'_>>,
    bundle: &Path,
    lfs_storage: &Path,
) -> Result<(Workspace, Vec<(String, PathBuf)>)> {
    let Some((root, _)) = git_location(cwd)? else {
        let workspace = capture_directory(cwd, earlier, bundle)?;
        return Ok((workspace, Vec::new()));
    };
    let git_path = |name: &str| -> Result<PathBuf> {
        let path = git::run(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-path", name],
        )?;
        Ok(PathBuf::from(path))
    };
    for name in IN_PROGRESS {
        if git_path(name)?.exists() {
            bail!("{} has an operation in progress ({name})", root.display());
        }
    }
    if !git::run(&root, &["ls-files", "--unmerged"])?.is_empty() {
        bail!("{} has unresolved conflicts", root.display());
    }

    // Keep Git LFS clean output inside scratch storage rather than mutating the sender's `.git`.
    let lfs_option = format!("lfs.storage={}", lfs_storage.display());
    let status = git::run(
        &root,
        &[
            "-c",
            &lfs_option,
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--ignore-submodules=none",
        ],
    )?;
    for line in status.lines() {
        let state = line.split(' ').nth(2).unwrap_or_default().as_bytes();
        let is_entry = line.starts_with("1 ") || line.starts_with("2 ");
        if is_entry && matches!(state, [b'S', _, b'M', ..] | [b'S', _, _, b'U', ..]) {
            bail!(
                "{} has uncommitted changes in a submodule, which bundles cannot carry",
                root.display()
            );
        }
    }

    let staged = git::run(&root, &["ls-files", "--stage", "-z"])?;
    let submodules: Vec<String> = staged
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("160000 "))
        .filter_map(|entry| entry.split_once('\t'))
        .map(|(_, path)| path.to_owned())
        .filter(|path| root.join(path).join(".git").exists())
        .collect();
    verify_submodules(&root, &submodules)?;

    let refs = inspect_refs(&root, self_contained)?;
    let (index_commit, worktree_commit, intent, has_lfs, lfs_objects) =
        write_snapshot_bundle(&root, &refs, earlier, bundle, lfs_storage)?;

    let workspace = Workspace {
        root: root.to_string_lossy().into_owned(),
        directories: BTreeMap::new(),
        plain: false,
        head: refs.head,
        branch: refs.branch,
        base: refs.base,
        remotes: refs.remotes,
        upstream: refs.upstream,
        tracking: refs.tracking,
        intent,
        submodules,
        lfs: has_lfs,
        index: index_commit,
        worktree: worktree_commit,
    };
    Ok((workspace, lfs_objects))
}

struct RepoRefs {
    head: Option<String>,
    branch: Option<String>,
    remotes: Vec<Remote>,
    upstream: Option<(String, String)>,
    tracking: Option<(String, String)>,
    base: Option<Base>,
}

fn inspect_refs(root: &Path, self_contained: bool) -> Result<RepoRefs> {
    let head = git::probe(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    let branch = git::branch_of(root)?;
    let mut remotes = Vec::new();
    for name in git::run(root, &["remote"])?.lines() {
        let url = git::run(root, &["remote", "get-url", name])?;
        remotes.push(Remote {
            name: name.to_owned(),
            url: git::strip_url_credentials(&url),
        });
    }
    let upstream = match &branch {
        Some(branch) => {
            let remote = git::probe(root, &["config", &format!("branch.{branch}.remote")])?;
            let merge = git::probe(root, &["config", &format!("branch.{branch}.merge")])?;
            remote.zip(merge)
        }
        None => None,
    };
    let upstream_remote = upstream
        .as_ref()
        .filter(|(remote, _)| remotes.iter().any(|known| known.name == *remote));
    let tracking = match &upstream {
        Some(_) => git::probe(root, &["rev-parse", "--symbolic-full-name", UPSTREAM])?.zip(
            git::probe(root, &["rev-parse", "--verify", "--quiet", UPSTREAM])?,
        ),
        None => None,
    };
    let base = match (upstream_remote, &head) {
        (Some((remote, _)), Some(_)) if !self_contained => {
            git::probe(root, &["merge-base", "HEAD", UPSTREAM])?.map(|commit| Base {
                remote: remote.clone(),
                commit,
            })
        }
        _ => None,
    };
    if base.is_none() && git::run(root, &["rev-parse", "--is-shallow-repository"])? == "true" {
        bail!(
            "{} is a shallow clone without an upstream to fetch its history from",
            root.display()
        );
    }
    Ok(RepoRefs {
        head,
        branch,
        remotes,
        upstream,
        tracking,
        base,
    })
}

type SnapshotOutput = (String, String, Vec<String>, bool, Vec<(String, PathBuf)>);

fn write_snapshot_bundle(
    root: &Path,
    refs: &RepoRefs,
    earlier: Option<&Earlier<'_>>,
    bundle: &Path,
    lfs_storage: &Path,
) -> Result<SnapshotOutput> {
    let git_path = |name: &str| -> Result<PathBuf> {
        let path = git::run(
            root,
            &["rev-parse", "--path-format=absolute", "--git-path", name],
        )?;
        Ok(PathBuf::from(path))
    };
    let lfs_option = format!("lfs.storage={}", lfs_storage.display());

    // Write snapshot objects to a scratch bare store borrowing existing objects through alternates.
    let scratch = digest::private_tempdir()?;
    let store = scratch.path().join("store.git");
    git::run(
        scratch.path(),
        &["init", "--quiet", "--bare", git::path_str(&store)?],
    )?;
    let objects = git_path("objects")?;
    fs::write(
        store.join("objects/info/alternates"),
        format!("{}\n", objects.display()),
    )?;
    let index = git_path("index")?;
    let staged_index = scratch.path().join("staged");
    let full_index = scratch.path().join("full");
    if index.exists() {
        let index_mtime = fs::metadata(&index)?.modified()?;
        fs::copy(&index, &staged_index)?;
        fs::copy(&index, &full_index)?;
        // Preserve the source index mtime so `git add --all` keeps racy-clean detection intact for same-size edits.
        fs::OpenOptions::new()
            .write(true)
            .open(&full_index)?
            .set_modified(index_mtime)?;
    }

    let snapshot_command = |index_file: &Path| -> Command {
        let mut cmd = git::command(root);
        cmd.args(["-c", &lfs_option])
            .env("GIT_INDEX_FILE", index_file)
            .env("GIT_OBJECT_DIRECTORY", store.join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &objects)
            .envs(git::IDENTITY);
        cmd
    };
    let snapshot = |index_file: &Path, args: &[&str]| -> Result<String> {
        let mut cmd = snapshot_command(index_file);
        cmd.args(args);
        git::output(cmd)
    };

    let index_message = format!("index {}", git::stamp());
    let worktree_message = format!("worktree {}", git::stamp());
    let staged_tree = snapshot(&staged_index, &["write-tree"])?;
    let listed = git::run(root, &["ls-files", "-z"])?;
    let written = snapshot(
        &staged_index,
        &["ls-tree", "-r", "-z", "--name-only", &staged_tree],
    )?;
    let written: HashSet<&str> = written.split('\0').collect();
    let intent: Vec<String> = listed
        .split('\0')
        .filter(|path| !path.is_empty() && !written.contains(path))
        .map(str::to_owned)
        .collect();

    let mut index_commit_args = vec!["commit-tree", &staged_tree, "-m", &index_message];
    if let Some(head) = &refs.head {
        index_commit_args.extend(["-p", head.as_str()]);
    }
    let index_commit = snapshot(&staged_index, &index_commit_args)?;

    snapshot(&full_index, &["add", "--all"])?;
    let full_tree = snapshot(&full_index, &["write-tree"])?;
    let mut worktree_commit_args = vec!["commit-tree", &full_tree, "-m", &worktree_message];
    if let Some(head) = &refs.head {
        worktree_commit_args.extend(["-p", head.as_str()]);
    }
    worktree_commit_args.extend(["-p", index_commit.as_str()]);
    let worktree_commit = snapshot(&full_index, &worktree_commit_args)?;

    let lfs_paths = snapshot(&full_index, &["ls-files", "-z", ":(attr:filter=lfs)"])?;
    let has_lfs = lfs_paths.split('\0').any(|path| !path.is_empty());

    let lfs_objects = write_bundle_and_collect_lfs(
        &store,
        root,
        refs,
        (&index_commit, &worktree_commit),
        earlier,
        (bundle, lfs_storage),
        &|| snapshot_command(&full_index),
    )?;

    Ok((index_commit, worktree_commit, intent, has_lfs, lfs_objects))
}

fn write_bundle_and_collect_lfs(
    store: &Path,
    root: &Path,
    refs: &RepoRefs,
    commits: (&str, &str),
    earlier: Option<&Earlier<'_>>,
    outputs: (&Path, &Path),
    make_snapshot_git: &dyn Fn() -> Command,
) -> Result<Vec<(String, PathBuf)>> {
    let (index_commit, worktree_commit) = commits;
    let (bundle, lfs_storage) = outputs;
    let mut bundle_refs = vec![
        ("refs/unihistory/index", index_commit),
        ("refs/unihistory/worktree", worktree_commit),
    ];
    if let Some(head) = &refs.head {
        bundle_refs.push(("refs/unihistory/head", head));
    }
    if let Some((_, commit)) = &refs.tracking {
        bundle_refs.push(("refs/unihistory/upstream", commit));
    }
    for (name, commit) in &bundle_refs {
        git::run(store, &["update-ref", name, commit])?;
    }

    let mut args = vec!["bundle", "create", "--quiet", git::path_str(bundle)?];
    args.extend(bundle_refs.iter().map(|(name, _)| *name));
    let mut excluded: Vec<String> = refs
        .base
        .iter()
        .map(|base| format!("^{}", base.commit))
        .collect();
    excluded.extend(leave_out(store, earlier)?);
    args.extend(excluded.iter().map(String::as_str));
    git::run(store, &args)?;

    let mut listing = vec!["rev-list", "--objects", "--no-object-names"];
    listing.extend(bundle_refs.iter().map(|(_, commit)| *commit));
    listing.extend(excluded.iter().map(String::as_str));
    lfs::collect_objects(make_snapshot_git, root, lfs_storage, &listing)
}

fn verify_submodules(root: &Path, submodules: &[String]) -> Result<()> {
    if submodules.is_empty() {
        return Ok(());
    }
    let declared = git::probe(
        root,
        &[
            "config",
            "-z",
            "--file",
            ".gitmodules",
            "--get-regexp",
            r"^submodule\..*\.path$",
        ],
    )?
    .unwrap_or_default();
    let declared: HashSet<&str> = declared
        .split('\0')
        .filter_map(|entry| entry.split_once('\n').map(|(_, path)| path))
        .collect();
    for path in submodules {
        if !declared.contains(path.as_str()) {
            bail!(
                "submodule {path} of {} has no entry in .gitmodules",
                root.display()
            );
        }
        let submodule = root.join(path);
        let commit = git::run(&submodule, &["rev-parse", "HEAD"])?;
        if git::run(&submodule, &["branch", "--remotes", "--contains", &commit])?
            .trim()
            .is_empty()
        {
            bail!("commit {commit} of submodule {path} is on none of its remotes, push it first");
        }
    }
    Ok(())
}

fn capture_directory(
    dir: &Path,
    earlier: Option<&Earlier<'_>>,
    bundle: &Path,
) -> Result<Workspace> {
    let scratch = digest::private_tempdir()?;
    let store = scratch.path().join("store.git");
    let index = scratch.path().join("index");
    git::run(
        scratch.path(),
        &["init", "--quiet", "--bare", git::path_str(&store)?],
    )?;
    git::detached(&store, dir, &index, &["add", "--all"])?;
    let staged = git::detached(&store, dir, &index, &["ls-files", "--stage"])?;
    if staged.lines().any(|line| line.starts_with("160000 ")) {
        bail!(
            "{} holds git repositories, which bundles cannot carry",
            dir.display()
        );
    }
    let tree = git::detached(&store, dir, &index, &["write-tree"])?;
    let commit = git::detached(
        &store,
        dir,
        &index,
        &[
            "commit-tree",
            &tree,
            "-m",
            &format!("worktree {}", git::stamp()),
        ],
    )?;
    git::run(&store, &["update-ref", "refs/unihistory/worktree", &commit])?;
    let mut args = vec![
        "bundle",
        "create",
        "--quiet",
        git::path_str(bundle)?,
        "refs/unihistory/worktree",
    ];
    let excluded = leave_out(&store, earlier)?;
    args.extend(excluded.iter().map(String::as_str));
    git::run(&store, &args)?;
    Ok(Workspace {
        root: dir.to_string_lossy().into_owned(),
        directories: BTreeMap::new(),
        plain: true,
        head: None,
        branch: None,
        base: None,
        remotes: Vec::new(),
        upstream: None,
        tracking: None,
        intent: Vec::new(),
        submodules: Vec::new(),
        lfs: false,
        index: commit.clone(),
        worktree: commit,
    })
}

fn leave_out(store: &Path, earlier: Option<&Earlier<'_>>) -> Result<Vec<String>> {
    let Some(earlier) = earlier else {
        return Ok(Vec::new());
    };
    git::fetch(store, earlier.bundle, "refs/unihistory/earlier")?;
    Ok(earlier
        .workspace
        .commits()
        .into_iter()
        .map(|commit| format!("^{commit}"))
        .collect())
}
