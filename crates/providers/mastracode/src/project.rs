use std::path::Path;

use unihistory_adapter_support::{files, identifiers, program};

// The resource MastraCode files a directory's threads under, and the project path it records for them.
pub(super) struct Project {
    pub(super) resource: String,
    pub(super) path: String,
}

// MastraCode only lists and resumes threads of the resource it derives from the git remote, the main repository or the directory.
pub(super) fn detect(cwd: &Path) -> Project {
    let git = |args: &[&str]| {
        let output = program::command("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (output.status.success() && !text.is_empty()).then_some(text)
    };
    let (path, main_repository, url) = git(&["rev-parse", "--git-dir"]).map_or_else(
        || (cwd.to_string_lossy().into_owned(), None, None),
        |git_dir| {
            let path = git(&["rev-parse", "--show-toplevel"])
                .unwrap_or_else(|| cwd.to_string_lossy().into_owned());
            // A worktree shares its main repository's common directory.
            let main_repository = git(&["rev-parse", "--git-common-dir"])
                .filter(|common| common != ".git" && *common != git_dir)
                .and_then(|common| {
                    Path::new(&path)
                        .join(common)
                        .parent()
                        .map(|main| main.to_string_lossy().into_owned())
                });
            let url = git(&["remote", "get-url", "origin"]).or_else(|| {
                let remotes = git(&["remote"])?;
                git(&["remote", "get-url", remotes.lines().next()?])
            });
            (path, main_repository, url)
        },
    );
    let (source, base) = url.as_deref().map_or_else(
        || {
            let base = Path::new(&path)
                .file_name()
                .map_or(String::new(), |name| name.to_string_lossy().into_owned());
            (main_repository.unwrap_or_else(|| path.clone()), base)
        },
        |url| {
            let name = url.rsplit('/').next().unwrap_or(url);
            let name = name.strip_suffix(".git").unwrap_or(name);
            let base = if name.is_empty() { "project" } else { name };
            (normalized(url), base.to_owned())
        },
    );
    let resource = files::env_dir("MASTRA_RESOURCE_ID").map_or_else(
        || {
            format!(
                "{}-{}",
                slug(&base),
                &identifiers::sha256_hex(source.as_bytes())[..12]
            )
        },
        |resource| resource.to_string_lossy().into_owned(),
    );
    Project { resource, path }
}

// SSH and HTTPS remotes of one repository normalize to the same URL.
fn normalized(url: &str) -> String {
    let url = url.strip_suffix(".git").unwrap_or(url);
    if let Some((host, path)) = url
        .strip_prefix("git@")
        .and_then(|rest| rest.split_once(':'))
    {
        return format!("https://{host}/{path}").to_lowercase();
    }
    if let Some(rest) = url.strip_prefix("ssh://git@") {
        return format!("https://{rest}").to_lowercase();
    }
    url.to_lowercase()
}

fn slug(base: &str) -> String {
    let mut slug = String::with_capacity(base.len());
    for char in base.to_lowercase().chars() {
        if char.is_ascii_lowercase() || char.is_ascii_digit() {
            slug.push(char);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.strip_prefix('-').unwrap_or(&slug);
    slug.strip_suffix('-').unwrap_or(slug).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotes_and_names_normalize_like_mastracode() {
        assert_eq!(
            normalized("git@GitHub.com:Org/Repo.git"),
            "https://github.com/org/repo"
        );
        assert_eq!(normalized("ssh://git@host/x/y.git"), "https://host/x/y");
        assert_eq!(slug("--My Project_2--"), "my-project-2");
        assert_eq!(slug("项目"), "");
    }
}
