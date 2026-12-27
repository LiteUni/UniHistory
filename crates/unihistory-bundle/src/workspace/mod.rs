mod capture;
mod git;
mod lfs;
mod restore;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

pub(crate) use self::capture::{capture, locate};
pub(crate) use self::restore::{place, renamed_branch, restore};
use crate::digest;

/// The git repository or plain directory carried by a bundle.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Workspace {
    /// Repository root path on the sending machine.
    pub(crate) root: String,
    /// Relative directory of each session inside the repository, empty for the root.
    pub(crate) directories: BTreeMap<String, String>,
    /// True for a directory outside any git repository, restored without `.git`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) plain: bool,
    /// `None` for a branch without commits.
    pub(super) head: Option<String>,
    /// `None` for a detached `HEAD`.
    pub(super) branch: Option<String>,
    /// Commit the receiver fetches from a remote instead of from the bundle.
    pub(super) base: Option<Base>,
    pub(super) remotes: Vec<Remote>,
    /// `branch.<name>.remote` and `branch.<name>.merge` of the checked-out branch.
    pub(super) upstream: Option<(String, String)>,
    /// Upstream ref and commit recreated when the receiver lacks it.
    pub(super) tracking: Option<(String, String)>,
    /// Paths added with `--intent-to-add`, omitted by the index tree itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) intent: Vec<String>,
    /// Checked-out submodules restored from their own remotes at the snapshot commit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) submodules: Vec<String>,
    /// Whether the repository tracks files in Git LFS.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) lfs: bool,
    /// Commit holding the staged index tree.
    pub(super) index: String,
    /// Commit holding all non-ignored files in the working tree.
    pub(super) worktree: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Base {
    pub(super) remote: String,
    pub(super) commit: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Remote {
    pub(super) name: String,
    pub(super) url: String,
}

/// Snapshot metadata and git bundle from the complete bundle an incremental snapshot builds on.
pub(crate) struct Earlier<'a> {
    pub(crate) bundle: &'a Path,
    pub(crate) workspace: &'a Workspace,
}

/// A restored workspace held until [`place`] commits it; dropping beforehand rolls back worktrees.
pub(crate) enum Staged {
    Clone(TempDir),
    Worktree(Worktree),
}

impl Staged {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Clone(staging) => staging.path(),
            Self::Worktree(worktree) => &worktree.path,
        }
    }
}

pub(crate) struct Worktree {
    pub(super) repository: PathBuf,
    pub(super) path: PathBuf,
    /// Branch name and whether this restore created it.
    pub(super) branch: Option<(String, bool)>,
    /// Temporary ref namespace for fetched bundle refs.
    pub(super) namespace: String,
    /// Submodule config keys present before restoring, preserved on rollback.
    pub(super) submodule_settings: HashSet<String>,
    /// Administrative directory created by `git worktree add`.
    pub(super) admin: Option<PathBuf>,
    pub(super) placed: bool,
}

impl Drop for Worktree {
    fn drop(&mut self) {
        drop(git::forget_refs(
            &self.repository,
            &format!("{}/", self.namespace),
        ));
        if self.placed {
            return;
        }
        // Git refuses to remove a worktree with submodules, so fall back to removing its directory and admin entry directly.
        let removed = git::path_str(&self.path).is_ok_and(|path| {
            git::probe(
                &self.repository,
                &["worktree", "remove", "--force", "--", path],
            )
            .is_ok_and(|removed| removed.is_some())
        });
        if !removed {
            drop(fs::remove_dir_all(&self.path));
            if let Some(admin) = &self.admin {
                drop(fs::remove_dir_all(admin));
            }
        }
        if let Some((branch, true)) = &self.branch {
            drop(git::probe(
                &self.repository,
                &["update-ref", "-d", &format!("refs/heads/{branch}")],
            ));
            drop(git::probe(
                &self.repository,
                &["config", "--remove-section", &format!("branch.{branch}")],
            ));
        }
        if let Ok(settings) = submodule_settings(&self.repository) {
            for name in settings.difference(&self.submodule_settings) {
                drop(git::probe(
                    &self.repository,
                    &["config", "--unset-all", name],
                ));
            }
        }
    }
}

impl Workspace {
    pub(super) fn commits(&self) -> Vec<&str> {
        let mut commits = vec![self.index.as_str(), self.worktree.as_str()];
        commits.extend(self.head.as_deref());
        commits.extend(self.tracking.as_ref().map(|(_, commit)| commit.as_str()));
        commits
    }
}

pub(super) fn submodule_settings(dir: &Path) -> Result<HashSet<String>> {
    let names = git::probe(
        dir,
        &["config", "--name-only", "--get-regexp", r"^submodule\."],
    )?;
    Ok(names
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Validates manifest workspace values before passing them to `git` commands or joining paths.
pub(super) fn validate(workspace: &Workspace, dir: &Path) -> Result<()> {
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
    if let Some(base) = &workspace.base
        && (base.remote.is_empty() || base.remote.starts_with('-'))
    {
        bail!("`{}` is not a remote name", base.remote);
    }
    for remote in &workspace.remotes {
        if remote.name.is_empty() || remote.name.starts_with('-') {
            bail!("`{}` is not a remote name", remote.name);
        }
        if !is_safe_remote_url(&remote.url) {
            bail!("remote `{}` uses an unsupported URL", remote.name);
        }
    }
    if let Some((remote, _)) = &workspace.upstream
        && (remote.is_empty() || remote.starts_with('-'))
    {
        bail!("`{remote}` is not a remote name");
    }
    for submodule in &workspace.submodules {
        if submodule.is_empty() {
            bail!("submodule path cannot be empty");
        }
        digest::safe_join(dir, submodule)?;
    }
    let mut refs = Vec::new();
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
        if !name.starts_with("refs/") || git::probe(dir, &["check-ref-format", &name])?.is_none() {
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

fn is_safe_remote_url(url: &str) -> bool {
    if url.is_empty() || url.starts_with('-') {
        return false;
    }
    if let Some(helper) = url.find("::") {
        let has_slash_before = url[..helper].contains('/');
        if !has_slash_before {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Remote, Workspace, validate};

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
    fn refuses_values_git_would_read_as_options_or_invalid_refs() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            validate(&snapshot(), dir.path()).is_ok(),
            "valid snapshot must pass validation"
        );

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
        let mut dashed_remote = snapshot();
        dashed_remote.remotes[0].name = "-origin".into();
        let mut traversal_submodule = snapshot();
        traversal_submodule.submodules = vec!["../escape".into()];
        let mut ext_remote = snapshot();
        ext_remote.remotes[0].url = "ext::sh -c id".into();
        let mut dashed_url = snapshot();
        dashed_url.remotes[0].url = "-oProxyCommand=id".into();

        for workspace in [
            index,
            merge,
            untracked,
            tracking,
            branch,
            dashed,
            dashed_remote,
            traversal_submodule,
            ext_remote,
            dashed_url,
        ] {
            assert!(
                validate(&workspace, dir.path()).is_err(),
                "expected invalid workspace to be rejected: {workspace:?}"
            );
        }
    }
}
