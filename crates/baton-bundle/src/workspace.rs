use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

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
    // Submodules that were checked out, each restored from its own remote at the commit of the worktree snapshot
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    submodules: Vec<String>,
    // Whether files are kept in Git LFS, which the receiver then needs
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    lfs: bool,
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

// A snapshot taken on top of the bundle it is incremental to, whose git bundle the receiver fetches first
pub(crate) struct Earlier<'a> {
    pub(crate) bundle: &'a Path,
    pub(crate) workspace: &'a Workspace,
}

// Where `restore` put a workspace until `place` moves it to its target, removing it again when dropped before that
pub(crate) enum Staged {
    Clone(TempDir),
    Worktree(Worktree),
}

pub(crate) struct Worktree {
    repository: PathBuf,
    path: PathBuf,
    // The branch the worktree is on, and whether restoring created it
    branch: Option<(String, bool)>,
    // Where the refs fetched from the bundles went
    namespace: String,
    // The submodule settings of the clone before restoring, which submodules of the worktree add to
    submodule_settings: HashSet<String>,
    // The administrative directory of the worktree once `git worktree add` made it
    admin: Option<PathBuf>,
    placed: bool,
}

impl Drop for Worktree {
    fn drop(&mut self) {
        let _ = forget_refs(&self.repository, &format!("{}/", self.namespace));
        if self.placed {
            return;
        }
        // Git refuses to remove a worktree with submodules, so then the directory and the records of this worktree go by hand, and only those
        if let Some(admin) = &self.admin {
            let removed = path_str(&self.path).is_ok_and(|path| {
                probe(
                    &self.repository,
                    &["worktree", "remove", "--force", "--", path],
                )
                .is_ok_and(|removed| removed.is_some())
            });
            if !removed {
                let _ = fs::remove_dir_all(&self.path);
                let _ = fs::remove_dir_all(admin);
            }
        }
        if let Some((branch, true)) = &self.branch {
            let _ = probe(
                &self.repository,
                &["update-ref", "-d", &format!("refs/heads/{branch}")],
            );
            let _ = probe(
                &self.repository,
                &["config", "--remove-section", &format!("branch.{branch}")],
            );
        }
        if let Ok(settings) = submodule_settings(&self.repository) {
            for name in settings.difference(&self.submodule_settings) {
                let _ = probe(&self.repository, &["config", "--unset-all", name]);
            }
        }
    }
}

impl Workspace {
    // The commits a snapshot consists of, which an incremental snapshot leaves out
    fn commits(&self) -> Vec<&str> {
        let mut commits = vec![self.index.as_str(), self.worktree.as_str()];
        commits.extend(self.head.as_deref());
        commits.extend(self.tracking.as_ref().map(|(_, commit)| commit.as_str()));
        commits
    }
}

// Snapshots the repository holding `cwd` into a git bundle at `bundle`, writing nothing to the repository but the empty temporary directory Git LFS makes for any git command, and returns it with the Git LFS objects the receiver may not find on any server, some of which Git LFS keeps in `lfs_storage` while cleaning
pub(crate) fn capture(
    cwd: &Path,
    self_contained: bool,
    earlier: Option<&Earlier>,
    bundle: &Path,
    lfs_storage: &Path,
) -> Result<(Workspace, Vec<PathBuf>)> {
    let Some(root) = probe(cwd, &["rev-parse", "--show-toplevel"])?.map(PathBuf::from) else {
        let workspace = capture_directory(cwd, earlier, bundle)?;
        return Ok((workspace, Vec::new()));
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
    // Git LFS keeps what it cleans in `lfs_storage`, for the status check below as much as for the snapshot
    let lfs_option = format!("lfs.storage={}", lfs_storage.display());
    // A submodule travels as its commit, so changes inside it would be lost; changed entries carry its state as their third field, like `S.M.`
    let status = git(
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
        let entry = line.starts_with("1 ") || line.starts_with("2 ");
        if entry && state.first() == Some(&b'S') && (state[2] == b'M' || state[3] == b'U') {
            bail!(
                "{} has uncommitted changes in a submodule, which bundles cannot carry",
                root.display()
            );
        }
    }
    let staged = git(&root, &["ls-files", "--stage", "-z"])?;
    let submodules: Vec<String> = staged
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("160000 "))
        .filter_map(|entry| entry.split_once('\t'))
        .map(|(_, path)| path.to_owned())
        .filter(|path| root.join(path).join(".git").exists())
        .collect();
    // The receiver clones each submodule from the url in .gitmodules and checks out its commit there
    let declared = probe(
        &root,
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
    for path in &submodules {
        if !declared.contains(path.as_str()) {
            bail!(
                "submodule {path} of {} has no entry in .gitmodules",
                root.display()
            );
        }
        let submodule = root.join(path);
        let commit = git(&submodule, &["rev-parse", "HEAD"])?;
        if git(&submodule, &["branch", "--remotes", "--contains", &commit])?.is_empty() {
            bail!("commit {commit} of submodule {path} is on none of its remotes, push it first");
        }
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

    // New objects go to a scratch repository that borrows the existing ones, Git LFS keeps what it cleans there too, and the index is only ever read through copies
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
    let snapshot_command = |index_file: &Path| -> Command {
        let mut command = Command::new("git");
        command
            .current_dir(&root)
            .args(["-c", &lfs_option])
            .env("GIT_INDEX_FILE", index_file)
            .env("GIT_OBJECT_DIRECTORY", store.join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &objects)
            .envs(IDENTITY);
        command
    };
    let snapshot = |index_file: &Path, args: &[&str]| -> Result<String> {
        let mut command = snapshot_command(index_file);
        command.args(args);
        output(command)
    };
    let index_message = format!("index {}", stamp());
    let worktree_message = format!("worktree {}", stamp());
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
            &["commit-tree", &staged_tree, "-m", &index_message],
            parents.as_slice(),
        ]
        .concat(),
    )?;
    snapshot(&full_index, &["add", "--all"])?;
    let full_tree = snapshot(&full_index, &["write-tree"])?;
    let worktree_commit = snapshot(
        &full_index,
        &[
            &["commit-tree", &full_tree, "-m", &worktree_message],
            parents.as_slice(),
            &["-p", &index_commit],
        ]
        .concat(),
    )?;

    let lfs_paths = snapshot(&full_index, &["ls-files", "-z", ":(attr:filter=lfs)"])?;
    let lfs = lfs_paths.split('\0').any(|path| !path.is_empty());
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
    let mut excluded: Vec<String> = base
        .iter()
        .map(|base| format!("^{}", base.commit))
        .collect();
    excluded.extend(leave_out(&store, earlier)?);
    args.extend(excluded.iter().map(String::as_str));
    git(&store, &args)?;

    // Git LFS objects of the commits the bundle carries may exist nowhere else, so those found here go along
    let mut listing = vec!["rev-list", "--objects", "--no-object-names"];
    listing.extend(refs.iter().map(|(_, commit)| *commit));
    listing.extend(excluded.iter().map(String::as_str));
    let carried = snapshot(&full_index, &listing)?;
    let carried: Vec<&str> = carried.lines().collect();
    let common = git(
        &root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let storages = [
        lfs_storage.join("objects"),
        PathBuf::from(common).join("lfs/objects"),
    ];
    let mut lfs_objects = Vec::new();
    let found = pointers(&|| snapshot_command(&full_index), &carried)?;
    let oids: BTreeSet<&str> = found
        .values()
        .filter_map(|pointer| oid_of(pointer))
        .collect();
    for oid in oids {
        let relative = Path::new(&oid[..2]).join(&oid[2..4]).join(oid);
        if let Some(object) = storages
            .iter()
            .map(|storage| storage.join(&relative))
            .find(|object| object.is_file())
        {
            lfs_objects.push(object);
        }
    }
    let workspace = Workspace {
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
        submodules,
        lfs,
        index: index_commit,
        worktree: worktree_commit,
    };
    Ok((workspace, lfs_objects))
}

// Snapshots a directory outside any repository as one commit of every file that is not ignored
fn capture_directory(dir: &Path, earlier: Option<&Earlier>, bundle: &Path) -> Result<Workspace> {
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
        &["commit-tree", &tree, "-m", &format!("worktree {}", stamp())],
    )?;
    git(&store, &["update-ref", "refs/baton/worktree", &commit])?;
    let mut args = vec![
        "bundle",
        "create",
        "--quiet",
        path_str(bundle)?,
        "refs/baton/worktree",
    ];
    let excluded = leave_out(&store, earlier)?;
    args.extend(excluded.iter().map(String::as_str));
    git(&store, &args)?;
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

// Fetches the snapshot an incremental one builds on into `store`, and names its commits for the bundle to leave out
fn leave_out(store: &Path, earlier: Option<&Earlier>) -> Result<Vec<String>> {
    let Some(earlier) = earlier else {
        return Ok(Vec::new());
    };
    fetch(store, earlier.bundle, "refs/baton/earlier")?;
    Ok(earlier
        .workspace
        .commits()
        .into_iter()
        .map(|commit| format!("^{commit}"))
        .collect())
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

// Rebuilds the repository next to `target`, as a new clone or as a worktree of `worktree_of`, and checks it against the snapshot; `place` moves it there once everything else succeeded
pub(crate) fn restore(
    workspace: &Workspace,
    bundle: &Path,
    earlier: Option<&Path>,
    lfs_objects: &[(String, Vec<u8>)],
    target: &Path,
    worktree_of: Option<&Path>,
) -> Result<Staged> {
    let parent = target
        .parent()
        .with_context(|| format!("{} has no parent directory", target.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    check(workspace, parent)?;
    if workspace.lfs && probe(parent, &["lfs", "version"])?.is_none() {
        bail!("the workspace keeps files in Git LFS, install git-lfs to restore it");
    }
    // Git cannot move a worktree with submodules, so a worktree goes straight to its target and the guard removes it again on failure
    if let Some(repository) = worktree_of {
        let worktree =
            restore_worktree(workspace, bundle, earlier, lfs_objects, repository, target)?;
        return Ok(Staged::Worktree(worktree));
    }
    let staging = tempfile::Builder::new()
        .prefix(".baton-")
        .tempdir_in(parent)?;
    let dir = staging.path();
    if workspace.plain {
        restore_directory(workspace, bundle, earlier, dir)?;
        return Ok(Staged::Clone(staging));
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
    if let Some(earlier) = earlier {
        fetch(dir, earlier, "refs/baton/earlier")?;
    }
    fetch(dir, bundle, "refs/baton/current")?;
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
    // Git LFS finds the server of its objects through the remotes, so they come before the files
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
    fill(workspace, lfs_objects, dir, true)?;
    forget_refs(dir, "refs/baton/")?;
    verify(workspace, dir, workspace.branch.as_deref())?;
    Ok(Staged::Clone(staging))
}

// Adds the workspace to an existing clone as a new worktree at `path`, on the sender's branch unless the clone already has it elsewhere, then on `baton/<branch>`
fn restore_worktree(
    workspace: &Workspace,
    bundle: &Path,
    earlier: Option<&Path>,
    lfs_objects: &[(String, Vec<u8>)],
    repository: &Path,
    path: &Path,
) -> Result<Worktree> {
    if workspace.plain {
        bail!("a directory outside any repository cannot become a worktree");
    }
    let head = workspace
        .head
        .as_deref()
        .context("a branch without commits cannot become a worktree")?;
    let repository = PathBuf::from(git(repository, &["rev-parse", "--show-toplevel"])?);
    // Hooks of the clone are its own business, so Git LFS has to be set up there already rather than installed by restoring
    if workspace.lfs && probe(&repository, &["config", "filter.lfs.process"])?.is_none() {
        bail!(
            "{} has Git LFS unconfigured, run `git lfs install` first",
            repository.display()
        );
    }
    if let Some(base) = &workspace.base
        && probe(
            &repository,
            &["cat-file", "-e", &format!("{}^{{commit}}", base.commit)],
        )?
        .is_none()
    {
        bail!(
            "{} lacks commit {} of the upstream, fetch it there first",
            repository.display(),
            base.commit
        );
    }
    let branch = match &workspace.branch {
        Some(branch) => {
            let free = |name: &str| -> Result<bool> {
                let full = format!("refs/heads/{name}");
                Ok(probe(&repository, &["rev-parse", "--verify", "--quiet", &full])?.is_none())
            };
            let renamed = format!("baton/{branch}");
            if free(branch)? {
                Some(branch.clone())
            } else if free(&renamed)? {
                Some(renamed)
            } else {
                bail!(
                    "{} already has branches {branch} and {renamed}, restore into a new clone instead",
                    repository.display()
                );
            }
        }
        None => None,
    };
    // The clone keeps its own refs; what the bundles bring goes to a namespace of this restore alone
    let namespace = format!("refs/baton-restore/{}-{}", std::process::id(), stamp());
    let mut worktree = Worktree {
        repository: repository.clone(),
        path: path.to_path_buf(),
        branch: branch.clone().map(|branch| (branch, false)),
        namespace: namespace.clone(),
        submodule_settings: submodule_settings(&repository)?,
        admin: None,
        placed: false,
    };
    if let Some(earlier) = earlier {
        fetch(&repository, earlier, &format!("{namespace}/earlier"))?;
    }
    fetch(&repository, bundle, &format!("{namespace}/current"))?;
    let path_text = path_str(path)?;
    let mut args = vec!["worktree", "add", "--quiet", "--no-checkout"];
    match &branch {
        Some(branch) => args.extend(["-b", branch.as_str()]),
        None => args.push("--detach"),
    }
    args.extend(["--", path_text, head]);
    git(&repository, &args)?;
    worktree.admin = Some(PathBuf::from(git(
        path,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )?));
    if let Some((_, created)) = &mut worktree.branch {
        *created = true;
    }
    // The upstream applies to a branch made here when the clone knows its remote
    if let (Some(branch), Some((remote, merge))) = (&branch, &workspace.upstream)
        && (remote == "." || probe(&repository, &["remote", "get-url", remote])?.is_some())
    {
        git(
            path,
            &["config", &format!("branch.{branch}.remote"), remote],
        )?;
        git(path, &["config", &format!("branch.{branch}.merge"), merge])?;
    }
    fill(workspace, lfs_objects, path, false)?;
    forget_refs(&repository, &format!("{namespace}/"))?;
    verify(workspace, path, branch.as_deref())?;
    Ok(worktree)
}

// Writes the index and files of the snapshot into the checked out repository at `dir`, with Git LFS content and submodules; `install_lfs` sets Git LFS up in a repository restoring created
fn fill(
    workspace: &Workspace,
    lfs_objects: &[(String, Vec<u8>)],
    dir: &Path,
    install_lfs: bool,
) -> Result<()> {
    let common = PathBuf::from(git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    for (oid, bytes) in lfs_objects {
        let object = common
            .join("lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(oid);
        if !object.exists() {
            fs::create_dir_all(object.parent().expect("objects lie in directories"))?;
            fs::write(&object, bytes)?;
        }
    }
    if workspace.lfs && install_lfs && probe(dir, &["config", "filter.lfs.process"])?.is_none() {
        git(dir, &["lfs", "install", "--local"])?;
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
    for path in &workspace.submodules {
        let entry = git(dir, &["ls-tree", &workspace.worktree, "--", path])?;
        let Some(commit) = entry
            .strip_prefix("160000 commit ")
            .and_then(|rest| rest.split_once('\t'))
            .filter(|(_, listed)| listed == path)
            .map(|(commit, _)| commit)
        else {
            bail!("`{path}` is not a submodule of the snapshot");
        };
        git(
            dir,
            &[
                "submodule",
                "update",
                "--init",
                "--recursive",
                "--quiet",
                "--",
                path,
            ],
        )?;
        let submodule = dir.join(path);
        if git(&submodule, &["rev-parse", "HEAD"])? != commit {
            git(&submodule, &["checkout", "--quiet", "--detach", commit])?;
            git(
                &submodule,
                &["submodule", "update", "--init", "--recursive", "--quiet"],
            )?;
        }
    }
    // A file Git LFS could not fill stays a pointer, which cleans back to itself and would pass verification
    if workspace.lfs {
        let listed = git(dir, &["ls-tree", "-r", "-z", &workspace.worktree])?;
        let mut blobs = Vec::new();
        for entry in listed.split('\0') {
            if let Some((meta, path)) = entry.split_once('\t')
                && let [_, "blob", blob] = meta.split(' ').collect::<Vec<&str>>().as_slice()
            {
                blobs.push((*blob, path));
            }
        }
        let names: Vec<&str> = blobs.iter().map(|(blob, _)| *blob).collect();
        let found = pointers(
            &|| {
                let mut command = Command::new("git");
                command.current_dir(dir);
                command
            },
            &names,
        )?;
        let unfilled: Vec<&str> = blobs
            .iter()
            .filter(|(blob, path)| {
                found.get(*blob).is_some_and(|pointer| {
                    fs::read(dir.join(path)).is_ok_and(|file| file == *pointer)
                })
            })
            .map(|(_, path)| *path)
            .collect();
        // Only files Git LFS manages count, since any other file may hold such text on purpose
        if !unfilled.is_empty() {
            let mut attributes = Command::new("git");
            attributes
                .current_dir(dir)
                .args(["check-attr", "-z", "--stdin", "filter"]);
            let paths: Vec<u8> = unfilled
                .iter()
                .flat_map(|path| path.bytes().chain([0]))
                .collect();
            let listed = feed(attributes, &paths)?;
            let fields: Vec<&[u8]> = listed.split(|&byte| byte == 0).collect();
            for entry in fields.chunks(3) {
                if let [path, _, b"lfs"] = entry {
                    bail!(
                        "Git LFS left {} as a pointer instead of its content",
                        String::from_utf8_lossy(path)
                    );
                }
            }
        }
    }
    Ok(())
}

// Writes the files of a directory snapshot through a scratch repository that is gone afterwards
fn restore_directory(
    workspace: &Workspace,
    bundle: &Path,
    earlier: Option<&Path>,
    dir: &Path,
) -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let store = scratch.path().join("store.git");
    git(
        scratch.path(),
        &["init", "--quiet", "--bare", path_str(&store)?],
    )?;
    if let Some(earlier) = earlier {
        fetch(&store, earlier, "refs/baton/earlier")?;
    }
    fetch(&store, bundle, "refs/baton/current")?;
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

pub(crate) fn place(staged: Staged, target: &Path) -> Result<()> {
    match staged {
        Staged::Clone(mut staging) => {
            fs::rename(staging.path(), target)
                .with_context(|| format!("moving the workspace to {}", target.display()))?;
            staging.disable_cleanup(true);
        }
        Staged::Worktree(mut worktree) => {
            worktree.placed = true;
        }
    }
    Ok(())
}

// The branch a worktree had to take because the clone already had the packed one
pub(crate) fn renamed_branch(staged: &Staged, workspace: &Workspace) -> Option<String> {
    let Staged::Worktree(worktree) = staged else {
        return None;
    };
    let (branch, _) = worktree.branch.as_ref()?;
    (Some(branch) != workspace.branch.as_ref()).then(|| branch.clone())
}

// The restored HEAD, index and files must be exactly the snapshot's, on `branch`
fn verify(workspace: &Workspace, dir: &Path, branch: Option<&str>) -> Result<()> {
    let head = probe(dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    let index_tree = git(dir, &["write-tree"])?;
    // Only files of the snapshot were written, so adding everything to its tree, ignored or not, gives it back; starting from the tree keeps the modes and symbolic links a platform cannot represent
    let copy = PathBuf::from(git(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "baton-verify-index",
        ],
    )?);
    let with_copy = |args: &[&str]| -> Result<String> {
        let mut command = Command::new("git");
        command
            .current_dir(dir)
            .args(args)
            .env("GIT_INDEX_FILE", &copy);
        output(command)
    };
    with_copy(&["read-tree", &workspace.worktree])?;
    with_copy(&["add", "--all", "--force"])?;
    let full_tree = with_copy(&["write-tree"])?;
    fs::remove_file(&copy)?;
    let tree = |commit: &str| git(dir, &["rev-parse", &format!("{commit}^{{tree}}")]);
    if head != workspace.head
        || branch_of(dir)?.as_deref() != branch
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
    if let Some(branch) = &workspace.branch
        && branch.starts_with('-')
    {
        bail!("`{branch}` is not a branch name");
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

// Fetches every ref of the git bundle at `bundle` into the `namespace` refs of the repository at `dir`, leaving its FETCH_HEAD alone
fn fetch(dir: &Path, bundle: &Path, namespace: &str) -> Result<()> {
    let refspec = format!("refs/baton/*:{namespace}/*");
    git(
        dir,
        &[
            "fetch",
            "--quiet",
            "--no-write-fetch-head",
            path_str(bundle)?,
            &refspec,
        ],
    )?;
    Ok(())
}

// The blobs among `objects` that are Git LFS pointers, with their text, read through git commands that `git` makes
fn pointers(git: &dyn Fn() -> Command, objects: &[&str]) -> Result<HashMap<String, Vec<u8>>> {
    let mut found = HashMap::new();
    if objects.is_empty() {
        return Ok(found);
    }
    let mut check = git();
    check.args([
        "cat-file",
        "--batch-check=%(objectname) %(objecttype) %(objectsize)",
    ]);
    let listed = feed(check, format!("{}\n", objects.join("\n")).as_bytes())?;
    // Pointers are small text files, so larger blobs need no reading
    let listed = String::from_utf8_lossy(&listed);
    let small: Vec<&str> = listed
        .lines()
        .filter_map(
            |line| match line.split(' ').collect::<Vec<&str>>().as_slice() {
                [name, "blob", size] if size.parse::<u64>().is_ok_and(|size| size < 1024) => {
                    Some(*name)
                }
                _ => None,
            },
        )
        .collect();
    if small.is_empty() {
        return Ok(found);
    }
    let mut batch = git();
    batch.args(["cat-file", "--batch"]);
    let contents = feed(batch, format!("{}\n", small.join("\n")).as_bytes())?;
    let mut rest = contents.as_slice();
    while let Some(end) = rest.iter().position(|&byte| byte == b'\n') {
        let header = String::from_utf8_lossy(&rest[..end]).into_owned();
        let fields: Vec<&str> = header.split(' ').collect();
        let [name, _, size] = fields.as_slice() else {
            break;
        };
        let size: usize = size.parse()?;
        let body = &rest[end + 1..end + 1 + size];
        if body.starts_with(b"version https://git-lfs.github.com/spec/") {
            found.insert((*name).to_owned(), body.to_vec());
        }
        rest = &rest[(end + 2 + size).min(rest.len())..];
    }
    Ok(found)
}

// The object a Git LFS pointer names, when it is a SHA-256
fn oid_of(pointer: &[u8]) -> Option<&str> {
    std::str::from_utf8(pointer)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("oid sha256:"))
        .filter(|oid| oid.len() == 64 && oid.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

// Runs `command` with `input` on its standard input, which a thread writes so that a full output pipe cannot stall it
fn feed(mut command: Command, input: &[u8]) -> Result<Vec<u8>> {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git, is it installed?")?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let result = child.wait_with_output()?;
    writer.join().expect("writing to git does not panic")?;
    if !result.status.success() {
        bail!(
            "git failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(result.stdout)
}

// The submodule settings of the repository at `dir`, by name
fn submodule_settings(dir: &Path) -> Result<HashSet<String>> {
    let names = probe(
        dir,
        &["config", "--name-only", "--get-regexp", r"^submodule\."],
    )?;
    Ok(names
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect())
}

// Nanoseconds since the Unix epoch, which keep snapshot commits of equal content apart
fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos())
}

// Removes the refs fetched from bundles under `prefix`, leaving their objects to the next garbage collection
fn forget_refs(dir: &Path, prefix: &str) -> Result<()> {
    let refs = git(dir, &["for-each-ref", "--format=%(refname)", prefix])?;
    for name in refs.lines() {
        git(dir, &["update-ref", "-d", name])?;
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
            submodules: Vec::new(),
            lfs: false,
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
        let mut dashed = snapshot();
        dashed.branch = Some("-b".into());
        for workspace in [index, merge, untracked, tracking, branch, dashed] {
            assert!(check(&workspace, dir.path()).is_err());
        }
    }
}
