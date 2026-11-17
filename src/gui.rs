use crate::{
    Args, PreviewOutput, deploy,
    gui_config::{Settings, config_file},
    managed::{self, Control, Event},
    process_tree::{self, ProcessTree},
};
use anyhow::{Context, Result, bail};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dashboard_lays_out_with_no_server_or_network() {
        let settings =
            Settings::load(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".env.example")).unwrap();
        let mut app = Dashboard::new(settings);
        let ctx = egui::Context::default();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 790.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.sites_panel(ui);
                    app.logs_panel(ui);
                });
            },
        );
        assert!(!output.shapes.is_empty());
        assert!(app.worker.is_none());
    }
    #[test]
    fn logs_are_bounded_and_filterable() {
        let settings =
            Settings::load(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".env.example")).unwrap();
        let mut app = Dashboard::new(settings);
        for i in 0..4100 {
            app.log("docs".into(), i.to_string());
        }
        assert_eq!(app.logs.len(), 4000);
        assert_eq!(app.logs.front().unwrap().text, "100");
        app.filter = "blog".into();
        assert_eq!(app.log_text(), "");
    }
}

use eframe::egui::{self, Color32, RichText};
use std::{
    collections::{HashMap, VecDeque},
    io::Write,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Worker {
    child: Child,
    stdin: ChildStdin,
    tree: Option<ProcessTree>,
    messages: mpsc::Receiver<String>,
    /// Dropping this, or sending on it, asks the port probe thread to leave.
    stop_probe: mpsc::Sender<()>,
    _output: PreviewOutput,
}
impl Worker {
    fn launch(
        settings: &Settings,
        ctx: &egui::Context,
        probe_results: mpsc::Sender<Vec<(String, bool)>>,
    ) -> Result<Self> {
        settings.validate()?;
        for site in settings.sites.iter().filter(|s| s.enabled) {
            std::net::TcpListener::bind(("127.0.0.1", site.port)).with_context(|| {
                format!(
                    "Port {} is already in use; Preview will not stop its owner.",
                    site.port
                )
            })?;
        }
        let output_path =
            (!settings.output.trim().is_empty()).then(|| settings.path(&settings.output));
        let output = PreviewOutput::create(output_path.as_deref())?;
        let executable = self_image()?;
        let mut command = Command::new(&executable);
        command
            .args(settings.arguments(&output.path))
            .current_dir(&settings.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        process_tree::quiet(&mut command);
        process_tree::group(&mut command);
        let mut child = command.spawn().with_context(|| {
            format!(
                "failed to launch the preview coordinator from {}",
                executable.display()
            )
        })?;
        let tree = match ProcessTree::attach(&child) {
            Ok(tree) => tree,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        let (tx, messages) = mpsc::sync_channel(2048);
        for pipe in [
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let tx = tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let wake = ctx.clone();
                managed::lines(pipe, |line| {
                    // Ask for the frame before queueing it: this dashboard is reactive,
                    // so a repaint request is the only thing that ends the UI thread's
                    // sleep, and a full queue must not delay that request.
                    wake.request_repaint();
                    // Never let verbose logs block shutdown or grow memory without bound.
                    let important = line
                        .strip_prefix(managed::PREFIX)
                        .and_then(|s| serde_json::from_str::<Event>(s).ok())
                        .is_some_and(|event| !matches!(event, Event::Log { .. }));
                    if important {
                        let _ = tx.send(line);
                    } else {
                        let _ = tx.try_send(line);
                    }
                });
                // A closed pipe means the coordinator is gone; the dashboard has to
                // re-check the child instead of waiting for the next click.
                ctx.request_repaint();
            });
        }
        // One long-lived probe thread, one second apart, replacing the timer that used
        // to wake the UI thread to spawn a probe: it reports port reachability and then
        // sleeps, so the UI thread wakes only for real data.
        let (stop_probe, stop_requested) = mpsc::channel();
        let ports: Vec<_> = settings
            .sites
            .iter()
            .filter(|s| s.enabled)
            .map(|s| (s.source.clone(), s.port))
            .collect();
        {
            let ctx = ctx.clone();
            std::thread::spawn(move || loop {
                match stop_requested.recv_timeout(Duration::from_secs(1)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let results: Vec<_> = ports
                    .iter()
                    .map(|(source, port)| {
                        let address = std::net::SocketAddr::from(([127, 0, 0, 1], *port));
                        (
                            source.clone(),
                            std::net::TcpStream::connect_timeout(
                                &address,
                                Duration::from_millis(80),
                            )
                            .is_ok(),
                        )
                    })
                    .collect();
                if probe_results.send(results).is_err() {
                    break; // the dashboard is gone
                }
                ctx.request_repaint();
            });
        }
        let stdin = child
            .stdin
            .take()
            .context("coordinator stdin unavailable")?;
        let mut worker = Self {
            child,
            stdin,
            tree: Some(tree),
            messages,
            stop_probe,
            _output: output,
        };
        worker.stdin.write_all(b"run\n")?;
        worker.stdin.flush()?;
        Ok(worker)
    }
    fn send(&mut self, command: &Control) -> Result<()> {
        serde_json::to_writer(&mut self.stdin, command)?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        Ok(())
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        // Stop probing before the process tree goes away, so no probe reports a port
        // that is closing for a reason the dashboard already knows.
        let _ = self.stop_probe.send(());
        if let Some(tree) = self.tree.take() {
            tree.terminate();
        }
        let _ = self.child.wait();
        // _output removes only our disposable session, after all processes stop.
    }
}

#[derive(Default)]
struct SiteState {
    framework: String,
    state: String,
    online: bool,
}
struct Log {
    site: String,
    text: String,
    elapsed: u64,
}

struct Dashboard {
    settings: Settings,
    worker: Option<Worker>,
    states: HashMap<String, SiteState>,
    logs: VecDeque<Log>,
    filter: String,
    search: String,
    follow: bool,
    ready: bool,
    error: String,
    output: String,
    cache: String,
    closing: bool,
    stopping: Option<Instant>,
    started: Instant,
    /// Results from the running session's probe thread; `None` means none is running.
    probes: Option<mpsc::Receiver<Vec<(String, bool)>>>,
    persistent_cache: bool,
    persistent_output: bool,
    light: bool,
}

impl Dashboard {
    fn new(settings: Settings) -> Self {
        let mut app = Self {
            persistent_cache: !settings.cache.is_empty(),
            persistent_output: !settings.output.is_empty(),
            settings,
            worker: None,
            states: HashMap::new(),
            logs: VecDeque::new(),
            filter: String::new(),
            search: String::new(),
            follow: true,
            ready: false,
            error: String::new(),
            output: String::new(),
            cache: String::new(),
            closing: false,
            stopping: None,
            started: Instant::now(),
            probes: None,
            light: false,
        };
        // Offer every deploy definition found in the checkout on launch. Only the
        // configured selections are checked, so nothing starts by itself.
        if let Err(error) = app.discover() {
            app.error = format!("{error:#}");
        }
        app
    }
    fn log(&mut self, site: String, text: String) {
        if self.logs.len() == 4000 {
            self.logs.pop_front();
        }
        self.logs.push_back(Log {
            site,
            text,
            elapsed: self.started.elapsed().as_secs(),
        });
    }
    fn start(&mut self, ctx: &egui::Context) {
        self.error.clear();
        self.states.clear();
        self.ready = false;
        self.started = Instant::now();
        let (probe_results, probes) = mpsc::channel();
        match Worker::launch(&self.settings, ctx, probe_results) {
            Ok(worker) => {
                self.worker = Some(worker);
                self.probes = Some(probes);
                for site in self.settings.sites.iter().filter(|s| s.enabled) {
                    self.states.insert(
                        site.source.clone(),
                        SiteState {
                            state: "Preparing".into(),
                            ..Default::default()
                        },
                    );
                }
                self.log(
                    "Preview".into(),
                    "Preparing a rendered mirror. The ORC checkout stays read-only.".into(),
                );
            }
            Err(error) => self.error = format!("{error:#}"),
        }
    }
    fn stop(&mut self) {
        if self.stopping.is_some() {
            return;
        }
        self.control(Control::Stop);
        if self.worker.is_some() {
            self.stopping = Some(Instant::now());
            self.ready = false;
        }
    }
    fn control(&mut self, control: Control) {
        if let Some(worker) = &mut self.worker {
            match worker.send(&control) {
                Ok(()) => {
                    let pending = match control {
                        Control::Refresh { site } | Control::Start { site } => {
                            Some((site, "Refreshing"))
                        }
                        Control::StopSite { site } => Some((site, "Stopping")),
                        Control::Stop => None,
                    };
                    if let Some((site, label)) = pending {
                        let state = self.states.entry(site).or_default();
                        state.state = label.into();
                        state.online = false;
                    }
                }
                Err(error) => self.error = format!("{error:#}"),
            }
        }
    }
    fn pump(&mut self, ctx: &egui::Context) {
        // One frame's worth of coordinator output, then ask for the next frame when the
        // batch was capped: nothing here may hold the UI thread longer than a paint.
        const LINES_PER_FRAME: usize = 600;
        let lines: Vec<_> = self
            .worker
            .as_ref()
            .map(|w| w.messages.try_iter().take(LINES_PER_FRAME).collect())
            .unwrap_or_default();
        if lines.len() == LINES_PER_FRAME {
            ctx.request_repaint();
        }
        for line in lines {
            let event = line
                .strip_prefix(managed::PREFIX)
                .and_then(|s| serde_json::from_str(s).ok());
            match event {
                Some(Event::Session { output, cache }) => {
                    self.output = output;
                    self.cache = cache;
                }
                Some(Event::Site {
                    name, framework, ..
                }) => {
                    self.states.entry(name).or_default().framework = framework;
                }
                Some(Event::Status { name, state }) => {
                    let entry = self.states.entry(name).or_default();
                    entry.state = state;
                    entry.online = false;
                }
                Some(Event::Ready) => self.ready = true,
                Some(Event::Log { site, text }) => self.log(site, text),
                None => self.log("Preview".into(), line),
            }
        }
        if let Some(worker) = &mut self.worker {
            let finished = worker.child.try_wait();
            if let Ok(Some(status)) = finished {
                let failed = !status.success() && self.stopping.is_none();
                self.ready = false;
                self.log("Preview".into(), format!("Coordinator finished: {status}"));
                self.worker = None;
                self.stopping = None;
                self.probes = None;
                for state in self.states.values_mut() {
                    state.online = false;
                    state.state = if failed {
                        "Failed — see logs"
                    } else {
                        "Stopped"
                    }
                    .into();
                }
                if failed {
                    self.error = "Session failed. See the coordinator log for details.".into();
                }
            } else if let Err(error) = finished {
                self.error = error.to_string();
            }
        }
        if self
            .stopping
            .is_some_and(|time| time.elapsed() > Duration::from_secs(12))
        {
            self.log(
                "Preview".into(),
                "Shutdown timed out; terminating only this session's owned process tree.".into(),
            );
            self.worker = None;
            self.stopping = None;
            self.probes = None;
            self.ready = false;
            for state in self.states.values_mut() {
                state.online = false;
                state.state = "Stopped".into();
            }
        }
        // The probe thread owns the one second cadence; this only drains what it sent.
        if let Some(rx) = &self.probes {
            while let Ok(results) = rx.try_recv() {
                for (name, online) in results {
                    if let Some(state) = self.states.get_mut(&name) {
                        state.online =
                            online && matches!(state.state.as_str(), "Starting" | "Running");
                        if state.online {
                            state.state = "Running".into();
                        }
                    }
                }
            }
        }
    }

    fn discover(&mut self) -> Result<()> {
        let deployments = deploy::discover(&self.settings.path(&self.settings.repo))?;
        for deployment in deployments {
            if !self
                .settings
                .sites
                .iter()
                .any(|s| s.source == deployment.source_folder)
            {
                let port = (4000..65535)
                    .find(|p| !self.settings.sites.iter().any(|s| s.port == *p))
                    .context("no ports available")?;
                self.settings.sites.push(crate::gui_config::Site {
                    label: deployment
                        .source_folder
                        .replace(['/', '-'], "_")
                        .to_uppercase(),
                    source: deployment.source_folder,
                    port,
                    enabled: false,
                });
            }
        }
        // Keep one order for the dashboard, the CLI and the saved file, matching
        // the sorted SourceFolder order Preview documents for ports.
        self.settings.sites.sort_by(|left, right| {
            left.source
                .to_ascii_lowercase()
                .cmp(&right.source.to_ascii_lowercase())
        });
        Ok(())
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Workspace");
        ui.small("Settings apply to the next session.");
        ui.add_space(12.0);
        ui.add_enabled_ui(self.worker.is_none(), |ui| {
            ui.label("ORC repository");
            path_field(ui, &mut self.settings.repo);
            if ui.button("Discover sites").clicked() {
                self.error = self.discover().err().map(|e| format!("{e:#}")).unwrap_or_default();
            }
            ui.add_space(12.0);
            ui.label("Settings file");
            ui.add(egui::Label::new(RichText::new(self.settings.file.display().to_string()).small()).wrap());
            ui.horizontal(|ui| {
                if ui.button("Load…").clicked()
                    && let Some(path) = rfd::FileDialog::new().set_title("Load Preview .env").pick_file() {
                        self.load(path);
                    }
                if ui.button("Reload").clicked() { self.load(self.settings.file.clone()); }
                if ui.button("Save").on_hover_text("Write these choices to the displayed .env; no source files are changed.").clicked() {
                    self.error = self.settings.save().err().map(|e| format!("{e:#}")).unwrap_or_default();
                    if self.error.is_empty() { self.log("Preview".into(), "Saved dashboard settings.".into()); }
                }
            });
            ui.add_space(14.0);
            egui::CollapsingHeader::new("Cache & output").default_open(true).show(ui, |ui| {
                if ui.checkbox(&mut self.persistent_cache, "Reuse framework downloads").changed() {
                    self.settings.cache = if self.persistent_cache { ".orc-preview-cache".into() } else { String::new() };
                }
                if self.persistent_cache {
                    path_field(ui, &mut self.settings.cache);
                    ui.small("Retains gems, Bun packages, uv environments and themes. Uncheck for a fresh session; existing caches are not deleted.");
                } else {
                    ui.small("Disposable: downloads and environments are removed when the session ends.");
                }
                ui.add_space(8.0);
                if ui.checkbox(&mut self.persistent_output, "Keep rendered mirrors").changed() {
                    self.settings.output = if self.persistent_output { "out".into() } else { String::new() };
                }
                if self.persistent_output {
                    path_field(ui, &mut self.settings.output);
                    ui.small("Native output/dependency folders remain warm. Never point this at a source checkout.");
                }
            });
            egui::CollapsingHeader::new("Runtime settings").show(ui, |ui| {
                ui.label(".NET executable"); ui.text_edit_singleline(&mut self.settings.dotnet);
                ui.label("PowerShell executable"); ui.text_edit_singleline(&mut self.settings.powershell);
                ui.horizontal(|ui| { ui.label("Save debounce"); ui.add(egui::DragValue::new(&mut self.settings.settle).range(25..=5000).suffix(" ms")); });
            });
        });
        ui.add_space(12.0);
        if !self.output.is_empty() {
            ui.separator();
            ui.label("Session paths");
            for (label, path) in [
                ("Rendered output", &self.output),
                ("Framework cache", &self.cache),
            ] {
                if ui.button(label).on_hover_text(path).clicked() {
                    open_folder(Path::new(path));
                }
            }
        }
        ui.add_space(10.0);
        ui.small("Refresh reconciles source files and restarts that framework. Ordinary saves still use its native live reload.");
    }

    fn load(&mut self, path: PathBuf) {
        match Settings::load(path) {
            Ok(settings) => {
                self.persistent_cache = !settings.cache.is_empty();
                self.persistent_output = !settings.output.is_empty();
                self.settings = settings;
                self.error.clear();
            }
            Err(error) => self.error = format!("{error:#}"),
        }
    }

    fn sites_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Sites");
            ui.weak("Frameworks run in the background");
        });
        ui.add_space(8.0);
        // Size the list to its rows instead of a fixed 290 px cap, while leaving
        // the log panel a usable strip below it.
        let wanted = (self.settings.sites.len() + 1) as f32 * 52.0 + 12.0;
        let height = wanted.min((ui.available_height() - 120.0).clamp(180.0, 640.0));
        egui::ScrollArea::vertical().max_height(height).show(ui, |ui| {
            egui::Grid::new("site_grid").num_columns(6).striped(true).spacing([20.0, 12.0]).min_row_height(30.0).show(ui, |ui| {
                ui.strong("Use"); ui.strong("Source / framework"); ui.strong("Port"); ui.strong("Status"); ui.strong("Server"); ui.strong("Preview"); ui.end_row();
                let mut action = None;
                for site in &mut self.settings.sites {
                    let state = self.states.get(&site.source);
                    ui.add_enabled(self.worker.is_none(), egui::Checkbox::without_text(&mut site.enabled));
                    ui.vertical(|ui| { ui.strong(&site.source); ui.small(state.map(|s| s.framework.as_str()).unwrap_or("Discovered at render time")); });
                    ui.add_enabled(self.worker.is_none(), egui::DragValue::new(&mut site.port).range(1..=65535));
                    let online = state.is_some_and(|s| s.online);
                    let label = state.map(|s| s.state.as_str()).unwrap_or("Idle");
                    ui.colored_label(if online { Color32::from_rgb(76, 193, 157) } else { ui.visuals().weak_text_color() }, label);
                    ui.horizontal(|ui| {
                        let available = self.ready && site.enabled && !matches!(label, "Refreshing" | "Stopping");
                        if ui.add_enabled(available, egui::Button::new("Refresh"))
                            .on_hover_text("Re-render this mirror and restart its framework with current configuration.").clicked() {
                            action = Some(Control::Refresh { site: site.source.clone() });
                        }
                        let stopped = state.is_some_and(|s| s.state == "Stopped" || s.state.starts_with("Exited") || s.state.starts_with("Failed"));
                        if ui.add_enabled(available, egui::Button::new(if stopped { "Start" } else { "Stop" })).clicked() {
                            action = Some(if stopped { Control::Start { site: site.source.clone() } } else { Control::StopSite { site: site.source.clone() } });
                        }
                    });
                    ui.add_enabled_ui(online, |ui| { ui.hyperlink_to("Open ↗", format!("http://127.0.0.1:{}", site.port)); });
                    ui.end_row();
                }
                if let Some(action) = action { self.control(action); }
            });
        });
    }

    fn logs_panel(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        ui.horizontal(|ui| {
            ui.heading("Live logs");
            egui::ComboBox::from_id_salt("log_site")
                .selected_text(if self.filter.is_empty() {
                    "All sites"
                } else {
                    &self.filter
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.filter, String::new(), "All sites");
                    ui.selectable_value(&mut self.filter, "Preview".into(), "Coordinator");
                    for site in &self.settings.sites {
                        ui.selectable_value(&mut self.filter, site.source.clone(), &site.source);
                    }
                });
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Filter logs")
                    .desired_width(130.0),
            );
            ui.checkbox(&mut self.follow, "Follow");
            if ui.button("Copy").clicked() {
                ui.ctx().copy_text(self.log_text());
            }
            if ui.button("Save…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .set_file_name("preview.log")
                    .save_file()
                && let Err(error) = std::fs::write(path, self.log_text())
            {
                self.error = error.to_string();
            }
            if ui.button("Clear").clicked() {
                self.logs.clear();
            }
        });
        let search = self.search.to_lowercase();
        let lines: Vec<_> = self
            .logs
            .iter()
            .filter(|l| {
                (self.filter.is_empty() || l.site == self.filter)
                    && (search.is_empty() || l.text.to_lowercase().contains(&search))
            })
            .collect();
        egui::Frame::new()
            .fill(if self.light {
                Color32::from_rgb(240, 243, 247)
            } else {
                Color32::from_rgb(12, 17, 25)
            })
            .inner_margin(12)
            .corner_radius(8)
            .show(ui, |ui| {
                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .stick_to_bottom(self.follow)
                    .show_rows(ui, 18.0, lines.len(), |ui, rows| {
                        for row in rows {
                            let line = lines[row];
                            ui.monospace(format!(
                                "{:02}:{:02}  [{}] {}",
                                line.elapsed / 60,
                                line.elapsed % 60,
                                line.site,
                                line.text
                            ));
                        }
                    });
            });
    }
    fn log_text(&self) -> String {
        self.logs
            .iter()
            .filter(|l| self.filter.is_empty() || l.site == self.filter)
            .map(|l| format!("[{}s] [{}] {}", l.elapsed, l.site, l.text))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl eframe::App for Dashboard {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.pump(ctx);
        if ctx.input(|i| i.viewport().close_requested()) && self.worker.is_some() {
            self.closing = true;
            self.stop();
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if self.closing && self.worker.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        egui::TopBottomPanel::top("top")
            .frame(
                egui::Frame::new()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(20),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("PREVIEW")
                                .size(26.0)
                                .strong()
                                .color(Color32::from_rgb(100, 174, 240)),
                        );
                        ui.weak("Your sites. One window.");
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .button(if self.light { "Dark" } else { "Light" })
                            .clicked()
                        {
                            self.light = !self.light;
                            ctx.set_visuals(if self.light {
                                egui::Visuals::light()
                            } else {
                                egui::Visuals::dark()
                            });
                        }
                        if self.worker.is_some() {
                            if ui
                                .add_enabled(
                                    self.stopping.is_none(),
                                    egui::Button::new("Stop session"),
                                )
                                .clicked()
                            {
                                self.stop();
                            }
                            if self.stopping.is_some() {
                                ui.spinner();
                                ui.label("Stopping & cleaning up…");
                            } else if !self.ready {
                                ui.spinner();
                                ui.label("Preparing…");
                            }
                        } else if ui
                            .button(RichText::new("▶  Start selected").strong())
                            .clicked()
                        {
                            self.start(ctx);
                        }
                    });
                });
            });
        egui::SidePanel::left("settings")
            .exact_width(300.0)
            .resizable(false)
            .show(ctx, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| self.settings_panel(ui));
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(20))
            .show(ctx, |ui| {
                if !self.error.is_empty() {
                    ui.colored_label(Color32::from_rgb(233, 122, 122), &self.error);
                    ui.add_space(8.0);
                }
                self.sites_panel(ui);
                ui.add_space(16.0);
                self.logs_panel(ui);
            });
        // No timer of ours: the coordinator's pipes and the probe thread ask for frames
        // when they have something, egui repaints for itself while a spinner is shown,
        // and input repaints the panels. With a session running and nothing happening
        // the UI thread sleeps inside winit's Wayland poll, which is what keeps
        // Hyprland's ping answered.
    }
}
impl Drop for Dashboard {
    fn drop(&mut self) {
        // The normal close path stays responsive until graceful shutdown finishes.
        // Abnormal teardown still kills the job before deleting its owned session.
        self.worker = None;
    }
}

/// The dashboard relaunches this executable as its hidden coordinator. Replacing
/// a running binary on Linux leaves `current_exe` pointing at a deleted path, so
/// re-exec through /proc/self/exe and keep the image that is already in memory.
fn self_image() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let image = Path::new("/proc/self/exe");
        if image.is_file() {
            return Ok(image.to_path_buf());
        }
    }
    std::env::current_exe().context("locate the running Preview executable")
}

fn path_field(ui: &mut egui::Ui, value: &mut String) {
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(value).desired_width(ui.available_width() - 36.0));
        if ui.button("…").on_hover_text("Browse folder").clicked()
            && let Some(path) = rfd::FileDialog::new().pick_folder()
        {
            *value = path.display().to_string();
        }
    });
}
fn open_folder(path: &Path) {
    #[cfg(windows)]
    let mut command = Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = Command::new("xdg-open");
    process_tree::quiet(&mut command).arg(path);
    let _ = command.spawn();
}

pub fn run(args: Args) -> Result<()> {
    if args.single_dir.is_some() {
        bail!(
            "The dashboard manages ORC topology. Standalone --single-dir previews remain available via the CLI."
        );
    }
    let file = config_file(args.config.as_deref());
    let loaded = Settings::load(file.clone());
    let mut initial_error = String::new();
    let mut settings = match loaded {
        Ok(settings) => settings,
        Err(error) => {
            initial_error = format!("{error:#}");
            // Open a usable window even when a hand-edited .env contains an error.
            let fallback = file.with_file_name(".env.example");
            let mut defaults = Settings::load(fallback)?;
            defaults.file = file;
            defaults
        }
    };
    if let Some(repo) = args.orc_dir {
        settings.repo = std::path::absolute(repo)?.display().to_string();
    }
    let options = eframe::NativeOptions {
        // The Wayland application ID is the window class the compositor reports. Left
        // unset, Hyprland names the window "(unknown)" in its own dialogs and no window
        // rule can select Preview.
        viewport: egui::ViewportBuilder::default()
            .with_app_id("orc-preview")
            .with_inner_size([1200.0, 790.0])
            .with_min_inner_size([960.0, 640.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "Preview — ORC",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            cc.egui_ctx.style_mut(|style| {
                style.spacing.item_spacing = egui::vec2(10.0, 8.0);
                style.spacing.button_padding = egui::vec2(10.0, 6.0);
            });
            let mut app = Dashboard::new(settings);
            app.error = [initial_error.as_str(), app.error.as_str()]
                .into_iter()
                .filter(|message| !message.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("native dashboard: {e}"))
}
