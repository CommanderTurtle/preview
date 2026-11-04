mod deploy;
mod gui;
mod gui_config;
mod managed;
mod process_tree;
mod renderer;
mod servers;
mod themes;

use anyhow::{Context, Result, bail};
use clap::{Parser, builder::BoolishValueParser};
use deploy::{
    Deployment, Framework, describe_change, detect_framework, discover, github_repository_owner,
    is_deploy_definition, topology,
};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use renderer::{
    Change, ChangeKind, RenderEngine, Snapshot, diff_snapshots, managed_output_paths, refresh_site,
    scan_tree, state_key, update_manifest_from_source,
};
use servers::{ServerProcess, ServerSpec, prepare_launch_script, validate_livereload_ports};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use themes::ThemeLayer;

#[derive(Debug, Parser)]
#[command(
    name = "orc-preview",
    version,
    about = "Render and serve ORC deploy targets or one standalone F# site"
)]
struct Args {
    /// Open the native dashboard (also the default when double-clicked without arguments).
    #[arg(long)]
    gui: bool,

    /// Dashboard .env settings file. The CLI's existing arguments remain unchanged.
    #[arg(long, value_name = "FILE", requires = "gui")]
    config: Option<PathBuf>,

    #[arg(long, hide = true)]
    managed: bool,

    /// ORC checkout containing GenerateConfig.fsx and deploy definitions.
    #[arg(long = "orc-dir", alias = "repo", value_name = "DIR")]
    orc_dir: Option<PathBuf>,

    /// One standalone source tree instead of an ORC deploy topology.
    #[arg(long, value_name = "DIR", conflicts_with = "orc_dir")]
    single_dir: Option<PathBuf>,

    /// Canonical GenerateConfig.fsx file. Defaults to <orc-dir>/GenerateConfig.fsx.
    #[arg(long, value_name = "FILE")]
    runtime_dir: Option<PathBuf>,

    /// Enable or disable shared strings (`--sharedstrings` and `--sharedstrings=true` both work).
    #[arg(
        long,
        alias = "shared-strings",
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = BoolishValueParser::new(),
        value_name = "BOOL"
    )]
    sharedstrings: Option<bool>,

    /// Explicit sharedstrings.fs catalog. Relative paths resolve from each selected source.
    #[arg(long, alias = "sharedstringspointer", value_name = "FILE")]
    shared_file: Option<PathBuf>,

    /// Parent directory for rendered mirrors; omitted means a disposable temp session.
    #[arg(long, value_name = "DIR")]
    output: Option<PathBuf>,

    /// Preserve framework/theme downloads; bare --cache uses .cache.
    #[arg(long, num_args = 0..=1, default_missing_value = ".cache", value_name = "DIR")]
    cache: Option<PathBuf>,

    /// Site ports in sorted SourceFolder order (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        num_args = 1..,
        value_name = "PORT,...",
        conflicts_with = "sites"
    )]
    ports: Vec<u16>,

    /// Explicit SourceFolder=PORT selections (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        num_args = 1..,
        value_name = "SOURCE=PORT,...",
        conflicts_with = "ports"
    )]
    sites: Vec<String>,

    /// Quiet period after the final filesystem event in an editor save batch.
    #[arg(long, default_value_t = 200, value_name = "MILLISECONDS")]
    settle_ms: u64,

    /// Render mirrors and write launch scripts, but do not start servers or watch.
    #[arg(long)]
    render_only: bool,

    /// .NET executable used by the pointed canonical ORC renderer.
    #[arg(long, default_value = "dotnet", value_name = "EXE")]
    dotnet: String,

    /// PowerShell executable used for each visible framework server.
    #[arg(long, default_value = "pwsh", value_name = "EXE")]
    powershell: String,

    /// Comma-separated ORC SourceFolder selection, e.g. app,docs,lab.
    #[arg(value_name = "SITE,...")]
    site_selection: Option<String>,

    /// Comma-separated ports paired with SITE,..., e.g. 4000,4001,4002.
    #[arg(value_name = "PORT,...", requires = "site_selection")]
    port_selection: Option<String>,
}

struct SitePlan {
    deployment: Deployment,
    source_root: PathBuf,
    port: u16,
    shared_file: Option<PathBuf>,
}

struct SiteRuntime {
    deployment: Deployment,
    source_root: PathBuf,
    output_root: PathBuf,
    state_key: String,
    framework: Framework,
    port: u16,
    livereload_port: u16,
    snapshot: Snapshot,
    launch_script: PathBuf,
    theme: Option<ThemeLayer>,
    shared_file: Option<PathBuf>,
}

struct PreviewOutput {
    path: PathBuf,
    ephemeral: bool,
}

impl PreviewOutput {
    fn create(configured: Option<&Path>) -> Result<Self> {
        let (path, ephemeral) = match configured {
            Some(path) => (path.to_path_buf(), false),
            None => {
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                (
                    std::env::temp_dir()
                        .join(format!("orc-preview-{}-{nonce}", std::process::id())),
                    true,
                )
            }
        };
        fs::create_dir_all(&path)
            .with_context(|| format!("failed to create preview output {}", path.display()))?;
        Ok(Self {
            path: canonical_directory(&path, "preview output")?,
            ephemeral,
        })
    }
}

impl Drop for PreviewOutput {
    fn drop(&mut self) {
        if self.ephemeral && self.path.is_dir() {
            if let Err(error) = fs::remove_dir_all(&self.path) {
                eprintln!(
                    "warning: could not remove disposable preview session {}: {error}",
                    self.path.display()
                );
            } else {
                println!(
                    "Removed disposable preview session: {}",
                    self.path.display()
                );
            }
        }
    }
}

fn main() -> Result<()> {
    let is_gui = std::env::args_os().len() == 1 || std::env::args().any(|arg| arg == "--gui");
    #[cfg(windows)]
    if is_gui {
        // Keep the console PE subsystem so existing PowerShell invocations wait
        // and receive exit codes. A double-clicked GUI releases its automatically
        // allocated console; detaching never closes a caller's shared terminal.
        unsafe {
            windows_sys::Win32::System::Console::FreeConsole();
        }
    }
    let args = Args::parse();
    if is_gui {
        return gui::run(args);
    }
    if args.managed {
        // The dashboard assigns the job before granting permission to spawn tools.
        let mut gate = String::new();
        std::io::stdin().read_line(&mut gate)?;
        if gate.trim() != "run" {
            bail!("dashboard launch handshake missing");
        }
    }
    run(args)
}

fn run(args: Args) -> Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let controls = args.managed.then(|| managed::input(Arc::clone(&stop)));
    let stop_for_handler = Arc::clone(&stop);
    ctrlc::set_handler(move || {
        stop_for_handler.store(true, Ordering::SeqCst);
    })
    .context("failed to install Ctrl+C handler")?;
    let orc_root = args
        .orc_dir
        .as_deref()
        .map(|path| canonical_directory(path, "ORC repository"))
        .transpose()?;
    let single_root = args
        .single_dir
        .as_deref()
        .map(|path| canonical_directory(path, "single source directory"))
        .transpose()?;

    if orc_root.is_none() && single_root.is_none() {
        bail!("provide either --orc-dir <checkout> or --single-dir <source>");
    }

    let renderer_path = resolve_runtime(orc_root.as_deref(), args.runtime_dir.as_deref())?;
    let runtime_root = if let Some(root) = &orc_root {
        root.clone()
    } else {
        renderer_path
            .parent()
            .context("the rendering runtime has no parent directory")?
            .to_path_buf()
    };

    let shared_component_path = runtime_root
        .join("src")
        .join("shared")
        .join("Components.fs");
    let shared_component = shared_component_path
        .is_file()
        .then_some(shared_component_path);
    if orc_root.is_some() && shared_component.is_none() {
        bail!(
            "ORC shared component not found; is --orc-dir a complete checkout? {}",
            runtime_root
                .join("src")
                .join("shared")
                .join("Components.fs")
                .display()
        );
    }

    let plans = build_site_plans(&args, orc_root.as_deref(), single_root.as_deref())?;
    // Worth restarting for is a real difference in the discovered plans, not any
    // notification touching the configuration folder.
    let startup_topology = orc_root.as_ref().map(|root| discover(root)).transpose()?;
    let github_owner = github_repository_owner(&runtime_root)
        .or_else(|| single_root.as_ref().map(|_| "local-preview".to_owned()));

    let preview_output = PreviewOutput::create(args.output.as_deref())?;
    let output_root = preview_output.path.clone();
    for plan in &plans {
        validate_separate_tree(
            &output_root,
            &plan.source_root,
            "preview output",
            "source tree",
        )?;
    }
    validate_separate_tree(
        &output_root,
        &runtime_root,
        "preview output",
        "runtime checkout",
    )?;

    let state_root = output_root.join(".orc-preview");
    fs::create_dir_all(&state_root)
        .with_context(|| format!("failed to create {}", state_root.display()))?;
    let cache_root = if let Some(cache) = &args.cache {
        fs::create_dir_all(cache)
            .with_context(|| format!("failed to create cache directory {}", cache.display()))?;
        canonical_directory(cache, "cache directory")?
    } else {
        state_root.clone()
    };
    validate_separate_tree(
        &cache_root,
        &runtime_root,
        "preview cache",
        "runtime checkout",
    )?;
    for plan in &plans {
        validate_separate_tree(
            &cache_root,
            &plan.source_root,
            "preview cache",
            "source tree",
        )?;
    }

    if args.managed {
        managed::emit(managed::Event::Session {
            output: output_root.display().to_string(),
            cache: cache_root.display().to_string(),
        });
    }

    let engine = RenderEngine::create(
        args.dotnet.clone(),
        runtime_root.clone(),
        renderer_path.clone(),
    )?;
    let mut sequence = 0_u64;
    let empty_touched = HashSet::new();
    let mut runtimes = Vec::new();

    println!("ORC preview");
    println!(
        "  mode:   {}",
        if orc_root.is_some() {
            "topology"
        } else {
            "single source"
        }
    );
    println!("  runtime: {}", renderer_path.display());
    println!("  output: {}", output_root.display());
    println!("  cache:  {}", cache_root.display());
    println!("  sites:  {}", plans.len());
    println!();

    for (index, plan) in plans.into_iter().enumerate() {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let SitePlan {
            deployment,
            source_root,
            port,
            shared_file,
        } = plan;
        let site_output = output_root.join(&deployment.source_folder);
        let key = state_key(&deployment.source_folder);

        sequence += 1;
        println!(
            "Rendering {} -> {}",
            deployment.source_folder,
            site_output.display()
        );
        refresh_site(
            &engine,
            &source_root,
            &site_output,
            &state_root,
            &key,
            shared_file.as_deref(),
            sequence,
            &stop,
        )?;

        let framework = detect_framework(&site_output);
        if framework == Framework::GitHubPages && github_owner.is_none() {
            bail!(
                "could not determine the GitHub repository owner from origin; set GITHUB_REPOSITORY_OWNER"
            );
        }
        let managed_paths = managed_output_paths(&source_root)?;
        let theme = if framework == Framework::GitHubPages {
            ThemeLayer::prepare(&site_output, &state_root, &cache_root, &key, &managed_paths)?
        } else {
            None
        };
        let livereload_port = 35_729_u32
            .checked_add(index as u32)
            .filter(|value| *value <= u16::MAX as u32)
            .context("too many sites to assign LiveReload ports")?
            as u16;
        let snapshot = scan_tree(&source_root, None, &empty_touched)?;

        let spec = ServerSpec {
            deployment: deployment.clone(),
            framework,
            site_root: site_output.clone(),
            port,
            livereload_port,
            github_owner: github_owner.clone(),
            theme_config_mode: theme.as_ref().map(ThemeLayer::config_mode),
        };
        let launch_script = prepare_launch_script(&spec, &state_root, &cache_root)?;
        if args.managed {
            managed::emit(managed::Event::Site {
                name: deployment.source_folder.clone(),
                framework: framework.label().into(),
                port,
            });
        }
        runtimes.push(SiteRuntime {
            deployment,
            source_root,
            output_root: site_output,
            state_key: key,
            framework,
            port,
            livereload_port,
            snapshot,
            launch_script,
            theme,
            shared_file,
        });
    }

    let validation_specs: Vec<_> = runtimes
        .iter()
        .map(|runtime| ServerSpec {
            deployment: runtime.deployment.clone(),
            framework: runtime.framework,
            site_root: runtime.output_root.clone(),
            port: runtime.port,
            livereload_port: runtime.livereload_port,
            github_owner: github_owner.clone(),
            theme_config_mode: runtime.theme.as_ref().map(ThemeLayer::config_mode),
        })
        .collect();
    validate_livereload_ports(&validation_specs)?;

    print_site_table(&runtimes);
    if args.render_only {
        println!("Render-only initialization complete; no servers were started.");
        return Ok(());
    }

    let mut server_processes = Vec::new();
    for runtime in &runtimes {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        match ServerProcess::launch_mode(
            &args.powershell,
            &runtime.deployment.source_folder,
            &runtime.launch_script,
            args.managed,
        ) {
            Ok(process) => {
                server_processes.push(Some(process));
                if args.managed {
                    managed::emit(managed::Event::Status {
                        name: runtime.deployment.source_folder.clone(),
                        state: "Starting".into(),
                    });
                }
            }
            Err(error) => {
                for process in server_processes.iter_mut().rev().flatten() {
                    process.stop();
                }
                return Err(error);
            }
        }
    }

    if args.managed {
        managed::emit(managed::Event::Ready);
    }
    let preview_result = watch(
        &args,
        &state_root,
        orc_root.as_deref(),
        startup_topology.as_deref(),
        shared_component.as_deref(),
        &engine,
        &mut runtimes,
        &stop,
        &mut sequence,
        &cache_root,
        github_owner.as_deref(),
        &mut server_processes,
        controls.as_ref(),
    );

    println!("Stopping preview servers...");
    for process in server_processes.iter_mut().rev().flatten() {
        process.stop();
    }
    preview_result
}

#[allow(clippy::too_many_arguments)]
fn watch(
    args: &Args,
    state_root: &Path,
    orc_root: Option<&Path>,
    startup_topology: Option<&[Deployment]>,
    shared_component: Option<&Path>,
    engine: &RenderEngine,
    runtimes: &mut [SiteRuntime],
    stop: &AtomicBool,
    sequence: &mut u64,
    cache_root: &Path,
    github_owner: Option<&str>,
    processes: &mut [Option<ServerProcess>],
    controls: Option<&mpsc::Receiver<managed::Control>>,
) -> Result<()> {
    let (event_tx, event_rx) = mpsc::channel();
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |event| {
        let _ = event_tx.send(event);
    })
    .context("failed to create native filesystem watcher")?;

    for runtime in runtimes.iter() {
        watcher
            .watch(&runtime.source_root, RecursiveMode::Recursive)
            .with_context(|| format!("failed to watch {}", runtime.source_root.display()))?;
    }

    if let Some(parent) = shared_component.and_then(Path::parent) {
        watcher
            .watch(parent, RecursiveMode::NonRecursive)
            .with_context(|| format!("failed to watch shared component {}", parent.display()))?;
    }

    // `.github/config` beside the checkout; only deploy-*.fs inside it can alter
    // the set of previewable sites.
    let config_root = orc_root.map(|root| root.join(".github").join("config"));

    if let Some(config_root) = config_root.as_deref() {
        watcher
            .watch(config_root, RecursiveMode::Recursive)
            .with_context(|| {
                format!(
                    "failed to watch deployment configs {}",
                    config_root.display()
                )
            })?;
    }

    let mut external_catalog_parents = HashSet::new();
    for runtime in runtimes.iter() {
        if let Some(catalog) = &runtime.shared_file
            && !catalog.starts_with(&runtime.source_root)
            && let Some(parent) = catalog.parent()
        {
            external_catalog_parents.insert(parent.to_path_buf());
        }
    }
    for parent in external_catalog_parents {
        watcher
            .watch(&parent, RecursiveMode::NonRecursive)
            .with_context(|| {
                format!(
                    "failed to watch shared-string catalog in {}",
                    parent.display()
                )
            })?;
    }

    let settle_ms = args.settle_ms.max(25);
    let settle = Duration::from_millis(settle_ms);
    println!("Watching all source mirrors ({settle_ms} ms save-batch quiet window).");
    println!("Press Ctrl+C in this window to stop every preview server.");

    while !stop.load(Ordering::SeqCst) {
        if let Some(controls) = controls {
            for control in controls.try_iter() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Err(error) = control_site(
                    control,
                    args,
                    engine,
                    runtimes,
                    processes,
                    state_root,
                    cache_root,
                    github_owner,
                    sequence,
                    stop,
                ) {
                    eprintln!("Site control failed: {error:#}");
                }
            }
        }
        for (runtime, process) in runtimes.iter().zip(processes.iter_mut()) {
            if let Some(child) = process.as_mut()
                && let Some(status) = child.exited()?
            {
                eprintln!("{} exited with {status}", runtime.deployment.source_folder);
                *process = None;
                if args.managed {
                    managed::emit(managed::Event::Status {
                        name: runtime.deployment.source_folder.clone(),
                        state: format!("Exited ({status})"),
                    });
                }
            }
        }
        let first = match event_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("native filesystem watcher disconnected");
            }
        };
        let batch = collect_event_batch(first, &event_rx, settle, stop);
        if stop.load(Ordering::SeqCst) {
            break;
        }

        let mut touched: Vec<HashSet<PathBuf>> =
            (0..runtimes.len()).map(|_| HashSet::new()).collect();
        let mut catalog_changed = vec![false; runtimes.len()];
        let mut shared_changed = false;
        let mut watcher_error = false;
        let mut topology_candidate = false;

        for event in batch {
            match event {
                Ok(Event { kind, paths, .. }) => {
                    // inotify reports an event for every open of a watched path, and the
                    // ORC renderer reads the deploy folder on each build. A read is not a
                    // save: only create/modify/remove events describe a change.
                    if matches!(kind, EventKind::Access(_)) {
                        continue;
                    }
                    for path in paths {
                        if config_root
                            .as_deref()
                            .is_some_and(|root| path.starts_with(root))
                        {
                            if is_deploy_definition(&path) {
                                topology_candidate = true;
                            }
                        } else if shared_component.is_some_and(|component| path == component) {
                            shared_changed = true;
                        } else {
                            for (index, runtime) in runtimes.iter().enumerate() {
                                if runtime
                                    .shared_file
                                    .as_ref()
                                    .is_some_and(|file| path == *file)
                                {
                                    catalog_changed[index] = true;
                                } else if path.starts_with(&runtime.source_root) {
                                    touched[index].insert(path.clone());
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    eprintln!("watcher warning: {error}; forcing complete reconciliation");
                    watcher_error = true;
                }
            }
        }

        // A definition save matters only when it changes a plan. Re-read the
        // definitions and name the difference; an identical file keeps servers up.
        if topology_candidate {
            if let Some(root) = orc_root {
                match discover(root) {
                    Ok(next) => {
                        if topology(&next) == topology(startup_topology.unwrap_or_default()) {
                            println!(
                                "Deployment files were written; the discovered topology is identical, so the servers keep running."
                            );
                        } else {
                            println!(
                                "Deployment configuration changed ({}). Stopping cleanly; restart orc-preview so the new deploy topology can be rediscovered and assigned ports.",
                                describe_change(startup_topology.unwrap_or_default(), &next)
                            );
                            break;
                        }
                    }
                    Err(error) => eprintln!(
                        "A deployment definition was written but cannot be read yet; keeping the running topology until it saves cleanly: {error:#}"
                    ),
                }
            }
        }

        for (index, runtime) in runtimes.iter_mut().enumerate() {
            let force_all = shared_changed || catalog_changed[index] || watcher_error;
            if touched[index].is_empty() && !force_all {
                continue;
            }

            let current = match scan_tree(
                &runtime.source_root,
                Some(&runtime.snapshot),
                &touched[index],
            ) {
                Ok(current) => current,
                Err(error) => {
                    eprintln!(
                        "{} scan deferred: {error:#}",
                        runtime.deployment.source_folder
                    );
                    continue;
                }
            };
            let mut changes = diff_snapshots(&runtime.snapshot, &current);
            if force_all {
                changes.push(Change {
                    kind: ChangeKind::RebuildAll,
                    path: runtime.source_root.clone(),
                });
            }
            if changes.is_empty() {
                continue;
            }

            changes.sort_by(|left, right| left.path.cmp(&right.path));
            let updated = changes
                .iter()
                .filter(|change| change.kind == ChangeKind::Updated)
                .count();
            let deleted = changes
                .iter()
                .filter(|change| change.kind == ChangeKind::Deleted)
                .count();
            println!(
                "{}: {updated} updated, {deleted} deleted{}",
                runtime.deployment.source_folder,
                if force_all { ", full invalidation" } else { "" }
            );

            *sequence += 1;
            match engine.render(
                &runtime.source_root,
                &runtime.output_root,
                &changes,
                runtime.shared_file.as_deref(),
                *sequence,
                stop,
            ) {
                Ok(()) => {
                    runtime.snapshot = current;
                    update_manifest_from_source(
                        &runtime.source_root,
                        state_root,
                        &runtime.state_key,
                    )?;
                    if let Some(theme) = &runtime.theme {
                        theme.reconcile(
                            &runtime.output_root,
                            &managed_output_paths(&runtime.source_root)?,
                        )?;
                    }
                }
                Err(error) if stop.load(Ordering::SeqCst) => {
                    eprintln!(
                        "{} render stopped: {error}",
                        runtime.deployment.source_folder
                    );
                    break;
                }
                Err(error) => eprintln!(
                    "{} render failed; it will retry after the next save:\n{error:#}",
                    runtime.deployment.source_folder
                ),
            }
        }
    }

    println!("ORC preview watcher stopped.");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn control_site(
    control: managed::Control,
    args: &Args,
    engine: &RenderEngine,
    runtimes: &mut [SiteRuntime],
    processes: &mut [Option<ServerProcess>],
    state_root: &Path,
    cache_root: &Path,
    github_owner: Option<&str>,
    sequence: &mut u64,
    stop: &AtomicBool,
) -> Result<()> {
    use managed::{Control, Event, emit};
    let (site, refresh, stop_only) = match control {
        Control::Refresh { site } => (site, true, false),
        Control::Start { site } => (site, false, false),
        Control::StopSite { site } => (site, false, true),
        Control::Stop => return Ok(()),
    };
    let index = runtimes
        .iter()
        .position(|r| r.deployment.source_folder == site)
        .context("unknown preview site")?;
    if !refresh && !stop_only && processes[index].is_some() {
        return Ok(());
    }
    if let Some(mut process) = processes[index].take() {
        process.stop();
    }
    emit(Event::Status {
        name: site.clone(),
        state: if stop_only { "Stopped" } else { "Refreshing" }.into(),
    });
    if stop_only {
        return Ok(());
    }
    let runtime = &mut runtimes[index];
    let result = (|| -> Result<()> {
        *sequence += 1;
        refresh_site(
            engine,
            &runtime.source_root,
            &runtime.output_root,
            state_root,
            &runtime.state_key,
            runtime.shared_file.as_deref(),
            *sequence,
            stop,
        )?;
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        runtime.framework = detect_framework(&runtime.output_root);
        runtime.theme = if runtime.framework == Framework::GitHubPages {
            ThemeLayer::prepare(
                &runtime.output_root,
                state_root,
                cache_root,
                &runtime.state_key,
                &managed_output_paths(&runtime.source_root)?,
            )?
        } else {
            None
        };
        runtime.snapshot = scan_tree(&runtime.source_root, None, &HashSet::new())?;
        let spec = ServerSpec {
            deployment: runtime.deployment.clone(),
            framework: runtime.framework,
            site_root: runtime.output_root.clone(),
            port: runtime.port,
            livereload_port: runtime.livereload_port,
            github_owner: github_owner.map(str::to_owned),
            theme_config_mode: runtime.theme.as_ref().map(ThemeLayer::config_mode),
        };
        runtime.launch_script = prepare_launch_script(&spec, state_root, cache_root)?;
        processes[index] = Some(ServerProcess::launch_mode(
            &args.powershell,
            &site,
            &runtime.launch_script,
            true,
        )?);
        emit(Event::Site {
            name: site.clone(),
            framework: runtime.framework.label().into(),
            port: runtime.port,
        });
        emit(Event::Status {
            name: site.clone(),
            state: "Starting".into(),
        });
        Ok(())
    })();
    if let Err(error) = &result {
        emit(Event::Status {
            name: site,
            state: format!("Failed: {error}"),
        });
    }
    result
}

fn build_site_plans(
    args: &Args,
    orc_root: Option<&Path>,
    single_root: Option<&Path>,
) -> Result<Vec<SitePlan>> {
    if let Some(source_root) = single_root {
        if !args.sites.is_empty() || args.site_selection.is_some() || args.port_selection.is_some()
        {
            bail!("--single-dir does not accept ORC site selections; use --ports <PORT> if needed");
        }
        let port = match args.ports.as_slice() {
            [] => 4000,
            [port] if *port > 0 => *port,
            [_] => bail!("site port 0 is not supported"),
            _ => bail!("--single-dir accepts exactly one --ports value"),
        };
        let source_label = source_root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("site")
            .to_owned();
        let use_shared_strings = args.shared_file.is_some() || args.sharedstrings.unwrap_or(false);
        let shared_file =
            resolve_shared_catalog(source_root, args.shared_file.as_deref(), use_shared_strings)?;
        let deployment = Deployment {
            workflow_name: "Standalone Preview".to_owned(),
            source_folder: source_label.clone(),
            target_repo: source_label,
            target_branch: "local".to_owned(),
            token_name: "none".to_owned(),
            use_shared_strings,
            config_path: args
                .runtime_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("GenerateConfig.fsx")),
        };
        return Ok(vec![SitePlan {
            deployment,
            source_root: source_root.to_path_buf(),
            port,
            shared_file,
        }]);
    }

    let orc_root = orc_root.context("ORC topology mode requires --orc-dir")?;
    let selected = select_deployments(discover(orc_root)?, args)?;
    if args.shared_file.is_some() && selected.len() != 1 {
        bail!("--shared-file requires exactly one selected ORC site");
    }

    selected
        .into_iter()
        .map(|(mut deployment, port)| {
            let source_root =
                canonical_directory(&orc_root.join(&deployment.source_folder), "site source")?;
            let use_shared_strings = args.sharedstrings.unwrap_or(deployment.use_shared_strings)
                || args.shared_file.is_some();
            deployment.use_shared_strings = use_shared_strings;
            let shared_file = resolve_shared_catalog(
                &source_root,
                args.shared_file.as_deref(),
                use_shared_strings,
            )?;
            Ok(SitePlan {
                deployment,
                source_root,
                port,
                shared_file,
            })
        })
        .collect()
}

fn resolve_shared_catalog(
    source_root: &Path,
    configured: Option<&Path>,
    enabled: bool,
) -> Result<Option<PathBuf>> {
    if !enabled {
        return Ok(None);
    }

    let configured = configured.unwrap_or_else(|| Path::new("strings/sharedstrings.fs"));
    let candidate = if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        source_root.join(configured)
    };
    canonical_file(&candidate, "shared-string catalog").map(Some)
}

fn select_deployments(deployments: Vec<Deployment>, args: &Args) -> Result<Vec<(Deployment, u16)>> {
    if let Some(selection) = &args.site_selection {
        if !args.ports.is_empty() || !args.sites.is_empty() {
            bail!("positional SITE/PORT selections cannot be combined with --ports or --sites");
        }
        let port_selection = args
            .port_selection
            .as_deref()
            .context("the positional SITE selection requires a matching PORT selection")?;
        let sources = parse_csv(selection, "site selection")?;
        let ports = parse_port_csv(port_selection)?;
        validate_ports(&ports, sources.len())?;

        let mut available: HashMap<_, _> = deployments
            .into_iter()
            .map(|deployment| (deployment.source_folder.to_ascii_lowercase(), deployment))
            .collect();
        let mut selected = Vec::new();
        for (source, port) in sources.into_iter().zip(ports) {
            let key = source.trim_matches('/').to_ascii_lowercase();
            let deployment = available.remove(&key).with_context(|| {
                format!("no deploy-*.fs definition selects SourceFolder '{source}'")
            })?;
            selected.push((deployment, port));
        }
        return Ok(selected);
    }

    if !args.sites.is_empty() {
        return select_named_deployments(deployments, &args.sites);
    }

    if !args.ports.is_empty() {
        validate_ports(&args.ports, deployments.len())?;
        return Ok(deployments
            .into_iter()
            .zip(args.ports.iter().copied())
            .collect());
    }

    deployments
        .into_iter()
        .enumerate()
        .map(|(index, deployment)| {
            let port = 4000_u32
                .checked_add(index as u32)
                .filter(|port| *port <= u16::MAX as u32)
                .context("too many sites to assign default preview ports")?
                as u16;
            Ok((deployment, port))
        })
        .collect()
}

fn select_named_deployments(
    deployments: Vec<Deployment>,
    sites: &[String],
) -> Result<Vec<(Deployment, u16)>> {
    let mut requested = HashMap::new();
    let mut requested_ports = HashSet::new();
    for assignment in sites {
        let Some((source, port)) = assignment.rsplit_once('=') else {
            bail!("invalid --sites value '{assignment}'; expected SourceFolder=PORT");
        };
        let source = source.trim().trim_matches('/');
        if source.is_empty() {
            bail!("invalid --sites value '{assignment}'; SourceFolder is empty");
        }
        let port: u16 = port
            .trim()
            .parse()
            .with_context(|| format!("invalid port in --sites value '{assignment}'"))?;
        if port == 0 {
            bail!("site port 0 is not supported: {assignment}");
        }
        let key = source.to_ascii_lowercase();
        if requested.insert(key, port).is_some() {
            bail!("--sites contains SourceFolder '{source}' more than once");
        }
        if !requested_ports.insert(port) {
            bail!("--sites contains port {port} more than once");
        }
    }

    let mut selected = Vec::new();
    for deployment in deployments {
        let key = deployment.source_folder.to_ascii_lowercase();
        if let Some(port) = requested.remove(&key) {
            selected.push((deployment, port));
        }
    }

    if !requested.is_empty() {
        let mut missing: Vec<_> = requested.into_keys().collect();
        missing.sort();
        bail!(
            "--sites selected SourceFolder(s) without deploy-*.fs definitions: {}",
            missing.join(", ")
        );
    }
    if selected.is_empty() {
        bail!("--sites did not select any ORC deployments");
    }
    Ok(selected)
}

fn parse_csv(value: &str, label: &str) -> Result<Vec<String>> {
    let values: Vec<_> = value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    if values.is_empty() {
        bail!("{label} is empty");
    }
    Ok(values)
}

fn parse_port_csv(value: &str) -> Result<Vec<u16>> {
    parse_csv(value, "port selection")?
        .into_iter()
        .map(|value| {
            value
                .parse::<u16>()
                .with_context(|| format!("invalid preview port '{value}'"))
        })
        .collect()
}

fn validate_ports(ports: &[u16], site_count: usize) -> Result<()> {
    if ports.len() != site_count {
        bail!(
            "--ports supplied {} port(s), but {} deploy site(s) were discovered",
            ports.len(),
            site_count
        );
    }
    if ports.contains(&0) {
        bail!("site port 0 is not supported; provide fixed preview ports");
    }
    let unique: HashSet<_> = ports.iter().copied().collect();
    if unique.len() != ports.len() {
        bail!("--ports contains duplicate values");
    }
    Ok(())
}

fn canonical_directory(path: &Path, label: &str) -> Result<PathBuf> {
    if !path.is_dir() {
        bail!("{label} not found: {}", path.display());
    }
    path.canonicalize()
        .with_context(|| format!("failed to resolve {label} {}", path.display()))
}

fn canonical_file(path: &Path, label: &str) -> Result<PathBuf> {
    if !path.is_file() {
        bail!("{label} not found: {}", path.display());
    }
    path.canonicalize()
        .with_context(|| format!("failed to resolve {label} {}", path.display()))
}

fn resolve_runtime(orc_root: Option<&Path>, configured: Option<&Path>) -> Result<PathBuf> {
    let configured = match configured {
        Some(path) => path,
        None if orc_root.is_some() => Path::new("GenerateConfig.fsx"),
        None => bail!("--runtime-dir <GenerateConfig.fsx> is required with --single-dir"),
    };
    let base = match orc_root {
        Some(root) => root.to_path_buf(),
        None => std::env::current_dir().context("failed to resolve the current directory")?,
    };
    let candidate = if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        base.join(configured)
    };
    let candidate = if candidate.is_dir() {
        candidate.join("GenerateConfig.fsx")
    } else {
        candidate
    };
    canonical_file(&candidate, "ORC rendering runtime")
}

fn validate_separate_tree(
    left: &Path,
    right: &Path,
    left_label: &str,
    right_label: &str,
) -> Result<()> {
    if left == right || left.starts_with(right) || right.starts_with(left) {
        bail!("the {left_label} must be separate from and cannot contain the {right_label}");
    }
    Ok(())
}

fn print_site_table(runtimes: &[SiteRuntime]) {
    println!();
    println!("Preview topology");
    for runtime in runtimes {
        println!(
            "  {:<10} {:<22} http://127.0.0.1:{:<5} -> {}/{}:{}",
            runtime.deployment.source_folder,
            runtime.framework.label(),
            runtime.port,
            runtime.deployment.target_repo,
            runtime.deployment.target_branch,
            runtime.deployment.workflow_name
        );
        println!(
            "    config: {}  token: {}",
            runtime.deployment.config_path.display(),
            runtime.deployment.token_name
        );
        if let Some(theme) = &runtime.theme {
            println!(
                "    theme:  {} @ {} (layered below ORC output)",
                theme.source_label(),
                theme.commit()
            );
        }
    }
    println!();
}

fn collect_event_batch(
    first: notify::Result<Event>,
    receiver: &mpsc::Receiver<notify::Result<Event>>,
    settle: Duration,
    stop: &AtomicBool,
) -> Vec<notify::Result<Event>> {
    let mut batch = vec![first];
    let mut deadline = Instant::now() + settle;

    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match receiver.recv_timeout(deadline - now) {
            Ok(event) => {
                batch.push(event);
                deadline = Instant::now() + settle;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    batch
}
