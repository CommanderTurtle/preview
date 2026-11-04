use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Site {
    pub enabled: bool,
    pub label: String,
    pub source: String,
    pub port: u16,
}
#[derive(Clone, Debug)]
pub struct Settings {
    pub file: PathBuf,
    pub root: PathBuf,
    pub repo: String,
    pub cache: String,
    pub output: String,
    pub dotnet: String,
    pub powershell: String,
    pub settle: u64,
    pub sites: Vec<Site>,
}

fn parse(text: &str) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .with_context(|| format!("Invalid config line {}", index + 1))?;
        let key = key.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            bail!("Invalid config key on line {}", index + 1);
        }
        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        values.insert(key.to_owned(), value.to_owned());
    }
    Ok(values)
}

pub fn config_file(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir()
        && cwd.join(".env.example").is_file()
    {
        return cwd.join(".env");
    }
    let exe = std::env::current_exe().unwrap_or_default();
    for parent in exe.ancestors().skip(1).take(4) {
        if parent.join(".env.example").is_file() {
            return parent.join(".env");
        }
    }
    exe.parent().unwrap_or(Path::new(".")).join(".env")
}

/// Lexically flatten `.`/`..` so two spellings of one directory compare equal.
fn normalized(path: &Path) -> PathBuf {
    let mut parts: Vec<Component<'_>> = Vec::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if matches!(parts.last(), Some(Component::Normal(_))) => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.iter().collect()
}

/// Keep a resolved checkout in the style the user wrote it: relative to the
/// settings file whenever the two share a directory chain.
fn relative_from(base: &Path, target: &Path) -> String {
    let (Ok(base), Ok(target)) = (std::path::absolute(base), std::path::absolute(target)) else {
        return target.display().to_string();
    };
    let base = normalized(&base);
    let target = normalized(&target);
    let base_parts: Vec<_> = base.components().collect();
    let target_parts: Vec<_> = target.components().collect();
    let shared = base_parts
        .iter()
        .zip(target_parts.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let ups = base_parts.len() - shared;
    if ups == 0 && base_parts.first() == Some(&Component::RootDir) {
        return target.display().to_string();
    }
    let mut parts: Vec<std::ffi::OsString> = vec![std::ffi::OsString::from(".."); ups];
    parts.extend(
        target_parts[shared..]
            .iter()
            .map(|part| part.as_os_str().to_os_string()),
    );
    if parts.is_empty() {
        ".".to_owned()
    } else {
        PathBuf::from_iter(parts).display().to_string()
    }
}

impl Settings {
    pub fn load(file: PathBuf) -> Result<Self> {
        let text = if file.is_file() {
            fs::read_to_string(&file).context("read dashboard config")?
        } else {
            include_str!("../.env.example").to_owned()
        };
        Self::from_text(file, &text)
    }

    fn from_text(file: PathBuf, text: &str) -> Result<Self> {
        let values = parse(text)?;
        let defaults = parse(include_str!("../.env.example"))?;
        let get = |key: &str| {
            values
                .get(key)
                .or_else(|| defaults.get(key))
                .cloned()
                .unwrap_or_default()
        };
        let mut sites = Vec::new();
        for (key, value) in &values {
            if let Some(label) = key.strip_prefix("ORC_SITE_") {
                let (source, port) = value
                    .rsplit_once(':')
                    .with_context(|| format!("{key} expects SourceFolder:PORT"))?;
                sites.push(Site {
                    enabled: true,
                    label: label.into(),
                    source: source.trim().trim_start_matches('/').into(),
                    port: port
                        .parse()
                        .with_context(|| format!("Invalid port in {key}"))?,
                });
            }
        }
        let root = file.parent().unwrap_or(Path::new(".")).to_path_buf();
        let repo = {
            let configured = get("ORC_REPOSITORY");
            if configured.trim().is_empty() {
                configured
            } else {
                let path = PathBuf::from(&configured);
                let base = if path.is_absolute() {
                    PathBuf::from("/")
                } else {
                    root.clone()
                };
                let resolved = crate::deploy::resolve_checkout(&base.join(&configured));
                if resolved == base.join(&configured) {
                    configured
                } else {
                    relative_from(&base, &resolved)
                }
            }
        };
        Ok(Self {
            root,
            file,
            repo,
            cache: get("ORC_CACHE"),
            output: get("ORC_OUTPUT"),
            dotnet: get("ORC_DOTNET"),
            powershell: get("ORC_POWERSHELL"),
            settle: get("ORC_SETTLE_MS")
                .parse()
                .context("ORC_SETTLE_MS must be an integer")?,
            sites,
        })
    }

    pub fn path(&self, value: &str) -> PathBuf {
        let path = PathBuf::from(value);
        if path.is_absolute() {
            path
        } else {
            self.root.join(path)
        }
    }

    pub fn validate(&self) -> Result<()> {
        let repo = self.path(&self.repo);
        let deployments = crate::deploy::discover(&repo)?;
        let names: HashSet<_> = deployments
            .iter()
            .map(|d| d.source_folder.as_str())
            .collect();
        if !repo.join("GenerateConfig.fsx").is_file() {
            bail!("Select a complete ORC checkout containing GenerateConfig.fsx.");
        }
        let selected: Vec<_> = self.sites.iter().filter(|s| s.enabled).collect();
        if selected.is_empty() {
            bail!("Select at least one site.");
        }
        let mut ports = HashSet::new();
        let mut sources = HashSet::new();
        for site in selected {
            if !names.contains(site.source.as_str()) {
                bail!(
                    "No deployment found for {}. Use Discover sites after changing the repository.",
                    site.source
                );
            }
            if site.port == 0 || !ports.insert(site.port) {
                bail!("Ports must be nonzero and unique.");
            }
            if !sources.insert(&site.source) {
                bail!("Duplicate site: {}", site.source);
            }
        }
        Ok(())
    }

    pub fn arguments(&self, output: &Path) -> Vec<String> {
        let mut args = vec![
            "--managed".into(),
            "--orc-dir".into(),
            self.path(&self.repo).display().to_string(),
            "--sites".into(),
            self.sites
                .iter()
                .filter(|s| s.enabled)
                .map(|s| format!("{}={}", s.source, s.port))
                .collect::<Vec<_>>()
                .join(","),
            "--output".into(),
            output.display().to_string(),
            "--settle-ms".into(),
            self.settle.to_string(),
            "--dotnet".into(),
            self.dotnet.clone(),
            "--powershell".into(),
            self.powershell.clone(),
        ];
        if !self.cache.trim().is_empty() {
            args.extend([
                "--cache".into(),
                self.path(&self.cache).display().to_string(),
            ]);
        }
        args
    }

    pub fn save(&self) -> Result<()> {
        for value in [
            &self.repo,
            &self.cache,
            &self.output,
            &self.dotnet,
            &self.powershell,
        ] {
            if value.contains(['\r', '\n']) {
                bail!("Configuration values cannot contain newlines.");
            }
        }
        let existing = if self.file.exists() {
            fs::read_to_string(&self.file)?
        } else {
            String::new()
        };
        let keys = [
            "ORC_REPOSITORY",
            "ORC_CACHE",
            "ORC_OUTPUT",
            "ORC_DOTNET",
            "ORC_POWERSHELL",
            "ORC_SETTLE_MS",
        ];
        // Preserve unknown settings/comments. Never evaluate the .env as a shell.
        let mut text = existing
            .lines()
            .filter(|line| {
                let key = line
                    .split_once('=')
                    .map(|(key, _)| key.trim())
                    .unwrap_or("");
                !keys.contains(&key) && !key.starts_with("ORC_SITE_")
            })
            .collect::<Vec<_>>()
            .join("\n");
        text.push_str(&format!("\nORC_REPOSITORY={}\nORC_CACHE={}\nORC_OUTPUT={}\nORC_DOTNET={}\nORC_POWERSHELL={}\nORC_SETTLE_MS={}\n",
            self.repo, self.cache, self.output, self.dotnet, self.powershell, self.settle));
        for (index, site) in self.sites.iter().filter(|s| s.enabled).enumerate() {
            if site.source.contains(['\r', '\n', ':', '=']) {
                bail!("Invalid source folder: {}", site.source);
            }
            let label = if site
                .label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && !site.label.is_empty()
            {
                site.label.clone()
            } else {
                format!("SITE_{index}")
            };
            text.push_str(&format!("ORC_SITE_{label}={}:{}\n", site.source, site.port));
        }
        fs::write(&self.file, text).with_context(|| format!("save {}", self.file.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_and_paths_preserve_spaces() {
        let settings = Settings::from_text(
            PathBuf::from("/preview folder/.env"),
            include_str!("../.env.example"),
        )
        .unwrap();
        assert_eq!(settings.sites.len(), 7);
        assert_eq!(
            settings
                .sites
                .iter()
                .find(|s| s.source == "docs")
                .unwrap()
                .port,
            4222
        );
        assert!(settings.path(&settings.repo).starts_with("/preview folder"));
        let args = settings.arguments(Path::new("/output folder"));
        assert!(args.contains(&"/output folder".to_owned()));
        assert!(!args.contains(&"--cache".to_owned()));
    }
    #[test]
    fn explicit_sites_do_not_silently_reenable_defaults() {
        let settings = Settings::from_text(
            PathBuf::from(".env"),
            "ORC_SITE_DOCS=docs:4222\nORC_CACHE=\"cache folder\"\n",
        )
        .unwrap();
        assert_eq!(settings.sites.len(), 1);
        assert_eq!(settings.cache, "cache folder");
        assert!(Settings::from_text(PathBuf::from(".env"), "ORC_SITE_DOCS=docs:bad").is_err());
        assert!(Settings::from_text(PathBuf::from(".env"), "not an env").is_err());
    }

    #[test]
    fn mislocated_checkout_setting_resolves_to_the_real_clone() {
        let fixture = crate::PreviewOutput::create(None).unwrap();
        let preview = fixture.path.join("preview");
        let clone = fixture.path.join("orc");
        fs::create_dir_all(preview.join(".github").join("config")).unwrap();
        fs::create_dir_all(clone.join(".github").join("config")).unwrap();
        fs::write(clone.join("GenerateConfig.fsx"), "").unwrap();

        // The checked-in default names a nested clone; a sibling clone is used
        // instead, and the settings value keeps the relative style it was written in.
        let file = preview.join(".env");
        fs::write(
            &file,
            "ORC_REPOSITORY=../orc/orc\nORC_SITE_DOCS=docs:4222\n",
        )
        .unwrap();
        let settings = Settings::load(file.clone()).unwrap();
        assert_eq!(settings.repo, "../orc");
        assert_eq!(
            normalized(&settings.path(&settings.repo)),
            normalized(&clone)
        );

        // An explicit complete path is never rewritten.
        fs::write(&file, "ORC_REPOSITORY=../orc\nORC_SITE_DOCS=docs:4222\n").unwrap();
        assert_eq!(Settings::load(file.clone()).unwrap().repo, "../orc");

        // Nothing complete anywhere: the requested path survives for the error text.
        fs::write(
            &file,
            "ORC_REPOSITORY=../missing/orc\nORC_SITE_DOCS=docs:4222\n",
        )
        .unwrap();
        assert_eq!(Settings::load(file).unwrap().repo, "../missing/orc");
    }

    #[test]
    fn save_roundtrips_selections_and_preserves_unrelated_settings() {
        let fixture = crate::PreviewOutput::create(None).unwrap();
        let file = fixture.path.join(".env");
        fs::write(&file, "# Keep this note\nCUSTOM_KEY=keep me\nORC_SITE_DOCS=docs:4222\nORC_SITE_BLOG=blog:4111\n").unwrap();
        let mut settings = Settings::load(file.clone()).unwrap();
        settings.repo = "repo with spaces".into();
        settings.cache = "cache with spaces".into();
        settings
            .sites
            .iter_mut()
            .find(|s| s.source == "blog")
            .unwrap()
            .enabled = false;
        settings.save().unwrap();
        let written = fs::read_to_string(&file).unwrap();
        assert!(written.contains("# Keep this note\nCUSTOM_KEY=keep me"));
        let loaded = Settings::load(file.clone()).unwrap();
        assert_eq!(loaded.repo, settings.repo);
        assert_eq!(loaded.cache, settings.cache);
        assert_eq!(loaded.sites.len(), 1);
        assert_eq!(loaded.sites[0].source, "docs");
        settings.repo = "bad\nORC_SITE_EXTRA=oops:5555".into();
        assert!(settings.save().is_err());
        assert_eq!(fs::read_to_string(file).unwrap(), written);
    }
}
