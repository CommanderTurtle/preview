use crate::deploy::{Deployment, Framework};
use crate::themes::ThemeConfigMode;
use anyhow::{Context, Result, bail};
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

const GITHUB_PAGES_COMPAT: &str = include_str!("../runtime/github_pages_compat.rb");
/// Ruby 3.4 stopped loading these gems from the standard library, and every
/// Jekyll release still resolves liquid 4, which requires bigdecimal at load
/// time. A preview bundle is isolated by BUNDLE_PATH, so the interpreter's own
/// copy cannot satisfy that require and the server dies before it prints a URL.
const REMOVED_DEFAULT_GEMS: [&str; 2] = ["bigdecimal", "csv"];

fn removed_default_gems_declaration(gems: &[&str]) -> String {
    let mut declaration = String::from(
        "# Formerly default gems that Ruby 3.4 and newer no longer load on their own.\n",
    );
    for gem in gems {
        declaration.push_str(&format!(
            "gem \"{gem}\" if Gem::Version.new(RUBY_VERSION) >= Gem::Version.new(\"3.4\")\n"
        ));
    }
    declaration
}

#[cfg(all(test, windows))]
mod lifecycle_tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    #[test]
    fn stopping_reaps_descendants_even_after_parent_shell_exits() {
        let fixture = crate::PreviewOutput::create(None).unwrap();
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let server = fixture.path.join("listener.ps1");
        fs::write(&server, format!(
            "$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,{port})\n$listener.Start()\nwhile ($true) {{ Start-Sleep -Milliseconds 100 }}")).unwrap();
        let parent = fixture.path.join("parent.ps1");
        fs::write(&parent, format!(
            "$exe = (Get-Process -Id $PID).Path\nStart-Process -FilePath $exe -WindowStyle Hidden -ArgumentList '-NoProfile -File \"{}\"'\nexit 0",
            external_path(&server))).unwrap();
        let mut process =
            ServerProcess::launch_mode("powershell.exe", "test-only", &parent, true).unwrap();
        let until = Instant::now() + Duration::from_secs(12);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < until, "fixture listener did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        while process.exited().unwrap().is_none() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(50));
        }
        process.stop();
        process.stop(); // idempotent, including an already-exited parent
        let until = Instant::now() + Duration::from_secs(3);
        while TcpListener::bind(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < until, "descendant retained port {port}");
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    #[test]
    fn dropping_running_server_releases_its_port() {
        let fixture = crate::PreviewOutput::create(None).unwrap();
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let script = fixture.path.join("listener with spaces.ps1");
        fs::write(&script, format!(
            "$l = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback,{port})\n$l.Start()\nWrite-Output 'fixture ready'\nwhile ($true) {{ Start-Sleep -Milliseconds 100 }}")).unwrap();
        let process =
            ServerProcess::launch_mode("powershell.exe", "drop-test", &script, true).unwrap();
        let until = Instant::now() + Duration::from_secs(12);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(process);
        assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
    }
}

pub struct ServerSpec {
    pub deployment: Deployment,
    pub framework: Framework,
    pub site_root: PathBuf,
    pub port: u16,
    pub livereload_port: u16,
    pub github_owner: Option<String>,
    pub theme_config_mode: Option<ThemeConfigMode>,
}

pub struct ServerProcess {
    child: Child,
    tree: Option<crate::process_tree::ProcessTree>,
}

impl ServerProcess {
    pub fn launch_mode(powershell: &str, site: &str, script: &Path, managed: bool) -> Result<Self> {
        use std::io::Write;
        use std::process::Stdio;
        let mut command = Command::new(powershell);
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
        ]);
        if managed {
            command
                .arg("$null = [Console]::ReadLine(); & $env:ORC_PREVIEW_SCRIPT; exit $LASTEXITCODE")
                .env("ORC_PREVIEW_MANAGED", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        } else {
            #[cfg(windows)]
            command.arg(
                "$null = [Console]::ReadLine(); \
                 $argumentLine = '-NoLogo -NoProfile -NoExit -ExecutionPolicy Bypass -File \"' + $env:ORC_PREVIEW_SCRIPT.Replace('\"', '\\\"') + '\"'; \
                 $server = Start-Process -FilePath $env:ORC_PREVIEW_POWERSHELL -ArgumentList $argumentLine -WindowStyle Normal -PassThru; \
                 $server.WaitForExit(); exit $server.ExitCode");
            #[cfg(not(windows))]
            command.arg(
                "$null = [Console]::ReadLine(); & $env:ORC_PREVIEW_SCRIPT; exit $LASTEXITCODE",
            );
        }
        command
            .env("ORC_PREVIEW_SCRIPT", external_path(script))
            .env("ORC_PREVIEW_POWERSHELL", powershell)
            .stdin(Stdio::piped());
        crate::process_tree::quiet(&mut command);
        crate::process_tree::group(&mut command);
        let mut child = command
            .spawn()
            .with_context(|| format!("failed to launch {site} with '{powershell}'"))?;
        let tree = match crate::process_tree::ProcessTree::attach(&child) {
            Ok(tree) => tree,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let mut process = Self {
            child,
            tree: Some(tree),
        };
        if managed {
            for pipe in [
                process
                    .child
                    .stdout
                    .take()
                    .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
                process
                    .child
                    .stderr
                    .take()
                    .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
            ]
            .into_iter()
            .flatten()
            {
                let name = site.to_owned();
                std::thread::spawn(move || {
                    crate::managed::lines(pipe, |text| {
                        crate::managed::emit(crate::managed::Event::Log {
                            site: name.clone(),
                            text,
                        });
                    })
                });
            }
        }
        process
            .child
            .stdin
            .take()
            .context("server input unavailable")?
            .write_all(b"run\n")?;
        Ok(process)
    }

    pub fn exited(&mut self) -> Result<Option<std::process::ExitStatus>> {
        self.child.try_wait().context("poll framework process")
    }

    pub fn stop(&mut self) {
        // Kill the owned tree even if the shell has already exited.
        if let Some(tree) = self.tree.take() {
            tree.terminate();
        }
        let _ = self.child.wait();
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn prepare_launch_script(
    spec: &ServerSpec,
    state_root: &Path,
    cache_root: &Path,
) -> Result<PathBuf> {
    let state_key = crate::renderer::state_key(&spec.deployment.source_folder);
    let launch_root = state_root.join("launch");
    let config_root = state_root.join("config");
    fs::create_dir_all(&launch_root)
        .with_context(|| format!("failed to create {}", launch_root.display()))?;
    fs::create_dir_all(&config_root)
        .with_context(|| format!("failed to create {}", config_root.display()))?;

    let preview_config = config_root.join(format!("{state_key}.yml"));
    if matches!(spec.framework, Framework::Jekyll | Framework::GitHubPages) {
        let mut config = format!(
            "url: \"http://127.0.0.1:{}\"\nbaseurl: \"\"\nhost: \"0.0.0.0\"\nport: {}\nlivereload: true\n",
            spec.port, spec.port
        );
        if spec.theme_config_mode == Some(ThemeConfigMode::DefaultPages) {
            config.push_str(
                "# The current default theme checkout is staged beneath ORC output.\ntheme: jekyll-theme-primer\n",
            );
        }
        fs::write(&preview_config, config).with_context(|| {
            format!(
                "failed to write Jekyll preview configuration {}",
                preview_config.display()
            )
        })?;
    }

    let github_pages_gemfile = state_root.join("github-pages").join("Gemfile");
    let github_pages_compat = state_root
        .join("github-pages")
        .join("github_pages_compat.rb");
    if spec.framework == Framework::GitHubPages {
        let parent = github_pages_gemfile
            .parent()
            .context("GitHub Pages Gemfile has no parent")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
        fs::write(
            &github_pages_gemfile,
            &format!(
                "source \"https://rubygems.org\"\n\ngem \"github-pages\", group: :jekyll_plugins\ngem \"webrick\", \"~> 1.8\"\n{defaults}\n",
                defaults = removed_default_gems_declaration(&REMOVED_DEFAULT_GEMS),
            ),
        )
        .with_context(|| {
            format!(
                "failed to write GitHub Pages Gemfile {}",
                github_pages_gemfile.display()
            )
        })?;
        fs::write(&github_pages_compat, GITHUB_PAGES_COMPAT).with_context(|| {
            format!(
                "failed to write GitHub Pages compatibility shim {}",
                github_pages_compat.display()
            )
        })?;
    }

    let jekyll_gemfile = if spec.framework == Framework::Jekyll {
        jekyll_gemfile_override(&spec.site_root)?
    } else {
        None
    };

    let source_config = jekyll_config_path(&spec.site_root);
    let launch_source_config = if spec.theme_config_mode == Some(ThemeConfigMode::RemoteTheme) {
        let source_config = source_config
            .as_deref()
            .context("remote theme selection has no Jekyll configuration")?;
        let sanitized = config_root.join(format!("{state_key}-source.yml"));
        write_remote_theme_free_config(source_config, &sanitized)?;
        Some(sanitized)
    } else {
        source_config
    };

    let script = build_script(
        spec,
        cache_root,
        &state_key,
        &preview_config,
        &github_pages_gemfile,
        &github_pages_compat,
        launch_source_config.as_deref(),
        jekyll_gemfile.as_deref(),
    )?;
    let script_path = launch_root.join(format!("{state_key}.ps1"));
    fs::write(&script_path, script)
        .with_context(|| format!("failed to write {}", script_path.display()))?;
    Ok(script_path)
}

fn build_script(
    spec: &ServerSpec,
    cache_root: &Path,
    state_key: &str,
    preview_config: &Path,
    github_pages_gemfile: &Path,
    github_pages_compat: &Path,
    source_config: Option<&Path>,
    jekyll_gemfile: Option<&Path>,
) -> Result<String> {
    let site = ps_quote(&spec.deployment.source_folder);
    let title = ps_quote(&format!(
        "ORC preview: {} ({})",
        spec.deployment.source_folder,
        spec.framework.label()
    ));
    let site_root = ps_quote_path(&spec.site_root);
    let preview_config = external_path(preview_config);
    let jekyll_bundle_path =
        ps_quote_path(&cache_root.join("bundle").join("jekyll").join(state_key));
    let jekyll_bundle_lock =
        ps_quote_path(&cache_root.join(format!("jekyll-{state_key}-install.lock")));
    let github_pages_bundle_path = ps_quote_path(&cache_root.join("bundle").join("github-pages"));
    let github_pages_bundle_lock = ps_quote_path(&cache_root.join("github-pages-install.lock"));

    let mut lines = vec![
        "$ErrorActionPreference = 'Stop'".to_owned(),
        "$PSNativeCommandUseErrorActionPreference = $false".to_owned(),
        "$persistedPath = @([Environment]::GetEnvironmentVariable('Path', 'Machine'), [Environment]::GetEnvironmentVariable('Path', 'User'), $env:Path) | Where-Object { -not [String]::IsNullOrWhiteSpace($_) }".to_owned(),
        "$env:Path = $persistedPath -join [IO.Path]::PathSeparator".to_owned(),
        format!("$Host.UI.RawUI.WindowTitle = '{title}'"),
        format!("Set-Location -LiteralPath '{site_root}'"),
        format!("Write-Host 'ORC preview: {site}' -ForegroundColor Cyan"),
        format!(
            "Write-Host 'Framework: {}  URL: http://127.0.0.1:{}'",
            spec.framework.label(),
            spec.port
        ),
        "Write-Host ''".to_owned(),
        "try {".to_owned(),
    ];

    match spec.framework {
        Framework::Netdocs => {
            let tool_root = ps_quote_path(&cache_root.join("netdocs"));
            let tool_lock = ps_quote_path(&cache_root.join("netdocs-install.lock"));
            lines.extend([
                format!("    $toolRoot = '{tool_root}'"),
                format!("    $toolLockPath = '{tool_lock}'"),
                "    New-Item -ItemType Directory -Force -Path $toolRoot | Out-Null"
                    .to_owned(),
                "    $runningOnWindows = $env:OS -eq 'Windows_NT'".to_owned(),
                "    if ($runningOnWindows) {".to_owned(),
                "        $netdocs = Join-Path $toolRoot 'netdocs.exe'".to_owned(),
                "    }".to_owned(),
                "    elseif ([Runtime.InteropServices.RuntimeInformation]::IsOSPlatform([Runtime.InteropServices.OSPlatform]::Linux)) {".to_owned(),
                "        $netdocs = Join-Path $toolRoot 'netdocs'".to_owned(),
                "    }".to_owned(),
                "    else { throw 'The automatic Netdocs preview currently supports Windows x64 and Linux x64.' }".to_owned(),
                "    $versionFile = Join-Path $toolRoot 'version.txt'".to_owned(),
                "    $toolLock = $null".to_owned(),
                "    while ($null -eq $toolLock) {".to_owned(),
                "        try {".to_owned(),
                "            $toolLock = [IO.File]::Open($toolLockPath, 'OpenOrCreate', 'ReadWrite', 'None')".to_owned(),
                "        }".to_owned(),
                "        catch [IO.IOException] { Start-Sleep -Milliseconds 250 }".to_owned(),
                "    }".to_owned(),
                "    try {".to_owned(),
                "        $release = $null".to_owned(),
                "        try {".to_owned(),
                "            $release = Invoke-RestMethod -Uri 'https://api.github.com/repos/XtremeOwnage/Netdocs/releases/latest' -Headers @{ 'User-Agent' = 'orc-preview' }".to_owned(),
                "        }".to_owned(),
                "        catch {".to_owned(),
                "            if (-not (Test-Path -LiteralPath $netdocs -PathType Leaf)) { throw }"
                    .to_owned(),
                "            Write-Host 'Latest Netdocs release could not be checked; using the cached binary.' -ForegroundColor Yellow".to_owned(),
                "        }".to_owned(),
                "        if ($null -ne $release) {".to_owned(),
                "            $version = $release.tag_name -replace '^v', ''".to_owned(),
                "            $installedVersion = if (Test-Path -LiteralPath $versionFile -PathType Leaf) { (Get-Content -LiteralPath $versionFile -Raw).Trim() } else { '' }".to_owned(),
                "            if ($installedVersion -ne $version -or -not (Test-Path -LiteralPath $netdocs -PathType Leaf)) {".to_owned(),
                "                $assetName = if ($runningOnWindows) { \"netdocs-$version-win-x64.exe\" } else { \"netdocs-$version-linux-x64\" }".to_owned(),
                "                $asset = $release.assets | Where-Object { $_.name -eq $assetName } | Select-Object -First 1".to_owned(),
                "                if ($null -eq $asset) { throw \"The latest Netdocs release does not contain $assetName.\" }".to_owned(),
                "                Write-Host \"Installing Netdocs $version for this preview...\" -ForegroundColor Cyan".to_owned(),
                "                $download = \"$netdocs.download-$PID\"".to_owned(),
                "                Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $download -UseBasicParsing".to_owned(),
                "                Move-Item -LiteralPath $download -Destination $netdocs -Force"
                    .to_owned(),
                "                if (-not $runningOnWindows) { & chmod +x $netdocs }".to_owned(),
                "                Set-Content -LiteralPath $versionFile -Value $version -NoNewline"
                    .to_owned(),
                "            }".to_owned(),
                "        }".to_owned(),
                "    }".to_owned(),
                "    finally { $toolLock.Dispose() }".to_owned(),
                format!(
                    "    & $netdocs serve --config './appsettings.json' --port {}",
                    spec.port
                ),
                "    if ($LASTEXITCODE -ne 0) { throw 'Netdocs server exited with an error.' }"
                    .to_owned(),
            ]);
        }
        Framework::Zensical => {
            let venv_root =
                ps_quote_path(&cache_root.join("zensical").join(state_key).join(".venv"));
            lines.extend([
                "    Get-Command uv -ErrorAction Stop | Out-Null".to_owned(),
                format!("    $venvRoot = '{venv_root}'"),
                "    $venvPython = if ($env:OS -eq 'Windows_NT') { Join-Path $venvRoot 'Scripts\\python.exe' } else { Join-Path $venvRoot 'bin/python' }".to_owned(),
                "    if (-not (Test-Path -LiteralPath $venvPython -PathType Leaf)) {".to_owned(),
                "        uv venv $venvRoot --python 3.12.10 --seed --managed-python".to_owned(),
                "        if ($LASTEXITCODE -ne 0) {".to_owned(),
                "            Write-Host 'Repairing the uv-managed Python 3.12.10 runtime...' -ForegroundColor Yellow".to_owned(),
                "            uv python install 3.12.10 --reinstall".to_owned(),
                "            if ($LASTEXITCODE -ne 0) { throw 'uv could not repair Python 3.12.10.' }".to_owned(),
                "            uv venv $venvRoot --python 3.12.10 --seed --managed-python".to_owned(),
                "            if ($LASTEXITCODE -ne 0) { throw 'uv venv failed after repairing Python 3.12.10.' }".to_owned(),
                "        }".to_owned(),
                "        $activate = if ($env:OS -eq 'Windows_NT') { Join-Path $venvRoot 'Scripts\\Activate.ps1' } else { Join-Path $venvRoot 'bin/activate.ps1' }".to_owned(),
                "        . $activate".to_owned(),
                "        uv pip install zensical tomli-w".to_owned(),
                "        if ($LASTEXITCODE -ne 0) { throw 'Zensical dependency installation failed.' }".to_owned(),
                "    }".to_owned(),
                "    else {".to_owned(),
                "        $activate = if ($env:OS -eq 'Windows_NT') { Join-Path $venvRoot 'Scripts\\Activate.ps1' } else { Join-Path $venvRoot 'bin/activate.ps1' }".to_owned(),
                "        . $activate".to_owned(),
                "    }".to_owned(),
                format!(
                    "    zensical serve --dev-addr 0.0.0.0:{}",
                    spec.port
                ),
                "    if ($LASTEXITCODE -ne 0) { throw 'Zensical server exited with an error.' }".to_owned(),
            ]);
        }
        Framework::Jekyll => {
            let config_argument = combined_jekyll_config(source_config, &preview_config);
            let mut arm = vec![
                "    Get-Command bundle -ErrorAction Stop | Out-Null".to_owned(),
                format!("    $env:BUNDLE_PATH = '{jekyll_bundle_path}'"),
                format!("    $bundleLockPath = '{jekyll_bundle_lock}'"),
                "    $bundleLock = $null".to_owned(),
                "    while ($null -eq $bundleLock) {".to_owned(),
                "        try {".to_owned(),
                "            $bundleLock = [IO.File]::Open($bundleLockPath, 'OpenOrCreate', 'ReadWrite', 'None')".to_owned(),
                "        }".to_owned(),
                "        catch [IO.IOException] { Start-Sleep -Milliseconds 250 }".to_owned(),
                "    }".to_owned(),
                "    try {".to_owned(),
                "        bundle check".to_owned(),
                "        if ($LASTEXITCODE -ne 0) {".to_owned(),
                "            bundle install".to_owned(),
                "            if ($LASTEXITCODE -ne 0) { throw 'bundle install failed.' }".to_owned(),
                "        }".to_owned(),
                "    }".to_owned(),
                "    finally { $bundleLock.Dispose() }".to_owned(),
                format!(
                    "    bundle exec jekyll serve --source '.' --destination '_site' --config '{}' --host 0.0.0.0 --port {} --livereload --livereload-port {}",
                    ps_quote(&config_argument),
                    spec.port,
                    spec.livereload_port
                ),
                "    if ($LASTEXITCODE -ne 0) { throw 'Jekyll server exited with an error.' }".to_owned(),
            ];
            if let Some(jekyll_gemfile) = jekyll_gemfile {
                arm.insert(
                    1,
                    format!(
                        "    $env:BUNDLE_GEMFILE = '{}'",
                        ps_quote_path(jekyll_gemfile)
                    ),
                );
            }
            lines.extend(arm);
        }
        Framework::Vite => {
            let bun_cache = ps_quote_path(&cache_root.join("bun"));
            lines.extend([
                "    Get-Command bun -ErrorAction Stop | Out-Null".to_owned(),
                format!("    $bunCache = '{bun_cache}'"),
                "    New-Item -ItemType Directory -Force -Path $bunCache | Out-Null"
                    .to_owned(),
                "    bun install --cache-dir $bunCache".to_owned(),
                "    if ($LASTEXITCODE -ne 0) { throw 'bun install failed.' }".to_owned(),
                format!(
                    "    bun run dev -- --host 0.0.0.0 --port {} --strictPort",
                    spec.port
                ),
                "    if ($LASTEXITCODE -ne 0) { throw 'Vite development server exited with an error.' }".to_owned(),
            ]);
        }
        Framework::GitHubPages => {
            let config_argument = combined_jekyll_config(source_config, &preview_config);
            let gemfile = ps_quote_path(github_pages_gemfile);
            let compatibility = ps_quote(&external_path(github_pages_compat).replace('\\', "/"));
            let owner = spec
                .github_owner
                .as_deref()
                .context("GitHub Pages preview requires a repository owner")?;
            let repository = ps_quote(&format!("{owner}/{}", spec.deployment.target_repo));
            lines.extend([
                "    Get-Command bundle -ErrorAction Stop | Out-Null".to_owned(),
                format!("    $env:BUNDLE_GEMFILE = '{gemfile}'"),
                format!("    $env:BUNDLE_PATH = '{github_pages_bundle_path}'"),
                format!("    $env:PAGES_REPO_NWO = '{repository}'"),
                format!("    $bundleLockPath = '{github_pages_bundle_lock}'"),
                "    $bundleLock = $null".to_owned(),
                "    while ($null -eq $bundleLock) {".to_owned(),
                "        try {".to_owned(),
                "            $bundleLock = [IO.File]::Open($bundleLockPath, 'OpenOrCreate', 'ReadWrite', 'None')".to_owned(),
                "        }".to_owned(),
                "        catch [IO.IOException] { Start-Sleep -Milliseconds 250 }".to_owned(),
                "    }".to_owned(),
                "    try {".to_owned(),
                "        bundle check".to_owned(),
                "        if ($LASTEXITCODE -ne 0) {".to_owned(),
                "            bundle install".to_owned(),
                "            if ($LASTEXITCODE -ne 0) { throw 'GitHub Pages bundle installation failed.' }".to_owned(),
                "        }".to_owned(),
                "    }".to_owned(),
                "    finally { $bundleLock.Dispose() }".to_owned(),
                format!(
                    "    bundle exec ruby -rgithub-pages -r'{compatibility}' -S jekyll serve --source '.' --destination '_site' --config '{}' --host 0.0.0.0 --port {} --livereload --livereload-port {}",
                    ps_quote(&config_argument),
                    spec.port,
                    spec.livereload_port
                ),
                "    if ($LASTEXITCODE -ne 0) { throw 'GitHub Pages/Jekyll server exited with an error.' }".to_owned(),
            ]);
        }
    }

    lines.extend([
        "}".to_owned(),
        "catch {".to_owned(),
        "    Write-Host ''".to_owned(),
        "    Write-Host $_ -ForegroundColor Red".to_owned(),
        "    if ($env:ORC_PREVIEW_MANAGED -eq '1') { exit 1 }".to_owned(),
        "    Write-Host 'The console is being kept open for inspection.' -ForegroundColor Yellow"
            .to_owned(),
        "}".to_owned(),
        String::new(),
    ]);
    Ok(lines.join("\r\n"))
}

#[cfg(test)]
mod ruby_compat_tests {
    use super::*;
    use crate::PreviewOutput;

    fn staged_site(fixture: &PreviewOutput, name: &str) -> PathBuf {
        let site = fixture.path.join(name);
        fs::create_dir_all(&site).unwrap();
        site
    }

    #[test]
    fn a_site_without_the_removed_gems_gains_a_preview_gemfile() {
        let fixture = PreviewOutput::create(None).unwrap();
        let site = staged_site(&fixture, "it's a blog");
        fs::write(
            site.join("Gemfile"),
            "source \"https://rubygems.org\"\ngem \"jekyll\", \"~> 4.3\"\n",
        )
        .unwrap();

        let wrapper = jekyll_gemfile_override(&site).unwrap().unwrap();
        let text = fs::read_to_string(&wrapper).unwrap();

        assert!(
            text.contains("it\\'s a blog"),
            "the site Gemfile path must survive Ruby quoting: {text}"
        );
        for gem in REMOVED_DEFAULT_GEMS {
            assert!(
                text.contains(&format!(
                    "gem \"{gem}\" if Gem::Version.new(RUBY_VERSION) >= Gem::Version.new(\"3.4\")"
                )),
                "{gem} must be requested only by interpreters that dropped it: {text}"
            );
        }
    }

    #[test]
    fn a_gemfile_mentioning_a_gem_is_not_treated_as_declaring_it() {
        let fixture = PreviewOutput::create(None).unwrap();
        let site = staged_site(&fixture, "notes");
        fs::write(
            site.join("Gemfile"),
            "# bigdecimal is not needed here\ngem \"csv-reader\"\ngem \"jekyll\"\n",
        )
        .unwrap();

        let text = fs::read_to_string(jekyll_gemfile_override(&site).unwrap().unwrap()).unwrap();
        for gem in REMOVED_DEFAULT_GEMS {
            assert!(
                text.contains(&format!("gem \"{gem}\" if Gem::Version")),
                "{gem} must still be installed: {text}"
            );
        }
    }

    #[test]
    fn a_committed_gemfile_lock_is_seeded_into_the_wrapper_lock() {
        let fixture = PreviewOutput::create(None).unwrap();
        let site = staged_site(&fixture, "pinned");
        fs::write(site.join("Gemfile"), "gem \"jekyll\", \"4.3.1\"\n").unwrap();
        fs::write(
            site.join("Gemfile.lock"),
            "GEM\n  specs:\n\nPLATFORMS\n\nDEPENDENCIES\n",
        )
        .unwrap();

        jekyll_gemfile_override(&site).unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(site.join("Gemfile.preview.lock")).unwrap(),
            "GEM\n  specs:\n\nPLATFORMS\n\nDEPENDENCIES\n"
        );
    }

    #[test]
    fn a_site_that_declares_the_gems_keeps_its_own_gemfile_and_wrapper_free() {
        let fixture = PreviewOutput::create(None).unwrap();
        let site = staged_site(&fixture, "ready");
        fs::write(
            site.join("Gemfile"),
            "gem \"jekyll\"\ngem \"bigdecimal\"\ngem \"csv\"\n",
        )
        .unwrap();
        fs::write(site.join("Gemfile.preview"), "stale").unwrap();
        fs::write(site.join("Gemfile.preview.lock"), "stale").unwrap();

        assert!(jekyll_gemfile_override(&site).unwrap().is_none());
        assert!(!site.join("Gemfile.preview").exists());
        assert!(!site.join("Gemfile.preview.lock").exists());
    }

    #[test]
    fn a_site_missing_one_gem_is_asked_for_only_that_one() {
        let fixture = PreviewOutput::create(None).unwrap();
        let site = staged_site(&fixture, "half-ready");
        fs::write(site.join("Gemfile"), "gem \"jekyll\"\ngem \"bigdecimal\"\n").unwrap();

        let text = fs::read_to_string(jekyll_gemfile_override(&site).unwrap().unwrap()).unwrap();
        assert!(
            !text.contains("gem \"bigdecimal\""),
            "duplicate declaration: {text}"
        );
        assert!(text.contains("gem \"csv\" if Gem::Version"));
    }

    #[test]
    fn a_source_without_a_gemfile_is_left_to_the_framework_default() {
        let fixture = PreviewOutput::create(None).unwrap();
        let site = staged_site(&fixture, "no-gemfile");
        assert!(jekyll_gemfile_override(&site).unwrap().is_none());
    }
}

fn combined_jekyll_config(source_config: Option<&Path>, preview_config: &str) -> String {
    if let Some(source_config) = source_config {
        format!("{},{}", external_path(source_config), preview_config)
    } else {
        preview_config.to_owned()
    }
}

/// A Jekyll site owns its Gemfile, so an interpreter that dropped default gems
/// gets a preview-only layer instead of an edit to the checkout: bundler is
/// pointed at a wrapper that evaluates the site's own dependency graph and adds
/// only the gems the site has not already declared. It is staged beside the
/// mirrored Gemfile so relative `path:` gems and `gemspec` keep resolving the way
/// they do when the site runs bundler itself. A site that declares every gem needs
/// no wrapper, and one left behind by an earlier session is removed together with
/// the lock file bundler wrote next to it.
fn jekyll_gemfile_override(site_root: &Path) -> Result<Option<PathBuf>> {
    let site_gemfile = site_root.join("Gemfile");
    let wrapper = site_root.join("Gemfile.preview");
    let text = match fs::read_to_string(&site_gemfile) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => Err(error)
            .with_context(|| format!("failed to read Jekyll Gemfile {}", site_gemfile.display()))?,
    };
    let missing: Vec<&str> = REMOVED_DEFAULT_GEMS
        .into_iter()
        .filter(|gem| !declares_gem(&text, gem))
        .collect();
    if missing.is_empty() {
        for stale in [
            wrapper.as_path(),
            site_root.join("Gemfile.preview.lock").as_path(),
        ] {
            match fs::remove_file(stale) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => Err(error)
                    .with_context(|| format!("failed to remove stale {}", stale.display()))?,
            }
        }
        return Ok(None);
    }

    fs::write(
        &wrapper,
        format!(
            "source \"https://rubygems.org\"\n\neval_gemfile '{}'\n\n{}\n",
            rb_quote(&external_path(&site_gemfile)),
            removed_default_gems_declaration(&missing),
        ),
    )
    .with_context(|| {
        format!(
            "failed to write preview Jekyll Gemfile {}",
            wrapper.display()
        )
    })?;

    // Bundler resolves the wrapper against its own lock file, so a site that
    // commits one would preview at freshly resolved versions instead of at the
    // versions it deploys. Seeding keeps every existing pin and only resolves
    // the gems this layer adds; a later Gemfile edit still invalidates the seed,
    // because bundler compares the evaluated dependency list rather than files.
    let site_lock = site_root.join("Gemfile.lock");
    let wrapper_lock = site_root.join("Gemfile.preview.lock");
    if site_lock.is_file() && !wrapper_lock.is_file() {
        fs::copy(&site_lock, &wrapper_lock).with_context(|| {
            format!(
                "failed to seed {} from {}",
                wrapper_lock.display(),
                site_lock.display()
            )
        })?;
    }
    Ok(Some(wrapper))
}

/// Only a declaration counts: a comment about bigdecimal, or an unrelated gem
/// such as csv-reader, must not talk preview out of installing what the
/// interpreter dropped.
fn declares_gem(text: &str, gem: &str) -> bool {
    Regex::new(&format!(
        r#"(?m)^\s*(?:gem|add_dependency)\s+['"]{gem}['"]\s*(?:,|$)"#
    ))
    .expect("gem declaration pattern is valid")
    .is_match(text)
}

fn jekyll_config_path(site_root: &Path) -> Option<PathBuf> {
    ["_config.yml", "_config.yaml"]
        .into_iter()
        .map(|name| site_root.join(name))
        .find(|path| path.is_file())
}

fn write_remote_theme_free_config(source: &Path, destination: &Path) -> Result<()> {
    let text = fs::read_to_string(source)
        .with_context(|| format!("failed to read Jekyll config {}", source.display()))?;
    let mut removed = false;
    let mut lines = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed
            .split_once(':')
            .is_some_and(|(key, _)| key.trim() == "remote_theme")
        {
            removed = true;
            continue;
        }
        lines.push(line);
    }
    if !removed {
        bail!(
            "remote theme selection was detected, but no remote_theme key could be removed from {}",
            source.display()
        );
    }
    let sanitized = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    fs::write(destination, sanitized).with_context(|| {
        format!(
            "failed to write preview-only Jekyll config {}",
            destination.display()
        )
    })
}

fn ps_quote_path(path: &Path) -> String {
    ps_quote(&external_path(path))
}

fn rb_quote(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

fn ps_quote(value: &str) -> String {
    value.replace('\'', "''")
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

pub fn validate_livereload_ports(specs: &[ServerSpec]) -> Result<()> {
    let service_ports: std::collections::HashSet<_> = specs.iter().map(|spec| spec.port).collect();
    for spec in specs {
        if service_ports.contains(&spec.livereload_port) {
            bail!(
                "LiveReload port {} for {} conflicts with a requested site port",
                spec.livereload_port,
                spec.deployment.source_folder
            );
        }
    }
    Ok(())
}
