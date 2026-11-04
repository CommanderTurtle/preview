use anyhow::{Context, Result, bail};
use regex::Regex;
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug)]
pub struct Deployment {
    pub workflow_name: String,
    pub source_folder: String,
    pub target_repo: String,
    pub target_branch: String,
    pub token_name: String,
    pub use_shared_strings: bool,
    pub config_path: PathBuf,
}

impl Deployment {
    /// Everything a running preview plan is built from. The definition's own path
    /// is excluded: renaming a deploy file keeps the same rendered topology.
    pub fn topology_key(&self) -> (String, String, String, String, String, bool) {
        (
            self.workflow_name.clone(),
            self.source_folder.clone(),
            self.target_repo.clone(),
            self.target_branch.clone(),
            self.token_name.clone(),
            self.use_shared_strings,
        )
    }
}

/// True for the files that declare a deployment. Other files under
/// `.github/config` (workflow builders, notes, shared modules) never change the
/// set of previewable sites.
pub fn is_deploy_definition(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("deploy-") && name.ends_with(".fs"))
}

pub fn topology(deployments: &[Deployment]) -> Vec<(String, String, String, String, String, bool)> {
    deployments.iter().map(Deployment::topology_key).collect()
}

/// Name the difference for the restart notice, so the stop is self-explanatory.
pub fn describe_change(before: &[Deployment], after: &[Deployment]) -> String {
    let has = |list: &[Deployment], folder: &str| {
        list.iter()
            .any(|deployment| deployment.source_folder == folder)
    };
    let mut parts = Vec::new();
    for added in after.iter().filter(|a| !has(before, &a.source_folder)) {
        parts.push(format!(
            "added {} -> {}@{}",
            added.source_folder, added.target_repo, added.target_branch
        ));
    }
    for removed in before.iter().filter(|b| !has(after, &b.source_folder)) {
        parts.push(format!("removed {}", removed.source_folder));
    }
    for (after, before) in after.iter().filter_map(|a| {
        before
            .iter()
            .find(|b| b.source_folder == a.source_folder)
            .map(|b| (a, b))
    }) {
        let mut fields = Vec::new();
        if after.workflow_name != before.workflow_name {
            fields.push(format!(
                "WorkflowName {} -> {}",
                before.workflow_name, after.workflow_name
            ));
        }
        if after.target_repo != before.target_repo {
            fields.push(format!(
                "TargetRepo {} -> {}",
                before.target_repo, after.target_repo
            ));
        }
        if after.target_branch != before.target_branch {
            fields.push(format!(
                "TargetBranch {} -> {}",
                before.target_branch, after.target_branch
            ));
        }
        if after.token_name != before.token_name {
            fields.push(format!(
                "TokenName {} -> {}",
                before.token_name, after.token_name
            ));
        }
        if after.use_shared_strings != before.use_shared_strings {
            fields.push(format!(
                "UseSharedStrings {} -> {}",
                before.use_shared_strings, after.use_shared_strings
            ));
        }
        if !fields.is_empty() {
            parts.push(format!("{}: {}", after.source_folder, fields.join(", ")));
        }
    }
    if parts.is_empty() {
        "deploy definitions changed".to_owned()
    } else {
        parts.join("; ")
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Framework {
    Netdocs,
    Zensical,
    Jekyll,
    Vite,
    GitHubPages,
}

impl Framework {
    pub fn label(self) -> &'static str {
        match self {
            Self::Netdocs => "Netdocs",
            Self::Zensical => "Zensical",
            Self::Jekyll => "Jekyll",
            Self::Vite => "Vite/Bun",
            Self::GitHubPages => "GitHub Pages/Jekyll",
        }
    }
}

/// A checkout is usable only when the canonical renderer and the deploy
/// definitions are both present.
pub fn is_checkout(path: &Path) -> bool {
    path.join("GenerateConfig.fsx").is_file() && path.join(".github").join("config").is_dir()
}

/// Checkout candidates for a configured path, in precedence order: the path
/// itself, its `orc` child, then its parent. Preview's default `../orc/orc` and
/// a sibling `../orc` clone therefore both resolve.
fn checkout_candidates(configured: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![configured.to_path_buf(), configured.join("orc")];
    if let Some(parent) = configured.parent() {
        candidates.push(parent.to_path_buf());
    }
    candidates.dedup();
    candidates
}

/// Resolve a settings-file checkout path. An explicit path that is already a
/// checkout is returned unchanged, so nothing silently moves underneath the
/// user. Otherwise the first complete candidate wins; when none is complete the
/// configured path is returned so the reported error names what was asked for.
pub fn resolve_checkout(configured: &Path) -> PathBuf {
    checkout_candidates(configured)
        .into_iter()
        .find(|candidate| is_checkout(candidate))
        .unwrap_or_else(|| configured.to_path_buf())
}

pub fn discover(repo_root: &Path) -> Result<Vec<Deployment>> {
    let config_root = repo_root.join(".github").join("config");
    if !config_root.is_dir() {
        bail!(
            "no ORC deployment configuration beneath {}.\n\
             Checked: {}. Select the clone root that contains GenerateConfig.fsx \
             and .github/config (ORC_REPOSITORY in the settings file, or --orc-dir).",
            repo_root.display(),
            checkout_candidates(repo_root)
                .iter()
                .map(|candidate| candidate
                    .join(".github")
                    .join("config")
                    .display()
                    .to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let mut config_paths = Vec::new();
    for entry in fs::read_dir(&config_root)
        .with_context(|| format!("failed to read {}", config_root.display()))?
    {
        let entry =
            entry.with_context(|| format!("failed to read entry in {}", config_root.display()))?;
        let path = entry.path();
        if !entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", path.display()))?
            .is_file()
        {
            continue;
        }

        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if !name.starts_with("deploy-") || !name.ends_with(".fs") {
            continue;
        }
        config_paths.push(path);
    }
    config_paths.sort();

    if config_paths.is_empty() {
        bail!("no .github/config/deploy-*.fs definitions were found");
    }

    let mut deployments = Vec::new();
    let mut source_folders = HashSet::new();
    for path in config_paths {
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read deployment config {}", path.display()))?;
        let deployment = Deployment {
            workflow_name: read_field(&text, "WorkflowName", &path)?,
            source_folder: read_field(&text, "SourceFolder", &path)?,
            target_repo: read_field(&text, "TargetRepo", &path)?,
            target_branch: read_field(&text, "TargetBranch", &path)?,
            token_name: read_field(&text, "TokenName", &path)?,
            use_shared_strings: read_bool_field(&text, "UseSharedStrings", &path)?,
            config_path: path.clone(),
        };

        validate_source_folder(&deployment.source_folder, &path)?;
        let key = deployment.source_folder.to_ascii_lowercase();
        if !source_folders.insert(key) {
            bail!(
                "duplicate SourceFolder '{}' in deployment configs",
                deployment.source_folder
            );
        }

        let source_root = repo_root.join(&deployment.source_folder);
        if !source_root.is_dir() {
            bail!(
                "deployment config {} points to a missing source folder: {}",
                path.display(),
                source_root.display()
            );
        }
        deployments.push(deployment);
    }

    deployments.sort_by(|left, right| {
        left.source_folder
            .to_ascii_lowercase()
            .cmp(&right.source_folder.to_ascii_lowercase())
    });
    Ok(deployments)
}

pub fn detect_framework(rendered_root: &Path) -> Framework {
    if rendered_root.join("appsettings.json").is_file() {
        Framework::Netdocs
    } else if rendered_root.join("zensical.toml").is_file() {
        Framework::Zensical
    } else if rendered_root.join("Gemfile").is_file() {
        Framework::Jekyll
    } else if rendered_root.join("package.json").is_file() {
        Framework::Vite
    } else {
        // The common workflow publishes this source tree to a GitHub Pages
        // repository. Pages applies Jekyll even when the source has neither a
        // Gemfile nor an explicit _config.yml.
        Framework::GitHubPages
    }
}

pub fn github_repository_owner(repo_root: &Path) -> Option<String> {
    env::var("GITHUB_REPOSITORY_OWNER")
        .ok()
        .and_then(|owner| valid_github_owner(&owner).then_some(owner))
        .or_else(|| github_owner_from_checkout(repo_root, 0))
}

fn github_owner_from_checkout(repo_root: &Path, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }

    let output = crate::process_tree::quiet(&mut Command::new("git"))
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(repo_root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let origin = String::from_utf8(output.stdout).ok()?;
    let origin = origin.trim();
    if let Some(owner) = github_owner_from_remote(origin) {
        return Some(owner);
    }

    let local_remote = local_remote_path(repo_root, origin)?;
    github_owner_from_checkout(&local_remote, depth + 1)
}

fn github_owner_from_remote(remote: &str) -> Option<String> {
    let path = remote
        .strip_prefix("https://github.com/")
        .or_else(|| remote.strip_prefix("http://github.com/"))
        .or_else(|| remote.strip_prefix("ssh://git@github.com/"))
        .or_else(|| remote.strip_prefix("git@github.com:"))?;
    let owner = path.split('/').next()?.trim();
    valid_github_owner(owner).then(|| owner.to_owned())
}

fn local_remote_path(repo_root: &Path, remote: &str) -> Option<PathBuf> {
    let remote = remote
        .strip_prefix("file:///")
        .or_else(|| remote.strip_prefix("file://"))
        .unwrap_or(remote);
    let path = PathBuf::from(remote);
    let path = if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    };
    path.is_dir().then_some(path)
}

fn valid_github_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= 39
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn read_field(text: &str, field: &str, path: &Path) -> Result<String> {
    let expression = Regex::new(&format!(
        r#"(?m)^\s*{}\s*=\s*"(?<value>[^"]+)"\s*$"#,
        regex::escape(field)
    ))
    .expect("field expression is valid");
    let Some(captures) = expression.captures(text) else {
        bail!("{} is missing {} = \"...\"", path.display(), field);
    };
    Ok(captures["value"].to_owned())
}

fn read_bool_field(text: &str, field: &str, path: &Path) -> Result<bool> {
    let expression = Regex::new(&format!(
        r"(?m)^\s*{}\s*=\s*(?<value>true|false)\s*$",
        regex::escape(field)
    ))
    .expect("boolean field expression is valid");
    let Some(captures) = expression.captures(text) else {
        bail!("{} is missing {} = true|false", path.display(), field);
    };
    Ok(&captures["value"] == "true")
}

fn validate_source_folder(source: &str, config_path: &Path) -> Result<()> {
    let path = Path::new(source);
    if path.as_os_str().is_empty() || path.is_absolute() {
        bail!(
            "{} has an unsafe SourceFolder: {}",
            config_path.display(),
            source
        );
    }
    if path
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!(
            "{} has an unsafe SourceFolder: {}",
            config_path.display(),
            source
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deployment(folder: &str, repo: &str, shared: bool) -> Deployment {
        Deployment {
            workflow_name: format!("Deploy {folder}"),
            source_folder: folder.into(),
            target_repo: repo.into(),
            target_branch: "main".into(),
            token_name: "GH_PAGES_TOKEN".into(),
            use_shared_strings: shared,
            config_path: PathBuf::from(format!(".github/config/deploy-{folder}.fs")),
        }
    }

    #[test]
    fn only_deploy_definitions_describe_sites() {
        for name in ["deploy-dio.fs", "shared/deploy-common.fs"] {
            assert!(
                is_deploy_definition(Path::new(".github/config").join(name).as_path()),
                "{name}"
            );
        }
        for name in [
            "dependabot.fs",
            "build-and-deploy.fs",
            "my configs (visit).txt",
            "deploy-notes.md",
        ] {
            assert!(
                !is_deploy_definition(Path::new(".github/config").join(name).as_path()),
                "{name}"
            );
        }
    }

    #[test]
    fn restarting_is_reserved_for_plan_changes_and_names_them() {
        let before = vec![
            deployment("app", "app-pages", true),
            deployment("blog", "blog.io", false),
        ];
        let mut renamed_file = deployment("blog", "blog.io", false);
        renamed_file.config_path = PathBuf::from(".github/config/deploy-blog-site.fs");
        // Renaming a definition is not a new topology, so the session keeps serving.
        assert_eq!(
            topology(&[before[0].clone(), renamed_file.clone()]),
            topology(&before)
        );

        let added = vec![
            deployment("app", "app-pages", true),
            deployment("blog", "blog.io", false),
            deployment("dio", "dio-pages", false),
        ];
        assert_eq!(
            describe_change(&before, &added),
            "added dio -> dio-pages@main"
        );
        assert_eq!(describe_change(&added, &before), "removed dio");

        let edited = vec![
            deployment("app", "app-pages", false),
            deployment("blog", "blog-pages", false),
        ];
        assert_eq!(
            describe_change(&before, &edited),
            "app: UseSharedStrings true -> false; blog: TargetRepo blog.io -> blog-pages"
        );
    }
}
