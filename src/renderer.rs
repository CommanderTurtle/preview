use anyhow::{Context, Result, bail};
use blake3::Hash;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RENDERER_SOURCE: &str = include_str!("../renderer/GenerateConfig.fsx");

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileState {
    len: u64,
    modified: Option<SystemTime>,
    hash: Hash,
}

pub type Snapshot = HashMap<PathBuf, FileState>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeKind {
    Updated,
    Deleted,
    RebuildAll,
}

#[derive(Clone, Debug)]
pub struct Change {
    pub kind: ChangeKind,
    pub path: PathBuf,
}

pub struct RenderEngine {
    dotnet: String,
    repo_root: PathBuf,
    renderer_path: PathBuf,
}

impl RenderEngine {
    pub fn create(dotnet: String, repo_root: PathBuf) -> Result<Self> {
        let renderer_path =
            std::env::temp_dir().join(format!("orc-preview-renderer-{}.fsx", std::process::id()));
        fs::write(&renderer_path, RENDERER_SOURCE).with_context(|| {
            format!(
                "failed to stage bundled renderer at {}",
                renderer_path.display()
            )
        })?;
        Ok(Self {
            dotnet,
            repo_root,
            renderer_path,
        })
    }

    pub fn render(
        &self,
        source_root: &Path,
        output_root: &Path,
        changes: &[Change],
        use_shared_strings: bool,
        sequence: u64,
        stop: &AtomicBool,
    ) -> Result<()> {
        let change_file = std::env::temp_dir().join(format!(
            "orc-preview-{}-{sequence}.changes",
            std::process::id()
        ));
        write_change_file(&change_file, changes)?;

        let result = self.run_renderer(
            source_root,
            output_root,
            &change_file,
            use_shared_strings,
            stop,
        );
        let _ = fs::remove_file(&change_file);
        result
    }

    fn run_renderer(
        &self,
        source_root: &Path,
        output_root: &Path,
        change_file: &Path,
        use_shared_strings: bool,
        stop: &AtomicBool,
    ) -> Result<()> {
        let mut command = Command::new(&self.dotnet);
        command
            .arg("fsi")
            .arg(&self.renderer_path)
            .arg("render-changes")
            .arg(source_root)
            .arg(output_root)
            .arg(change_file)
            .current_dir(&self.repo_root)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        if use_shared_strings {
            command.env("SHARED_FSHARP_OPENS", "SharedStrings");
        }

        let mut child = command
            .spawn()
            .with_context(|| format!("failed to launch .NET executable '{}'", self.dotnet))?;
        let status = wait_for_child(&mut child, stop)?;
        if !status.success() {
            bail!("ORC renderer exited with {status}");
        }
        Ok(())
    }
}

impl Drop for RenderEngine {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.renderer_path);
    }
}

pub fn scan_tree(
    source_root: &Path,
    previous: Option<&Snapshot>,
    touched: &HashSet<PathBuf>,
) -> Result<Snapshot> {
    let mut snapshot = HashMap::new();
    scan_directory(source_root, previous, touched, &mut snapshot)?;
    Ok(snapshot)
}

pub fn diff_snapshots(previous: &Snapshot, current: &Snapshot) -> Vec<Change> {
    let mut changes = Vec::new();

    for path in previous.keys() {
        if !current.contains_key(path) {
            changes.push(Change {
                kind: ChangeKind::Deleted,
                path: path.clone(),
            });
        }
    }

    for (path, state) in current {
        if previous.get(path).map(|old| &old.hash) != Some(&state.hash) {
            changes.push(Change {
                kind: ChangeKind::Updated,
                path: path.clone(),
            });
        }
    }
    changes
}

pub fn refresh_site(
    engine: &RenderEngine,
    source_root: &Path,
    site_output: &Path,
    state_root: &Path,
    state_key: &str,
    use_shared_strings: bool,
    sequence: u64,
    stop: &AtomicBool,
) -> Result<()> {
    let staging_parent = state_root.join("staging");
    fs::create_dir_all(&staging_parent)
        .with_context(|| format!("failed to create {}", staging_parent.display()))?;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staging = staging_parent.join(format!("{state_key}-{}-{nonce}", std::process::id()));
    fs::create_dir(&staging)
        .with_context(|| format!("failed to create staging tree {}", staging.display()))?;

    let result = (|| {
        engine.render(
            source_root,
            &staging,
            &[Change {
                kind: ChangeKind::RebuildAll,
                path: source_root.to_path_buf(),
            }],
            use_shared_strings,
            sequence,
            stop,
        )?;

        fs::create_dir_all(site_output)
            .with_context(|| format!("failed to create {}", site_output.display()))?;

        let new_files = list_relative_files(&staging)?;
        let manifest_path = manifest_path(state_root, state_key);
        let old_files = read_manifest(&manifest_path)?;

        for relative in old_files.difference(&new_files) {
            let stale = checked_join(site_output, relative)?;
            if stale.is_file() {
                fs::remove_file(&stale)
                    .with_context(|| format!("failed to remove stale file {}", stale.display()))?;
                remove_empty_parents(stale.parent(), site_output)?;
            }
        }

        for relative in &new_files {
            let source = checked_join(&staging, relative)?;
            let destination = checked_join(site_output, relative)?;
            publish_file_atomically(&source, &destination)?;
        }

        write_manifest(&manifest_path, &new_files)?;
        Ok(())
    })();

    let cleanup_result = fs::remove_dir_all(&staging)
        .with_context(|| format!("failed to remove staging tree {}", staging.display()));
    result.and(cleanup_result)
}

pub fn update_manifest_from_source(
    source_root: &Path,
    state_root: &Path,
    state_key: &str,
) -> Result<()> {
    let managed = managed_output_paths(source_root)?;
    write_manifest(&manifest_path(state_root, state_key), &managed)
}

pub fn state_key(source_folder: &str) -> String {
    source_folder
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' => '_',
            value => value,
        })
        .collect()
}

fn scan_directory(
    directory: &Path,
    previous: Option<&Snapshot>,
    touched: &HashSet<PathBuf>,
    snapshot: &mut Snapshot,
) -> Result<()> {
    for entry in fs::read_dir(directory)
        .with_context(|| format!("failed to read directory {}", directory.display()))?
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
            let name = entry.file_name();
            if !ignored_directory(&name.to_string_lossy()) {
                scan_directory(&path, previous, touched, snapshot)?;
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }

        let metadata = retry_metadata(&path)?;
        let modified = metadata.modified().ok();
        let len = metadata.len();
        let force_hash = touched
            .iter()
            .any(|event_path| path == *event_path || path.starts_with(event_path));

        let state = match previous.and_then(|old| old.get(&path)) {
            Some(old) if !force_hash && old.len == len && old.modified == modified => old.clone(),
            _ => FileState {
                len,
                modified,
                hash: retry_hash(&path)?,
            },
        };
        snapshot.insert(path, state);
    }
    Ok(())
}

fn ignored_directory(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".git"
            | ".github"
            | ".venv"
            | ".sass-cache"
            | ".jekyll-cache"
            | ".cache"
            | ".deploy"
            | "bin"
            | "obj"
            | "target"
            | "node_modules"
            | "site"
            | "_site"
            | "dist"
            | "public"
            | "output"
    )
}

fn ignored_literal_file(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".gitignore" | ".gitattributes" | ".nojekyll" | "cname"
    )
}

pub fn managed_output_paths(source_root: &Path) -> Result<HashSet<PathBuf>> {
    let mut paths = HashSet::new();
    collect_managed_paths(source_root, source_root, &mut paths)?;
    Ok(paths)
}

fn collect_managed_paths(
    source_root: &Path,
    directory: &Path,
    paths: &mut HashSet<PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(directory)
        .with_context(|| format!("failed to read directory {}", directory.display()))?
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
            if !ignored_directory(&entry.file_name().to_string_lossy()) {
                collect_managed_paths(source_root, &path, paths)?;
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }

        let relative = path
            .strip_prefix(source_root)
            .with_context(|| format!("{} is outside {}", path.display(), source_root.display()))?;
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };

        if path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("fs"))
        {
            if let Some(target) = wrapper_target(name)? {
                paths.insert(
                    relative
                        .parent()
                        .unwrap_or_else(|| Path::new(""))
                        .join(target),
                );
            }
        } else if !ignored_literal_file(name) {
            paths.insert(relative.to_path_buf());
        }
    }
    Ok(())
}

fn wrapper_target(file_name: &str) -> Result<Option<String>> {
    let lower = file_name.to_ascii_lowercase();
    let direct = match lower.as_str() {
        "index.fs" => Some("index.html".to_owned()),
        "indexmd.fs" => Some("index.md".to_owned()),
        "zensical.fs" => Some("zensical.toml".to_owned()),
        "pyproject.fs" => Some("pyproject.toml".to_owned()),
        "mkdocs.fs" => Some("mkdocs.yml".to_owned()),
        _ => None,
    };
    if direct.is_some() {
        return Ok(direct);
    }

    static WRAPPER: OnceLock<Regex> = OnceLock::new();
    let expression = WRAPPER.get_or_init(|| {
        Regex::new(r"(?i)^sharp(?<extension>[a-z0-9]+)-(?<name>.+)\.fs$")
            .expect("wrapper expression is valid")
    });
    let Some(captures) = expression.captures(file_name) else {
        return Ok(None);
    };
    let extension = captures["extension"].to_ascii_lowercase();
    if matches!(extension.as_str(), "bin" | "file" | "raw" | "none") {
        bail!(
            "unsupported ORC wrapper 'sharp{}-' in {}",
            extension,
            file_name
        );
    }
    Ok(Some(format!("{}.{}", &captures["name"], extension)))
}

fn manifest_path(state_root: &Path, state_key: &str) -> PathBuf {
    state_root
        .join("manifests")
        .join(format!("{state_key}.txt"))
}

fn read_manifest(path: &Path) -> Result<HashSet<PathBuf>> {
    if !path.is_file() {
        return Ok(HashSet::new());
    }
    let text = fs::read_to_string(path)
        .with_context(|| format!("failed to read manifest {}", path.display()))?;
    let mut files = HashSet::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let relative = PathBuf::from(line.replace('/', std::path::MAIN_SEPARATOR_STR));
        validate_relative(&relative)?;
        files.insert(relative);
    }
    Ok(files)
}

fn write_manifest(path: &Path, files: &HashSet<PathBuf>) -> Result<()> {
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
    write_text_atomically(path, &text)
}

fn list_relative_files(root: &Path) -> Result<HashSet<PathBuf>> {
    let mut files = HashSet::new();
    list_relative_files_recursive(root, root, &mut files)?;
    Ok(files)
}

fn list_relative_files_recursive(
    root: &Path,
    directory: &Path,
    files: &mut HashSet<PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(directory)
        .with_context(|| format!("failed to read directory {}", directory.display()))?
    {
        let entry =
            entry.with_context(|| format!("failed to read entry in {}", directory.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect {}", path.display()))?;
        if file_type.is_dir() {
            list_relative_files_recursive(root, &path, files)?;
        } else if file_type.is_file() {
            files.insert(
                path.strip_prefix(root)
                    .with_context(|| format!("{} is outside {}", path.display(), root.display()))?
                    .to_path_buf(),
            );
        }
    }
    Ok(())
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
        bail!("unsafe managed output path: {}", path.display());
    }
    Ok(())
}

fn publish_file_atomically(source: &Path, destination: &Path) -> Result<()> {
    let parent = destination
        .parent()
        .with_context(|| format!("destination has no parent: {}", destination.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let file_name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let temporary = parent.join(format!(
        ".{file_name}.orc-preview-{}-{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::copy(source, &temporary).with_context(|| {
        format!(
            "failed to stage {} as {}",
            source.display(),
            temporary.display()
        )
    })?;
    fs::rename(&temporary, destination)
        .or_else(|rename_error| {
            if destination.is_file() {
                fs::remove_file(destination)?;
                fs::rename(&temporary, destination)
            } else {
                Err(rename_error)
            }
        })
        .with_context(|| format!("failed to publish {}", destination.display()))
}

fn write_text_atomically(path: &Path, text: &str) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let temporary = parent.join(format!(
        ".{}.orc-preview-{}.tmp",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("state"),
        std::process::id()
    ));
    fs::write(&temporary, text)
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    fs::rename(&temporary, path)
        .or_else(|rename_error| {
            if path.is_file() {
                fs::remove_file(path)?;
                fs::rename(&temporary, path)
            } else {
                Err(rename_error)
            }
        })
        .with_context(|| format!("failed to publish {}", path.display()))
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

fn retry_metadata(path: &Path) -> Result<fs::Metadata> {
    let mut last_error = None;
    for _ in 0..5 {
        match fs::metadata(path) {
            Ok(metadata) => return Ok(metadata),
            Err(error) => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    Err(last_error.expect("at least one metadata attempt"))
        .with_context(|| format!("file did not settle: {}", path.display()))
}

fn retry_hash(path: &Path) -> Result<Hash> {
    let mut last_error = None;
    for _ in 0..5 {
        match hash_file(path) {
            Ok(hash) => return Ok(hash),
            Err(error) => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    Err(last_error.expect("at least one hash attempt"))
        .with_context(|| format!("file could not be read after settling: {}", path.display()))
}

fn hash_file(path: &Path) -> std::io::Result<Hash> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; 1024 * 1024];

    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize())
}

fn write_change_file(path: &Path, changes: &[Change]) -> Result<()> {
    let mut file =
        File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
    for change in changes {
        let path_text = change.path.to_string_lossy();
        if path_text.contains(['\t', '\r', '\n']) {
            bail!("preview paths cannot contain tabs or newlines: {path_text}");
        }
        let kind = match change.kind {
            ChangeKind::Updated => 'U',
            ChangeKind::Deleted => 'D',
            ChangeKind::RebuildAll => 'A',
        };
        writeln!(file, "{kind}\t{path_text}")?;
    }
    Ok(())
}

fn wait_for_child(child: &mut Child, stop: &AtomicBool) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait().context("failed to poll ORC renderer")? {
            return Ok(status);
        }
        if stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            return child.wait().context("failed to stop ORC renderer");
        }
        thread::sleep(Duration::from_millis(50));
    }
}
