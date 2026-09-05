use anyhow::{Context, Result, bail};
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug, Eq, PartialEq)]
struct ThemeSource {
    repository: String,
    reference: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThemeConfigMode {
    DefaultPages,
    DeclaredTheme,
    RemoteTheme,
}

#[derive(Clone, Debug)]
struct ThemeSelection {
    source: ThemeSource,
    config_mode: ThemeConfigMode,
}

#[derive(Debug)]
pub struct ThemeLayer {
    source: ThemeSource,
    config_mode: ThemeConfigMode,
    checkout_root: PathBuf,
    overlay_manifest: PathBuf,
    commit: String,
}

impl ThemeLayer {
    pub fn prepare(
        rendered_root: &Path,
        state_root: &Path,
        cache_root: &Path,
        state_key: &str,
        managed_paths: &HashSet<PathBuf>,
    ) -> Result<Option<Self>> {
        let Some(selection) = detect_theme_source(rendered_root)? else {
            clear_overlay(
                rendered_root,
                &overlay_manifest_path(state_root, state_key),
                managed_paths,
            )?;
            return Ok(None);
        };

        let checkout_root = checkout_path(cache_root, &selection.source);
        refresh_checkout(&selection.source, &checkout_root)?;
        let commit = git_output(&checkout_root, &["rev-parse", "--short=12", "HEAD"])?;
        let layer = Self {
            source: selection.source,
            config_mode: selection.config_mode,
            checkout_root,
            overlay_manifest: overlay_manifest_path(state_root, state_key),
            commit,
        };
        layer.reconcile(rendered_root, managed_paths)?;
        println!(
            "  theme:  {} @ {} (project files take precedence)",
            layer.source.label(),
            layer.commit
        );
        Ok(Some(layer))
    }

    pub fn reconcile(&self, rendered_root: &Path, managed_paths: &HashSet<PathBuf>) -> Result<()> {
        clear_overlay(rendered_root, &self.overlay_manifest, managed_paths)?;

        let theme_files = runtime_theme_files(&self.checkout_root)?;
        let mut copied = HashSet::new();
        for relative in theme_files {
            if managed_paths.contains(&relative) {
                continue;
            }

            let source = checked_join(&self.checkout_root, &relative)?;
            let destination = checked_join(rendered_root, &relative)?;
            if destination.exists() {
                continue;
            }

            let parent = destination.parent().with_context(|| {
                format!("theme destination has no parent: {}", destination.display())
            })?;
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
            if fs::hard_link(&source, &destination).is_err() {
                fs::copy(&source, &destination).with_context(|| {
                    format!(
                        "failed to layer theme file {} as {}",
                        source.display(),
                        destination.display()
                    )
                })?;
            }
            copied.insert(relative);
        }

        write_manifest(&self.overlay_manifest, &copied)
    }

    pub fn source_label(&self) -> String {
        self.source.label()
    }

    pub fn commit(&self) -> &str {
        &self.commit
    }

    pub fn config_mode(&self) -> ThemeConfigMode {
        self.config_mode
    }
}

fn detect_theme_source(rendered_root: &Path) -> Result<Option<ThemeSelection>> {
    let Some(config_path) = jekyll_config_path(rendered_root) else {
        return Ok(Some(ThemeSelection {
            source: default_pages_theme(),
            config_mode: ThemeConfigMode::DefaultPages,
        }));
    };
    let text = fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read Jekyll config {}", config_path.display()))?;

    if let Some(value) = config_value(&text, "remote_theme") {
        return parse_remote_theme(&value)
            .with_context(|| {
                format!(
                    "invalid remote_theme in Jekyll config {}",
                    config_path.display()
                )
            })
            .map(|source| {
                Some(ThemeSelection {
                    source,
                    config_mode: ThemeConfigMode::RemoteTheme,
                })
            });
    }

    let Some(theme) = config_value(&text, "theme") else {
        return Ok(Some(ThemeSelection {
            source: default_pages_theme(),
            config_mode: ThemeConfigMode::DefaultPages,
        }));
    };
    Ok(
        default_theme_repository(&theme).map(|repository| ThemeSelection {
            source: ThemeSource {
                repository,
                reference: None,
            },
            config_mode: ThemeConfigMode::DeclaredTheme,
        }),
    )
}

fn parse_remote_theme(value: &str) -> Result<ThemeSource> {
    let (repository, reference) = match value.rsplit_once('@') {
        Some((repository, reference)) => (repository, Some(reference)),
        None => (value, None),
    };
    validate_repository(repository)?;
    if let Some(reference) = reference {
        validate_reference(reference)?;
    }
    Ok(ThemeSource {
        repository: repository.to_owned(),
        reference: reference.map(str::to_owned),
    })
}

fn default_theme_repository(theme: &str) -> Option<String> {
    const PAGES_THEMES: &[&str] = &[
        "architect",
        "cayman",
        "dinky",
        "hacker",
        "leap-day",
        "merlot",
        "midnight",
        "minimal",
        "modernist",
        "primer",
        "slate",
        "tactile",
        "time-machine",
    ];

    if theme == "minima" {
        return Some("jekyll/minima".to_owned());
    }
    let name = theme.strip_prefix("jekyll-theme-")?;
    PAGES_THEMES
        .contains(&name)
        .then(|| format!("pages-themes/{name}"))
}

fn default_pages_theme() -> ThemeSource {
    ThemeSource {
        repository: "pages-themes/primer".to_owned(),
        reference: None,
    }
}

fn config_value(text: &str, key: &str) -> Option<String> {
    let expression = Regex::new(&format!(
        r#"(?m)^[ \t]*{}[ \t]*:[ \t]*(?:"(?<double>[^"]+)"|'(?<single>[^']+)'|(?<bare>[^#\r\n]+?))[ \t]*(?:#.*)?$"#,
        regex::escape(key)
    ))
    .expect("Jekyll config expression is valid");
    let captures = expression.captures(text)?;
    ["double", "single", "bare"]
        .iter()
        .find_map(|name| captures.name(name))
        .map(|value| value.as_str().trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn jekyll_config_path(rendered_root: &Path) -> Option<PathBuf> {
    ["_config.yml", "_config.yaml"]
        .into_iter()
        .map(|name| rendered_root.join(name))
        .find(|path| path.is_file())
}

fn validate_repository(repository: &str) -> Result<()> {
    let mut parts = repository.split('/');
    let Some(owner) = parts.next() else {
        bail!("theme repository is missing an owner");
    };
    let Some(name) = parts.next() else {
        bail!("theme repository must use owner/repository notation");
    };
    if parts.next().is_some()
        || !valid_repository_component(owner, 39)
        || !valid_repository_component(name, 100)
    {
        bail!("unsafe GitHub theme repository: {repository}");
    }
    Ok(())
}

fn valid_repository_component(value: &str, maximum: usize) -> bool {
    !value.is_empty()
        && value.len() <= maximum
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn validate_reference(reference: &str) -> Result<()> {
    if reference.is_empty()
        || reference.len() > 255
        || reference.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || !part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
    {
        bail!("unsafe Git reference: {reference}");
    }
    Ok(())
}

impl ThemeSource {
    fn label(&self) -> String {
        match &self.reference {
            Some(reference) => format!("{}@{reference}", self.repository),
            None => self.repository.clone(),
        }
    }

    fn url(&self) -> String {
        format!("https://github.com/{}.git", self.repository)
    }

    fn fetch_target(&self) -> &str {
        self.reference.as_deref().unwrap_or("HEAD")
    }
}

fn checkout_path(state_root: &Path, source: &ThemeSource) -> PathBuf {
    let digest = blake3::hash(source.label().as_bytes()).to_hex();
    state_root
        .join("themes")
        .join("checkouts")
        .join(&digest.as_str()[..16])
}

fn overlay_manifest_path(state_root: &Path, state_key: &str) -> PathBuf {
    state_root
        .join("themes")
        .join("overlays")
        .join(format!("{state_key}.txt"))
}

fn refresh_checkout(source: &ThemeSource, checkout_root: &Path) -> Result<()> {
    static REFRESHED_THIS_RUN: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let refreshed = REFRESHED_THIS_RUN.get_or_init(|| Mutex::new(HashSet::new()));
    if refreshed
        .lock()
        .expect("theme refresh lock poisoned")
        .contains(checkout_root)
    {
        return Ok(());
    }

    let checkout_parent = checkout_root
        .parent()
        .context("theme checkout has no parent directory")?;
    fs::create_dir_all(checkout_parent)
        .with_context(|| format!("failed to create {}", checkout_parent.display()))?;

    if checkout_root.join(".git").is_dir() {
        run_git(
            checkout_root,
            &["remote", "set-url", "origin", &source.url()],
        )?;
        run_git(
            checkout_root,
            &[
                "fetch",
                "--prune",
                "--depth",
                "1",
                "origin",
                source.fetch_target(),
            ],
        )?;
        run_git(checkout_root, &["reset", "--hard", "FETCH_HEAD"])?;
        run_git(checkout_root, &["clean", "-fdx"])?;
        refreshed
            .lock()
            .expect("theme refresh lock poisoned")
            .insert(checkout_root.to_path_buf());
        return Ok(());
    }

    if checkout_root.exists() {
        if checkout_root == checkout_parent || !checkout_root.starts_with(checkout_parent) {
            bail!(
                "refusing to replace unsafe theme checkout {}",
                checkout_root.display()
            );
        }
        fs::remove_dir_all(checkout_root).with_context(|| {
            format!(
                "failed to replace incomplete theme checkout {}",
                checkout_root.display()
            )
        })?;
    }

    let url = source.url();
    let checkout_name = checkout_root
        .file_name()
        .and_then(|value| value.to_str())
        .context("theme checkout has no UTF-8 directory name")?;
    if source.reference.is_none() {
        run_git_at(
            checkout_parent,
            &["clone", "--depth", "1", "--no-tags", &url, checkout_name],
        )?;
    } else {
        run_git_at(
            checkout_parent,
            &[
                "clone",
                "--depth",
                "1",
                "--no-tags",
                "--no-checkout",
                &url,
                checkout_name,
            ],
        )?;
        run_git(
            checkout_root,
            &["fetch", "--depth", "1", "origin", source.fetch_target()],
        )?;
        run_git(checkout_root, &["checkout", "--detach", "FETCH_HEAD"])?;
    }

    refreshed
        .lock()
        .expect("theme refresh lock poisoned")
        .insert(checkout_root.to_path_buf());
    Ok(())
}

fn run_git(checkout_root: &Path, arguments: &[&str]) -> Result<()> {
    let checkout = external_path(checkout_root);
    let mut complete = vec!["-C", &*checkout];
    complete.extend_from_slice(arguments);
    run_git_at(checkout_root, &complete)
}

fn external_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = value.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        value.into_owned()
    }
}

fn run_git_at(working_directory: &Path, arguments: &[&str]) -> Result<()> {
    let status = crate::process_tree::quiet(&mut Command::new("git"))
        .args(arguments)
        .current_dir(working_directory)
        .status()
        .with_context(|| format!("failed to launch git {}", arguments.join(" ")))?;
    if !status.success() {
        bail!("git {} exited with {status}", arguments.join(" "));
    }
    Ok(())
}

fn git_output(checkout_root: &Path, arguments: &[&str]) -> Result<String> {
    let output = crate::process_tree::quiet(&mut Command::new("git"))
        .arg("-C")
        .arg(checkout_root)
        .args(arguments)
        .output()
        .with_context(|| format!("failed to launch git {}", arguments.join(" ")))?;
    if !output.status.success() {
        bail!("git {} exited with {}", arguments.join(" "), output.status);
    }
    Ok(String::from_utf8(output.stdout)
        .context("git returned non-UTF-8 output")?
        .trim()
        .to_owned())
}

fn runtime_theme_files(checkout_root: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for directory in ["_layouts", "_includes", "_sass", "_data", "assets"] {
        let root = checkout_root.join(directory);
        if root.is_dir() {
            collect_files(checkout_root, &root, &mut files)?;
        }
    }
    files.sort();
    Ok(files)
}

fn collect_files(root: &Path, directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(directory)
        .with_context(|| format!("failed to read theme directory {}", directory.display()))?
    {
        let entry =
            entry.with_context(|| format!("failed to read entry in {}", directory.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", path.display()))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_files(root, &path, files)?;
        } else if file_type.is_file() {
            files.push(
                path.strip_prefix(root)
                    .with_context(|| format!("{} is outside {}", path.display(), root.display()))?
                    .to_path_buf(),
            );
        }
    }
    Ok(())
}

fn clear_overlay(
    rendered_root: &Path,
    manifest_path: &Path,
    managed_paths: &HashSet<PathBuf>,
) -> Result<()> {
    for relative in read_manifest(manifest_path)? {
        if managed_paths.contains(&relative) {
            continue;
        }
        let destination = checked_join(rendered_root, &relative)?;
        if destination.is_file() {
            fs::remove_file(&destination).with_context(|| {
                format!(
                    "failed to remove previous theme file {}",
                    destination.display()
                )
            })?;
            remove_empty_parents(destination.parent(), rendered_root)?;
        }
    }
    write_manifest(manifest_path, &HashSet::new())
}

fn read_manifest(path: &Path) -> Result<HashSet<PathBuf>> {
    if !path.is_file() {
        return Ok(HashSet::new());
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read theme manifest {}", path.display()))?;
    let mut files = HashSet::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let relative = PathBuf::from(line.replace('/', std::path::MAIN_SEPARATOR_STR));
        validate_relative(&relative)?;
        files.insert(relative);
    }
    Ok(files)
}

fn write_manifest(path: &Path, files: &HashSet<PathBuf>) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("theme manifest has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let mut lines: Vec<_> = files
        .iter()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();
    lines.sort();
    let text = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    fs::write(path, text)
        .with_context(|| format!("failed to write theme manifest {}", path.display()))
}

fn checked_join(root: &Path, relative: &Path) -> Result<PathBuf> {
    validate_relative(relative)?;
    Ok(root.join(relative))
}

fn validate_relative(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("unsafe theme path: {}", path.display());
    }
    Ok(())
}

fn remove_empty_parents(mut directory: Option<&Path>, stop_at: &Path) -> Result<()> {
    while let Some(current) = directory {
        if current == stop_at || !current.starts_with(stop_at) {
            break;
        }
        match fs::remove_dir(current) {
            Ok(()) => directory = current.parent(),
            Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                directory = current.parent();
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to remove {}", current.display()));
            }
        }
    }
    Ok(())
}
