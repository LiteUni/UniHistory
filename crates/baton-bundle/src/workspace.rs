use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

// Snapshot commits need an author even where git has no identity configured
const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "baton"),
    ("GIT_AUTHOR_EMAIL", "baton@localhost"),
    ("GIT_COMMITTER_NAME", "baton"),
    ("GIT_COMMITTER_EMAIL", "baton@localhost"),
];

// States a snapshot cannot carry, each named by its file in the git directory
const IN_PROGRESS: [&str; 6] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
];

// The git repository the sessions of a bundle ran in, as the manifest records it
#[derive(Serialize, Deserialize)]
pub(crate) struct Workspace {
    // The repository root on the sending side
    pub(crate) root: String,
    // The directory of each session inside the repository, empty for the root itself
    pub(crate) directories: BTreeMap<String, String>,
    // A directory outside any repository, restored without one
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    plain: bool,
    // None for a branch without commits
    head: Option<String>,
    // None for a detached HEAD
    branch: Option<String>,
    // A commit the receiver fetches from a remote rather than from the bundle
    base: Option<Base>,
    remotes: Vec<Remote>,
    // `branch.<name>.remote` and `branch.<name>.merge` of the branch
    upstream: Option<(String, String)>,
    // The ref of the upstream, such as `refs/remotes/origin/main` or a local branch, and its commit, recreated when the receiver has none
    tracking: Option<(String, String)>,
    // Paths added with --intent-to-add, which the index tree leaves out
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    intent: Vec<String>,
    // The staged state, a commit on HEAD
    index: String,
    // Every file that is not ignored, a commit on HEAD and the index commit
    worktree: String,
}

#[derive(Serialize, Deserialize)]
struct Base {
    remote: String,
    commit: String,
}

#[derive(Serialize, Deserialize)]
struct Remote {
    name: String,
    url: String,
}

// Snapshots the repository holding `cwd` into a git bundle at `bundle`, writing nothing to the repository
pub(crate) fn capture(cwd: &Path, self_contained: bool, bundle: &Path) -> Result<Workspace> {
    let Some(root) = probe(cwd, &["rev-parse", "--show-toplevel"])?.map(PathBuf::from) else {
        return capture_directory(cwd, bundle);
    };
    let git_path = |name: &str| -> Result<PathBuf> {
        let path = git(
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
    if !git(&root, &["ls-files", "--unmerged"])?.is_empty() {
        bail!("{} has unresolved conflicts", root.display());
    }
    let staged = git(&root, &["ls-files", "--stage"])?;
    if staged.lines().any(|line| line.starts_with("160000 ")) {
        bail!(
            "{} has submodules, which bundles cannot carry",
            root.display()
        );
    }
    if !git(&root, &["ls-files", ":(attr:filter=lfs)"])?.is_empty() {
        bail!(
            "{} keeps files in Git LFS, which bundles cannot carry",
            root.display()
        );
    }
    let head = probe(
        &root,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )?;
    let branch = branch_of(&root)?;
    let mut remotes = Vec::new();
    for name in git(&root, &["remote"])?.lines() {
        let url = git(&root, &["remote", "get-url", name])?;
        remotes.push(Remote {
            name: name.to_owned(),
            url,
        });
    }
    let upstream = match &branch {
        Some(branch) => {
            let remote = probe(&root, &["config", &format!("branch.{branch}.remote")])?;
            let merge = probe(&root, &["config", &format!("branch.{branch}.merge")])?;
            remote.zip(merge)
        }
        None => None,
    };
    // A branch can track another local branch, whose commits the receiver only gets from the bundle
    let upstream_remote = upstream
        .as_ref()
        .filter(|(remote, _)| remotes.iter().any(|known| known.name == *remote));
    let tracking = match &upstream {
        Some(_) => probe(&root, &["rev-parse", "--symbolic-full-name", "@{upstream}"])?.zip(probe(
            &root,
            &["rev-parse", "--verify", "--quiet", "@{upstream}"],
        )?),
        None => None,
    };
    let base = match (upstream_remote, &head) {
        (Some((remote, _)), Some(_)) if !self_contained => {
            probe(&root, &["merge-base", "HEAD", "@{upstream}"])?.map(|commit| Base {
                remote: remote.clone(),
                commit,
            })
        }
        _ => None,
    };
    if base.is_none() && git(&root, &["rev-parse", "--is-shallow-repository"])? == "true" {
        bail!(
            "{} is a shallow clone without an upstream to fetch its history from",
            root.display()
        );
    }

    // New objects go to a scratch repository that borrows the existing ones, and the index is only ever read through copies
    let scratch = tempfile::tempdir()?;
    let store = scratch.path().join("store.git");
    git(
        scratch.path(),
        &["init", "--quiet", "--bare", path_str(&store)?],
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
        fs::copy(&index, &staged_index)?;
        fs::copy(&index, &full_index)?;
    }
    let snapshot = |index_file: &Path, args: &[&str]| -> Result<String> {
        let mut command = Command::new("git");
        command
            .current_dir(&root)
            .args(args)
            .env("GIT_INDEX_FILE", index_file)
            .env("GIT_OBJECT_DIRECTORY", store.join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &objects)
            .envs(IDENTITY);
        output(command)
    };
    let parents: Vec<&str> = head.iter().flat_map(|head| ["-p", head.as_str()]).collect();
    let staged_tree = snapshot(&staged_index, &["write-tree"])?;
    let listed = git(&root, &["ls-files", "-z"])?;
    let written = snapshot(
        &staged_index,
        &["ls-tree", "-r", "-z", "--name-only", &staged_tree],
    )?;
    let written: HashSet<&str> = written.split('\0').collect();
    let intent: Vec<String> = listed
        .split('\0')
        .filter(|path| !path.is_empty() && !written.contains(path))
        .map(String::from)
        .collect();
    let index_commit = snapshot(
        &staged_index,
        &[
            &["commit-tree", &staged_tree, "-m", "index"],
            parents.as_slice(),
        ]
        .concat(),
    )?;
    snapshot(&full_index, &["add", "--all"])?;
    let full_tree = snapshot(&full_index, &["write-tree"])?;
    let worktree_commit = snapshot(
        &full_index,
        &[
            &["commit-tree", &full_tree, "-m", "worktree"],
            parents.as_slice(),
            &["-p", &index_commit],
        ]
        .concat(),
    )?;

    let mut refs = vec![
        ("refs/baton/index", index_commit.as_str()),
        ("refs/baton/worktree", worktree_commit.as_str()),
    ];
    if let Some(head) = &head {
        refs.push(("refs/baton/head", head));
    }
    if let Some((_, commit)) = &tracking {
        refs.push(("refs/baton/upstream", commit));
    }
    for (name, commit) in &refs {
        git(&store, &["update-ref", name, commit])?;
    }
    let mut args = vec!["bundle", "create", "--quiet", path_str(bundle)?];
    args.extend(refs.iter().map(|(name, _)| *name));
    let exclude = base.as_ref().map(|base| format!("^{}", base.commit));
    args.extend(exclude.as_deref());
    git(&store, &args)?;
    Ok(Workspace {
        root: root.to_string_lossy().into_owned(),
        directories: BTreeMap::new(),
        plain: false,
        head,
        branch,
        base,
        remotes,
        upstream,
        tracking,
        intent,
        index: index_commit,
        worktree: worktree_commit,
    })
}

// Snapshots a directory outside any repository as one commit of every file that is not ignored
fn capture_directory(dir: &Path, bundle: &Path) -> Result<Workspace> {
    let scratch = tempfile::tempdir()?;
    let store = scratch.path().join("store.git");
    let index = scratch.path().join("index");
    git(
        scratch.path(),
        &["init", "--quiet", "--bare", path_str(&store)?],
    )?;
    detached(&store, dir, &index, &["add", "--all"])?;
    let staged = detached(&store, dir, &index, &["ls-files", "--stage"])?;
    if staged.lines().any(|line| line.starts_with("160000 ")) {
        bail!(
            "{} holds git repositories, which bundles cannot carry",
            dir.display()
        );
    }
    let tree = detached(&store, dir, &index, &["write-tree"])?;
    let commit = detached(
        &store,
        dir,
        &index,
        &["commit-tree", &tree, "-m", "worktree"],
    )?;
    git(&store, &["update-ref", "refs/baton/worktree", &commit])?;
    git(
        &store,
        &[
            "bundle",
            "create",
            "--quiet",
            path_str(bundle)?,
            "refs/baton/worktree",
        ],
    )?;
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
        index: commit.clone(),
        worktree: commit,
    })
}

// The repository root holding `cwd` and where `cwd` lies inside it, or `cwd` itself outside any repository
pub(crate) fn locate(cwd: &Path) -> Result<(PathBuf, String)> {
    if !cwd.is_dir() {
        bail!("{} no longer exists", cwd.display());
    }
    let Some(root) = probe(cwd, &["rev-parse", "--show-toplevel"])? else {
        return Ok((cwd.to_path_buf(), String::new()));
    };
    let prefix = git(cwd, &["rev-parse", "--show-prefix"])?;
    Ok((PathBuf::from(root), prefix.trim_end_matches('/').to_owned()))
}

// Rebuilds the repository next to `target` and checks it against the snapshot; `place` moves it there once everything else succeeded
pub(crate) fn restore(workspace: &Workspace, bundle: &Path, target: &Path) -> Result<TempDir> {
    let parent = target
        .parent()
        .with_context(|| format!("{} has no parent directory", target.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let staging = tempfile::Builder::new()
        .prefix(".baton-")
        .tempdir_in(parent)?;
    let dir = staging.path();
    check(workspace, dir)?;
    if workspace.plain {
        restore_directory(workspace, bundle, dir)?;
        return Ok(staging);
    }
    match &workspace.base {
        Some(base) => {
            let url = &workspace
                .remotes
                .iter()
                .find(|remote| remote.name == base.remote)
                .with_context(|| format!("the bundle lacks the url of remote {}", base.remote))?
                .url;
            git(
                parent,
                &[
                    "clone",
                    "--quiet",
                    "--no-checkout",
                    "--origin",
                    &base.remote,
                    "--",
                    url,
                    path_str(dir)?,
                ],
            )?;
            if probe(
                dir,
                &["cat-file", "-e", &format!("{}^{{commit}}", base.commit)],
            )?
            .is_none()
            {
                bail!(
                    "{url} no longer has commit {}, ask for a bundle packed with --self-contained",
                    base.commit
                );
            }
        }
        None => {
            git(dir, &["init", "--quiet"])?;
        }
    }
    git(
        dir,
        &[
            "fetch",
            "--quiet",
            path_str(bundle)?,
            "refs/baton/*:refs/baton/*",
        ],
    )?;
    match (&workspace.branch, &workspace.head) {
        (Some(branch), head) => {
            let full = format!("refs/heads/{branch}");
            if let Some(head) = head {
                git(dir, &["update-ref", &full, head])?;
            }
            git(dir, &["symbolic-ref", "HEAD", &full])?;
        }
        (None, Some(head)) => {
            git(dir, &["update-ref", "--no-deref", "HEAD", head])?;
        }
        (None, None) => bail!("the bundle has neither a branch nor a commit for HEAD"),
    }
    git(dir, &["read-tree", "--reset", "-u", &workspace.worktree])?;
    git(dir, &["read-tree", &workspace.index])?;
    if !workspace.intent.is_empty() {
        let mut args = vec![
            "--literal-pathspecs",
            "add",
            "--intent-to-add",
            "--force",
            "--",
        ];
        args.extend(workspace.intent.iter().map(String::as_str));
        git(dir, &args)?;
    }
    for remote in &workspace.remotes {
        let known = probe(dir, &["remote", "get-url", &remote.name])?.is_some();
        let verb = if known { "set-url" } else { "add" };
        git(dir, &["remote", verb, "--", &remote.name, &remote.url])?;
    }
    if let (Some(branch), Some((remote, merge))) = (&workspace.branch, &workspace.upstream) {
        git(dir, &["config", &format!("branch.{branch}.remote"), remote])?;
        git(dir, &["config", &format!("branch.{branch}.merge"), merge])?;
    }
    if let Some((tracking, commit)) = &workspace.tracking
        && probe(dir, &["rev-parse", "--verify", "--quiet", tracking])?.is_none()
    {
        git(dir, &["update-ref", tracking, commit])?;
    }
    for name in [
        "refs/baton/head",
        "refs/baton/index",
        "refs/baton/worktree",
        "refs/baton/upstream",
    ] {
        if probe(dir, &["rev-parse", "--verify", "--quiet", name])?.is_some() {
            git(dir, &["update-ref", "-d", name])?;
        }
    }
    verify(workspace, dir)?;
    Ok(staging)
}

// Writes the files of a directory snapshot through a scratch repository that is gone afterwards
fn restore_directory(workspace: &Workspace, bundle: &Path, dir: &Path) -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let store = scratch.path().join("store.git");
    git(
        scratch.path(),
        &["init", "--quiet", "--bare", path_str(&store)?],
    )?;
    git(
        &store,
        &[
            "fetch",
            "--quiet",
            path_str(bundle)?,
            "refs/baton/*:refs/baton/*",
        ],
    )?;
    let index = scratch.path().join("index");
    detached(
        &store,
        dir,
        &index,
        &["read-tree", "--reset", "-u", &workspace.worktree],
    )?;
    // Only files of the snapshot were written, so adding everything to its tree, ignored or not, gives it back; starting from the tree keeps the modes and symbolic links a platform cannot represent
    let check = scratch.path().join("check");
    detached(&store, dir, &check, &["read-tree", &workspace.worktree])?;
    detached(&store, dir, &check, &["add", "--all", "--force"])?;
    let tree = detached(&store, dir, &check, &["write-tree"])?;
    if tree
        != git(
            &store,
            &["rev-parse", &format!("{}^{{tree}}", workspace.worktree)],
        )?
    {
        bail!("the restored workspace differs from the snapshot");
    }
    Ok(())
}

pub(crate) fn place(mut staging: TempDir, target: &Path) -> Result<()> {
    fs::rename(staging.path(), target)
        .with_context(|| format!("moving the workspace to {}", target.display()))?;
    staging.disable_cleanup(true);
    Ok(())
}

// The restored HEAD, index and files must be exactly the snapshot's
fn verify(workspace: &Workspace, dir: &Path) -> Result<()> {
    let head = probe(dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    let branch = branch_of(dir)?;
    let index_tree = git(dir, &["write-tree"])?;
    // Only files of the snapshot were written, so adding everything to its tree, ignored or not, gives it back; starting from the tree keeps the modes and symbolic links a platform cannot represent
    let copy = dir.join(".git/baton-verify-index");
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(["read-tree", &workspace.worktree])
        .env("GIT_INDEX_FILE", &copy);
    output(command)?;
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(["add", "--all", "--force"])
        .env("GIT_INDEX_FILE", &copy);
    output(command)?;
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .arg("write-tree")
        .env("GIT_INDEX_FILE", &copy);
    let full_tree = output(command)?;
    fs::remove_file(&copy)?;
    let tree = |commit: &str| git(dir, &["rev-parse", &format!("{commit}^{{tree}}")]);
    if head != workspace.head
        || branch != workspace.branch
        || index_tree != tree(&workspace.index)?
        || full_tree != tree(&workspace.worktree)?
    {
        bail!("the restored workspace differs from the snapshot");
    }
    Ok(())
}

// Values from a bundle reach git as arguments, so each has to be what it claims to be, and never an option
fn check(workspace: &Workspace, dir: &Path) -> Result<()> {
    let commits = [
        Some(&workspace.index),
        Some(&workspace.worktree),
        workspace.head.as_ref(),
        workspace.base.as_ref().map(|base| &base.commit),
        workspace.tracking.as_ref().map(|(_, commit)| commit),
    ];
    for commit in commits.into_iter().flatten() {
        let hex = commit.bytes().all(|byte| byte.is_ascii_hexdigit());
        if !hex || !matches!(commit.len(), 40 | 64) {
            bail!("`{commit}` is not a commit id");
        }
    }
    let mut refs: Vec<String> = Vec::new();
    refs.extend(
        workspace
            .branch
            .iter()
            .map(|branch| format!("refs/heads/{branch}")),
    );
    refs.extend(workspace.tracking.iter().map(|(name, _)| name.clone()));
    if let Some((_, merge)) = &workspace.upstream {
        refs.push(merge.clone());
    }
    for name in refs {
        if !name.starts_with("refs/") || probe(dir, &["check-ref-format", &name])?.is_none() {
            bail!("`{name}` is not a ref name");
        }
    }
    match (&workspace.tracking, &workspace.upstream) {
        (Some((tracking, _)), Some((remote, _))) => {
            let prefix = if remote == "." {
                "refs/heads/"
            } else {
                "refs/remotes/"
            };
            if !tracking.starts_with(prefix) {
                bail!("`{tracking}` is not the ref of the upstream");
            }
        }
        (Some((tracking, _)), None) => bail!("`{tracking}` tracks no upstream"),
        _ => {}
    }
    Ok(())
}

// The branch HEAD is on, by its full name so that a tag of the same name cannot shorten it differently
fn branch_of(dir: &Path) -> Result<Option<String>> {
    let full = probe(dir, &["symbolic-ref", "--quiet", "HEAD"])?;
    Ok(full.and_then(|full| full.strip_prefix("refs/heads/").map(String::from)))
}

// Runs git on `dir` as the work tree of the repository `store`, which lives elsewhere
fn detached(store: &Path, dir: &Path, index: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(args)
        .env("GIT_DIR", store)
        .env("GIT_WORK_TREE", dir)
        .env("GIT_INDEX_FILE", index)
        .envs(IDENTITY);
    output(command)
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command.current_dir(dir).args(args);
    output(command)
}

// Like `git`, but a failing command gives None instead of an error
fn probe(dir: &Path, args: &[&str]) -> Result<Option<String>> {
    let result = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .context("running git, is it installed?")?;
    if !result.status.success() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&result.stdout).trim().to_owned(),
    ))
}

fn output(mut command: Command) -> Result<String> {
    let result = command.output().context("running git, is it installed?")?;
    if !result.status.success() {
        let args: Vec<&OsStr> = command.get_args().collect();
        bail!(
            "git {} failed: {}",
            args.join(OsStr::new(" ")).to_string_lossy(),
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("{} is not valid UTF-8", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Workspace {
        Workspace {
            root: "/work".into(),
            directories: BTreeMap::new(),
            plain: false,
            head: Some("a".repeat(40)),
            branch: Some("main".into()),
            base: None,
            remotes: vec![Remote {
                name: "origin".into(),
                url: "https://example.com/project.git".into(),
            }],
            upstream: Some(("origin".into(), "refs/heads/main".into())),
            tracking: Some(("refs/remotes/origin/main".into(), "b".repeat(40))),
            intent: Vec::new(),
            index: "c".repeat(40),
            worktree: "d".repeat(64),
        }
    }

    #[test]
    fn values_git_would_read_as_options_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check(&snapshot(), dir.path()).is_ok());
        let mut index = snapshot();
        index.index = "--index-output=/tmp/elsewhere".into();
        let mut merge = snapshot();
        merge.upstream = Some(("origin".into(), "--global".into()));
        let mut untracked = snapshot();
        untracked.upstream = None;
        let mut tracking = snapshot();
        tracking.tracking = Some(("refs/heads/main".into(), "b".repeat(40)));
        let mut branch = snapshot();
        branch.branch = Some("a..b".into());
        for workspace in [index, merge, untracked, tracking, branch] {
            assert!(check(&workspace, dir.path()).is_err());
        }
    }
}
