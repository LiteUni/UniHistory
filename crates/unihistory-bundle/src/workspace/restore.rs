use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fs, process};

use anyhow::{Context, Result, bail};

use crate::digest;
use crate::workspace::{Staged, Workspace, Worktree, git, lfs, submodule_settings, validate};

/// Rebuilds `workspace` beside `target` (or as a worktree at `target`) and verifies it matches the snapshot.
pub(crate) fn restore(
    workspace: &Workspace,
    bundle: &Path,
    earlier: Option<&Path>,
    lfs_objects: &BTreeMap<String, PathBuf>,
    target: &Path,
    worktree_of: Option<&Path>,
) -> Result<Staged> {
    let parent = target
        .parent()
        .with_context(|| format!("{} has no parent directory", target.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    validate(workspace, parent)?;
    if workspace.lfs && git::probe(parent, &["lfs", "version"])?.is_none() {
        bail!("the workspace keeps files in Git LFS, install git-lfs to restore it");
    }

    // Git cannot move a worktree that has submodules, so place it directly and roll back on drop.
    if let Some(repository) = worktree_of {
        let worktree =
            restore_worktree(workspace, bundle, earlier, lfs_objects, repository, target)?;
        return Ok(Staged::Worktree(worktree));
    }

    let staging = digest::private_tempdir_in(parent, ".unihistory-")?;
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
            git::run(
                parent,
                &[
                    "clone",
                    "--quiet",
                    "--no-checkout",
                    "--origin",
                    &base.remote,
                    "--",
                    url,
                    git::path_str(dir)?,
                ],
            )?;
            if git::probe(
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
            git::run(dir, &["init", "--quiet"])?;
        }
    }
    if let Some(earlier) = earlier {
        git::fetch(dir, earlier, "refs/unihistory/earlier")?;
    }
    git::fetch(dir, bundle, "refs/unihistory/current")?;

    match (&workspace.branch, &workspace.head) {
        (Some(branch), head) => {
            let full = format!("refs/heads/{branch}");
            if let Some(head) = head {
                git::run(dir, &["update-ref", &full, head])?;
            }
            git::run(dir, &["symbolic-ref", "HEAD", &full])?;
        }
        (None, Some(head)) => {
            git::run(dir, &["update-ref", "--no-deref", "HEAD", head])?;
        }
        (None, None) => bail!("the bundle has neither a branch nor a commit for HEAD"),
    }

    // Configure remotes before checkout so Git LFS knows where to fetch objects.
    for remote in &workspace.remotes {
        let known = git::probe(dir, &["remote", "get-url", &remote.name])?.is_some();
        let verb = if known { "set-url" } else { "add" };
        git::run(dir, &["remote", verb, "--", &remote.name, &remote.url])?;
    }
    if let (Some(branch), Some((remote, merge))) = (&workspace.branch, &workspace.upstream) {
        git::run(dir, &["config", &format!("branch.{branch}.remote"), remote])?;
        git::run(dir, &["config", &format!("branch.{branch}.merge"), merge])?;
    }
    if let Some((tracking, commit)) = &workspace.tracking
        && git::probe(dir, &["rev-parse", "--verify", "--quiet", tracking])?.is_none()
    {
        git::run(dir, &["update-ref", tracking, commit])?;
    }

    fill(workspace, lfs_objects, dir, true)?;
    git::forget_refs(dir, "refs/unihistory/")?;
    verify(workspace, dir, workspace.branch.as_deref())?;
    Ok(Staged::Clone(staging))
}

fn restore_worktree(
    workspace: &Workspace,
    bundle: &Path,
    earlier: Option<&Path>,
    lfs_objects: &BTreeMap<String, PathBuf>,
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
    let repository = PathBuf::from(git::run(repository, &["rev-parse", "--show-toplevel"])?);
    if workspace.lfs && git::probe(&repository, &["config", "filter.lfs.process"])?.is_none() {
        bail!(
            "{} has Git LFS unconfigured, run `git lfs install` first",
            repository.display()
        );
    }
    if let Some(base) = &workspace.base
        && git::probe(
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
                Ok(
                    git::probe(&repository, &["rev-parse", "--verify", "--quiet", &full])?
                        .is_none(),
                )
            };
            let renamed = format!("unihistory/{branch}");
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

    let namespace = format!("refs/unihistory-restore/{}-{}", process::id(), git::stamp());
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
        git::fetch(&repository, earlier, &format!("{namespace}/earlier"))?;
    }
    git::fetch(&repository, bundle, &format!("{namespace}/current"))?;

    let path_text = git::path_str(path)?;
    let mut args = vec!["worktree", "add", "--quiet", "--no-checkout"];
    match &branch {
        Some(branch) => args.extend(["-b", branch.as_str()]),
        None => args.push("--detach"),
    }
    args.extend(["--", path_text, head]);
    git::run(&repository, &args)?;
    if let Some((_, created)) = &mut worktree.branch {
        *created = true;
    }
    worktree.admin = Some(PathBuf::from(git::run(
        path,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )?));

    if let (Some(branch), Some((remote, merge))) = (&branch, &workspace.upstream)
        && (remote == "." || git::probe(&repository, &["remote", "get-url", remote])?.is_some())
    {
        git::run(
            path,
            &["config", &format!("branch.{branch}.remote"), remote],
        )?;
        git::run(path, &["config", &format!("branch.{branch}.merge"), merge])?;
    }

    fill(workspace, lfs_objects, path, false)?;
    git::forget_refs(&repository, &format!("{namespace}/"))?;
    verify(workspace, path, branch.as_deref())?;
    Ok(worktree)
}

fn fill(
    workspace: &Workspace,
    lfs_objects: &BTreeMap<String, PathBuf>,
    dir: &Path,
    install_lfs: bool,
) -> Result<()> {
    lfs::install_objects(dir, lfs_objects)?;
    if workspace.lfs && install_lfs && git::probe(dir, &["config", "filter.lfs.process"])?.is_none()
    {
        git::run(dir, &["lfs", "install", "--local"])?;
    }
    git::run(dir, &["read-tree", "--reset", "-u", &workspace.worktree])?;
    git::run(dir, &["read-tree", &workspace.index])?;
    if !workspace.intent.is_empty() {
        let mut args = vec![
            "--literal-pathspecs",
            "add",
            "--intent-to-add",
            "--force",
            "--",
        ];
        args.extend(workspace.intent.iter().map(String::as_str));
        git::run(dir, &args)?;
    }

    for path in &workspace.submodules {
        let entry = git::run(dir, &["ls-tree", &workspace.worktree, "--", path])?;
        let Some(commit) = entry
            .strip_prefix("160000 commit ")
            .and_then(|rest| rest.split_once('\t'))
            .filter(|(_, listed)| listed == path)
            .map(|(commit, _)| commit)
        else {
            bail!("`{path}` is not a submodule of the snapshot");
        };
        git::run(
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
        if git::run(&submodule, &["rev-parse", "HEAD"])? != commit {
            git::run(&submodule, &["checkout", "--quiet", "--detach", commit])?;
            git::run(
                &submodule,
                &["submodule", "update", "--init", "--recursive", "--quiet"],
            )?;
        }
    }

    if workspace.lfs {
        lfs::verify_smudged(dir, &workspace.worktree)?;
    }
    Ok(())
}

fn restore_directory(
    workspace: &Workspace,
    bundle: &Path,
    earlier: Option<&Path>,
    dir: &Path,
) -> Result<()> {
    let scratch = digest::private_tempdir()?;
    let store = scratch.path().join("store.git");
    git::run(
        scratch.path(),
        &["init", "--quiet", "--bare", git::path_str(&store)?],
    )?;
    if let Some(earlier) = earlier {
        git::fetch(&store, earlier, "refs/unihistory/earlier")?;
    }
    git::fetch(&store, bundle, "refs/unihistory/current")?;
    let index = scratch.path().join("index");
    git::detached(
        &store,
        dir,
        &index,
        &["read-tree", "--reset", "-u", &workspace.worktree],
    )?;
    let check = scratch.path().join("check");
    git::detached(&store, dir, &check, &["read-tree", &workspace.worktree])?;
    git::detached(&store, dir, &check, &["add", "--all", "--force"])?;
    let tree = git::detached(&store, dir, &check, &["write-tree"])?;
    if tree
        != git::run(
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

pub(crate) fn renamed_branch(staged: &Staged, workspace: &Workspace) -> Option<String> {
    let Staged::Worktree(worktree) = staged else {
        return None;
    };
    let (branch, _) = worktree.branch.as_ref()?;
    (Some(branch) != workspace.branch.as_ref()).then(|| branch.clone())
}

fn verify(workspace: &Workspace, dir: &Path, branch: Option<&str>) -> Result<()> {
    let head = git::probe(dir, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    let index_tree = git::run(dir, &["write-tree"])?;
    let scratch = digest::private_tempdir()?;
    let copy = scratch.path().join("index");
    let with_copy = |args: &[&str]| -> Result<String> {
        let mut cmd = git::command(dir);
        cmd.args(args).env("GIT_INDEX_FILE", &copy);
        git::output(cmd)
    };
    with_copy(&["read-tree", &workspace.worktree])?;
    with_copy(&["add", "--all", "--force"])?;
    let full_tree = with_copy(&["write-tree"])?;
    let tree = |commit: &str| git::run(dir, &["rev-parse", &format!("{commit}^{{tree}}")]);
    if head != workspace.head
        || git::branch_of(dir)?.as_deref() != branch
        || index_tree != tree(&workspace.index)?
        || full_tree != tree(&workspace.worktree)?
    {
        bail!("the restored workspace differs from the snapshot");
    }
    Ok(())
}
