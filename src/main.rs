mod deploy;
mod renderer;
mod servers;
mod themes;

use anyhow::{Context, Result, bail};
use clap::Parser;
use deploy::{Deployment, Framework, detect_framework, discover, github_repository_owner};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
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
    about = "Render and serve every ORC deploy target as a local live preview"
)]
struct Args {
    /// ORC checkout containing .github/config/deploy-*.fs and shared components.
    #[arg(long, value_name = "DIR")]
    repo: PathBuf,

    /// Parent directory for rendered per-site working mirrors.
    #[arg(long, value_name = "DIR")]
    output: PathBuf,

    /// Persistent framework/theme cache; defaults to the session state directory.
    #[arg(long, value_name = "DIR")]
    cache: Option<PathBuf>,

    /// Site ports in sorted SourceFolder order (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        num_args = 1..,
        value_name = "PORT,...",
        conflicts_with = "sites",
        required_unless_present = "sites"
    )]
    ports: Vec<u16>,

    /// Explicit SourceFolder=PORT selections (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        num_args = 1..,
        value_name = "SOURCE=PORT,...",
        conflicts_with = "ports",
        required_unless_present = "ports"
    )]
    sites: Vec<String>,

    /// Quiet period after the final filesystem event in an editor save batch.
    #[arg(long, default_value_t = 200, value_name = "MILLISECONDS")]
    settle_ms: u64,

    /// Render mirrors and write launch scripts, but do not start servers or watch.
    #[arg(long)]
    render_only: bool,

    /// .NET executable used by the bundled ORC renderer.
    #[arg(long, default_value = "dotnet", value_name = "EXE")]
    dotnet: String,

    /// PowerShell executable used for each visible framework server.
    #[arg(long, default_value = "pwsh", value_name = "EXE")]
    powershell: String,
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
}

fn main() -> Result<()> {
    let args = Args::parse();
    let repo_root = canonical_directory(&args.repo, "ORC repository")?;
    let shared_component = repo_root.join("src").join("shared").join("Components.fs");
    if !shared_component.is_file() {
        bail!(
            "ORC shared component not found; is --repo an ORC checkout? {}",
            shared_component.display()
        );
    }

    fs::create_dir_all(&args.output).with_context(|| {
        format!(
            "failed to create output directory {}",
            args.output.display()
        )
    })?;
    let output_root = canonical_directory(&args.output, "output directory")?;
    if output_root == repo_root
        || output_root.starts_with(&repo_root)
        || repo_root.starts_with(&output_root)
    {
        bail!("the preview output must be separate from and cannot contain the ORC checkout");
    }

    let deployments = select_deployments(discover(&repo_root)?, &args.ports, &args.sites)?;
    let github_owner = github_repository_owner(&repo_root);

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
    if cache_root == repo_root || cache_root.starts_with(&repo_root) {
        bail!("the preview cache must be separate from and cannot modify the ORC checkout");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_handler = Arc::clone(&stop);
    ctrlc::set_handler(move || {
        stop_for_handler.store(true, Ordering::SeqCst);
    })
    .context("failed to install Ctrl+C handler")?;

    let engine = RenderEngine::create(args.dotnet.clone(), repo_root.clone())?;
    let mut sequence = 0_u64;
    let empty_touched = HashSet::new();
    let mut runtimes = Vec::new();

    println!("ORC multi-site preview");
    println!("  repo:   {}", repo_root.display());
    println!("  output: {}", output_root.display());
    println!("  cache:  {}", cache_root.display());
    println!("  sites:  {}", deployments.len());
    println!();

    for (index, (deployment, port)) in deployments.into_iter().enumerate() {
        let source_root =
            canonical_directory(&repo_root.join(&deployment.source_folder), "site source")?;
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
            deployment.use_shared_strings,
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
        match ServerProcess::launch(
            &args.powershell,
            &runtime.deployment.source_folder,
            &runtime.launch_script,
        ) {
            Ok(process) => server_processes.push(process),
            Err(error) => {
                for process in server_processes.iter_mut().rev() {
                    process.stop();
                }
                return Err(error);
            }
        }
    }

    let preview_result = watch(
        &args,
        &repo_root,
        &state_root,
        &shared_component,
        &engine,
        &mut runtimes,
        &stop,
        &mut sequence,
    );

    println!("Stopping preview servers...");
    for process in server_processes.iter_mut().rev() {
        process.stop();
    }
    preview_result
}

#[allow(clippy::too_many_arguments)]
fn watch(
    args: &Args,
    repo_root: &Path,
    state_root: &Path,
    shared_component: &Path,
    engine: &RenderEngine,
    runtimes: &mut [SiteRuntime],
    stop: &AtomicBool,
    sequence: &mut u64,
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

    if let Some(parent) = shared_component.parent() {
        watcher
            .watch(parent, RecursiveMode::NonRecursive)
            .with_context(|| format!("failed to watch shared component {}", parent.display()))?;
    }

    let config_root = repo_root.join(".github").join("config");
    watcher
        .watch(&config_root, RecursiveMode::Recursive)
        .with_context(|| {
            format!(
                "failed to watch deployment configs {}",
                config_root.display()
            )
        })?;

    let settle_ms = args.settle_ms.max(25);
    let settle = Duration::from_millis(settle_ms);
    println!("Watching all source mirrors ({settle_ms} ms save-batch quiet window).");
    println!("Press Ctrl+C in this window to stop every preview server.");

    while !stop.load(Ordering::SeqCst) {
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
        let mut shared_changed = false;
        let mut watcher_error = false;
        let mut topology_changed = false;

        for event in batch {
            match event {
                Ok(Event { paths, .. }) => {
                    for path in paths {
                        if path.starts_with(&config_root) {
                            topology_changed = true;
                        } else if path == shared_component {
                            shared_changed = true;
                        } else {
                            for (index, runtime) in runtimes.iter().enumerate() {
                                if path.starts_with(&runtime.source_root) {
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

        if topology_changed {
            println!(
                "Deployment configuration changed. Stopping cleanly; restart orc-preview so the new deploy topology can be rediscovered and assigned ports."
            );
            break;
        }

        for (index, runtime) in runtimes.iter_mut().enumerate() {
            if touched[index].is_empty() && !shared_changed && !watcher_error {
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
            if shared_changed || watcher_error {
                changes.push(Change {
                    kind: ChangeKind::RebuildAll,
                    path: if shared_changed {
                        shared_component.to_path_buf()
                    } else {
                        runtime.source_root.clone()
                    },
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
                if shared_changed || watcher_error {
                    ", full invalidation"
                } else {
                    ""
                }
            );

            *sequence += 1;
            match engine.render(
                &runtime.source_root,
                &runtime.output_root,
                &changes,
                runtime.deployment.use_shared_strings,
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

fn select_deployments(
    deployments: Vec<Deployment>,
    ports: &[u16],
    sites: &[String],
) -> Result<Vec<(Deployment, u16)>> {
    if sites.is_empty() {
        validate_ports(ports, deployments.len())?;
        return Ok(deployments.into_iter().zip(ports.iter().copied()).collect());
    }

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
