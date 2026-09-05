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

pub fn discover(repo_root: &Path) -> Result<Vec<Deployment>> {
    let config_root = repo_root.join(".github").join("config");
    if !config_root.is_dir() {
        bail!(
            "ORC deployment configuration directory not found: {}",
            config_root.display()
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
        if name.starts_with("deploy-") && name.ends_with(".fs") {
            config_paths.push(path);
        }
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
