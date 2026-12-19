//! Native standalone Windows interface for the Rust preview.
use anyhow::{Context, Result};
use book_resale_finder::{
    ebay::EbayClient,
    files::estimate,
    model::{Config, Credentials, Estimate, OutputFormat, Progress, ScanOptions, Summary},
    scan::scan,
    settings::{
        Preferences, load_config, load_credentials, load_preferences, resolve_path,
        save_credentials, save_preferences,
    },
};
use chrono::{DateTime, Local};
use eframe::egui::{self, Button, ComboBox, DragValue, RichText, ThemePreference};
use std::{
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

const APP_TITLE: &str = "Ebay Deal Finder";

pub fn run() -> Result<()> {
    run_inner(false)
}

/// Exercise the real renderer and window setup without reading credentials or
/// preferences, saving anything, or making a network request.
pub fn run_smoke() -> Result<()> {
    run_inner(true)
}

fn run_inner(smoke: bool) -> Result<()> {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/deal-finder.png"))
        .map_err(|error| anyhow::anyhow!("Could not load the finder icon: {error}"))?;
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([760.0, 650.0])
            .with_min_inner_size([700.0, 460.0]),
        ..Default::default()
    };
    eframe::run_native(
        APP_TITLE,
        native,
        Box::new(move |creation| Ok(Box::new(Finder::new(&creation.egui_ctx, smoke)))),
    )
    .map_err(|error| anyhow::anyhow!("Could not open the finder window: {error}"))
}

struct ScanJob {
    done: Receiver<Result<Summary>>,
    latest: Arc<Mutex<Option<Progress>>>,
    cancel: Arc<AtomicBool>,
    started: Instant,
}

struct EstimateJob {
    generation: u64,
    done: Receiver<Result<Estimate>>,
}

#[derive(Default)]
struct CredentialDialog {
    id: String,
    secret: String,
    message: String,
    start_after_save: bool,
}

struct Finder {
    config: Config,
    preferences: Preferences,
    input: String,
    estimate_text: String,
    estimate_generation: u64,
    estimate_due: Option<Instant>,
    estimates: Vec<EstimateJob>,
    status: String,
    progress: Progress,
    summary: Option<Summary>,
    scan: Option<ScanJob>,
    dialog: Option<CredentialDialog>,
    close_after_scan: bool,
    smoke: bool,
    smoke_rendered: bool,
}

impl Finder {
    fn new(ctx: &egui::Context, smoke: bool) -> Self {
        let (config, preferences) = if smoke {
            let config = Config::default();
            let prefs = Preferences {
                theme: "auto".to_owned(),
                include_shipping: config.include_shipping,
                retry_unmatched: config.fallback_to_search,
                output_format: config.output_format,
                quota_reserve: config.quota_reserve,
                input_file: config.input_csv.clone(),
            };
            (config, prefs)
        } else {
            let config = load_config();
            let prefs = load_preferences(&config);
            (config, prefs)
        };
        ctx.set_theme(theme_preference(&preferences.theme));
        Self {
            input: if preferences.input_file.as_os_str().is_empty() {
                config.input_csv.to_string_lossy().into_owned()
            } else {
                preferences.input_file.to_string_lossy().into_owned()
            },
            config,
            preferences,
            estimate_text: "Choose a CSV to estimate API usage.".to_owned(),
            estimate_generation: 0,
            estimate_due: (!smoke).then(Instant::now),
            estimates: Vec::new(),
            status: "Ready".to_owned(),
            progress: Progress::default(),
            summary: None,
            scan: None,
            dialog: None,
            close_after_scan: false,
            smoke,
            smoke_rendered: false,
        }
    }

    fn changed_preferences(&mut self, ctx: &egui::Context, estimate_changed: bool) {
        self.preferences.input_file = self.input.trim().into();
        if let Err(error) = save_preferences(&self.preferences) {
            self.status = format!("Could not save preferences: {error}");
        }
        if estimate_changed {
            self.estimate_generation = self.estimate_generation.wrapping_add(1);
            self.estimate_due = Some(Instant::now() + Duration::from_millis(250));
            self.estimate_text = "Estimating calls…".to_owned();
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn tick_estimates(&mut self, ctx: &egui::Context) {
        if let Some(due) = self.estimate_due {
            if due > Instant::now() {
                ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
            } else if self.estimates.len() < 2 {
                self.estimate_due = None;
                let input = self.input.trim();
                if input.is_empty() {
                    self.estimate_text = "Choose a CSV to estimate API usage.".to_owned();
                } else {
                    let path = resolve_path(Path::new(input));
                    if !path.is_file() {
                        self.estimate_text = "Choose a valid CSV to estimate API usage.".to_owned();
                        return;
                    }
                    let retry = self.preferences.retry_unmatched;
                    let shipping = self.preferences.include_shipping;
                    let limit = self.config.shipping_item_limit;
                    let (tx, rx) = mpsc::channel();
                    let repaint = ctx.clone();
                    match thread::Builder::new()
                        .name("estimate-calls".into())
                        .spawn(move || {
                            let _ = tx.send(estimate(&path, retry, shipping, limit));
                            repaint.request_repaint();
                        }) {
                        Ok(_) => self.estimates.push(EstimateJob {
                            generation: self.estimate_generation,
                            done: rx,
                        }),
                        Err(error) => {
                            self.estimate_text = format!("Could not start the estimate: {error}")
                        }
                    }
                }
            }
        }
        let generation = self.estimate_generation;
        let mut fresh = None;
        self.estimates.retain(|job| match job.done.try_recv() {
            Ok(value) => {
                if generation == job.generation {
                    fresh = Some(value);
                }
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => {
                if generation == job.generation {
                    fresh = Some(Err(anyhow::anyhow!("Estimate worker stopped")));
                }
                false
            }
        });
        if let Some(value) = fresh {
            self.estimate_text = match value {
                Ok(e) => estimate_label(&e),
                Err(error) => format!("Could not estimate this CSV: {error}"),
            };
        }
        if self.estimate_due.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn start_or_prompt(&mut self, ctx: &egui::Context) {
        if !self.valid_input() {
            self.status = "Choose an existing CSV file first.".to_owned();
            return;
        }
        if let Some(credentials) = load_credentials() {
            self.start(ctx, credentials);
        } else {
            self.dialog = Some(CredentialDialog {
                start_after_save: true,
                ..Default::default()
            });
        }
    }

    fn valid_input(&self) -> bool {
        let path = self.input.trim();
        !path.is_empty() && resolve_path(Path::new(path)).is_file()
    }

    fn start(&mut self, ctx: &egui::Context, credentials: Credentials) {
        if self.scan.is_some() {
            return;
        }
        let opts = ScanOptions {
            input_file: resolve_path(Path::new(self.input.trim())),
            output_dir: resolve_path(&self.config.output_dir),
            include_shipping: self.preferences.include_shipping,
            retry_unmatched: self.preferences.retry_unmatched,
            output_format: self.preferences.output_format,
            quota_reserve: self.preferences.quota_reserve,
        };
        let config = self.config.clone();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let latest = Arc::new(Mutex::new(None));
        let worker_latest = latest.clone();
        let repaint = ctx.clone();
        let started = Instant::now();
        let spawn = thread::Builder::new()
            .name("ebay-scan".into())
            .spawn(move || {
                let result = EbayClient::new(&config, credentials, worker_cancel.clone()).and_then(
                    |client| {
                        scan(&config, &opts, &client, &worker_cancel, |progress| {
                            if let Ok(mut slot) = worker_latest.lock() {
                                *slot = Some(progress);
                            }
                            repaint.request_repaint();
                        })
                    },
                );
                let _ = tx.send(result);
                repaint.request_repaint();
            });
        match spawn {
            Ok(_) => {
                self.status = "Starting scan…".to_owned();
                self.progress = Progress::default();
                self.summary = None;
                self.scan = Some(ScanJob {
                    done: rx,
                    latest,
                    cancel,
                    started,
                });
            }
            Err(error) => self.status = format!("Could not start the scan: {error}"),
        }
    }

    fn cancel_scan(&mut self, closing: bool) {
        if let Some(job) = &self.scan {
            job.cancel.store(true, Ordering::Relaxed);
            self.status = if closing {
                "Cancelling before exit…".to_owned()
            } else {
                "Cancelling after active requests finish…".to_owned()
            };
        }
    }

    fn tick_scan(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.scan else { return };
        let cancelling = job.cancel.load(Ordering::Relaxed);
        if let Ok(mut latest) = job.latest.lock()
            && let Some(progress) = latest.take()
        {
            if !cancelling {
                self.status = format!("{}: {}", progress.status, progress.current_identifier);
            }
            self.progress = progress;
        }
        let result = match job.done.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(250));
                return;
            }
            Err(TryRecvError::Disconnected) => {
                Err(anyhow::anyhow!("Scan worker stopped unexpectedly."))
            }
        };
        self.scan = None;
        match result {
            Ok(summary) => {
                self.status = if summary.stopped_for_quota {
                    "Scan stopped safely at the shared quota reserve.".to_owned()
                } else {
                    "Scan complete.".to_owned()
                };
                self.summary = Some(summary);
            }
            Err(_) if cancelling => self.status = "Scan cancelled.".to_owned(),
            Err(error) => self.status = format!("Scan failed: {error}"),
        }
        if self.close_after_scan {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn input_ui(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        ui.add_enabled_ui(self.scan.is_none(), |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Input CSV").strong());
                let width = (ui.available_width() - 86.0 - ui.spacing().item_spacing.x).max(80.0);
                changed |= ui
                    .add_sized([width, 28.0], egui::TextEdit::singleline(&mut self.input))
                    .changed();
                if ui.add_sized([86.0, 28.0], Button::new("Browse…")).clicked()
                    && let Some(path) = rfd::FileDialog::new().add_filter("CSV files", &["csv"]).pick_file()
                {
                    self.input = path.to_string_lossy().into_owned();
                    changed = true;
                }
            });
            changed |= ui.checkbox(&mut self.preferences.retry_unmatched,
                "Retry unmatched ISBNs with a broader search (recommended)").changed();
            changed |= ui.checkbox(&mut self.preferences.include_shipping,
                "Include shipping when choosing the best price").on_hover_text(
                "Extra item-detail calls are only made when a search result omits shipping. Both call types share the same eBay Browse quota.").changed();
            ui.horizontal_wrapped(|ui| {
                ui.label("Output");
                ComboBox::from_id_salt("output-format")
                    .selected_text(output_label(self.preferences.output_format))
                    .show_ui(ui, |ui| {
                        for format in [OutputFormat::Csv, OutputFormat::Xlsx, OutputFormat::Both] {
                            changed |= ui.selectable_value(&mut self.preferences.output_format,
                                format, output_label(format)).changed();
                        }
                    });
                ui.separator();
                ui.label("Stop with at least");
                changed |= ui.add(DragValue::new(&mut self.preferences.quota_reserve)
                    .range(0..=1_000_000_u64)).changed();
                ui.label("Browse calls remaining").on_hover_text(
                    "The reserve applies to the combined daily Browse quota. Set to zero for no extra buffer.");
            });
        });
        if changed {
            self.changed_preferences(ui.ctx(), true);
        }
        ui.add_space(3.0);
        ui.separator();
        ui.label(&self.estimate_text);
    }

    fn scan_ui(&mut self, ui: &mut egui::Ui) {
        let progress = &self.progress;
        let (done, total, found, search_calls) = match &self.summary {
            Some(s) => (
                s.total_identifiers.saturating_sub(s.skipped),
                s.total_identifiers,
                s.found,
                s.counts.search,
            ),
            None => (
                progress.completed,
                progress.total,
                progress.found,
                progress.counts.search,
            ),
        };
        let quota = self
            .summary
            .as_ref()
            .and_then(|s| s.quota.remaining)
            .map(|value| {
                if self.summary.as_ref().is_some_and(|s| s.quota.estimated) {
                    format!("{value} (est.)")
                } else {
                    value.to_string()
                }
            })
            .unwrap_or_else(|| "—".to_owned());
        let fraction = if total > 0 {
            done as f32 / total as f32
        } else {
            0.0
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&self.status).strong());
            let elapsed = self
                .scan
                .as_ref()
                .map(|job| job.started.elapsed().as_secs())
                .or_else(|| self.summary.as_ref().map(|s| s.elapsed_seconds as u64));
            if let Some(seconds) = elapsed {
                ui.separator();
                ui.label(
                    RichText::new(format!("Elapsed {:02}:{:02}", seconds / 60, seconds % 60))
                        .weak(),
                );
            }
        });
        ui.add(
            egui::ProgressBar::new(fraction.clamp(0.0, 1.0))
                .desired_height(14.0)
                .show_percentage(),
        );
        ui.add_space(2.0);
        ui.columns(4, |cols| {
            stat(
                &mut cols[0],
                "Processed",
                if total > 0 {
                    format!("{done} / {total}")
                } else {
                    "—".to_owned()
                },
            );
            stat(&mut cols[1], "Matches", found.to_string());
            stat(&mut cols[2], "Search calls", search_calls.to_string());
            stat(&mut cols[3], "Browse quota remaining", quota);
        });
    }

    fn summary_ui(&mut self, ui: &mut egui::Ui) {
        let Some(summary) = &self.summary else {
            ui.weak("Results and quota details will appear here.");
            return;
        };
        ui.label(format!(
            "{} matched · {} no match · {} failed · {} not scanned",
            summary.found, summary.no_match, summary.failed, summary.skipped,
        ));
        let detail = summary.counts.detail;
        if self.preferences.include_shipping || detail > 0 {
            ui.label(format!(
                "Browse calls: {} search + {detail} item detail = {} total",
                summary.counts.search,
                summary.counts.total()
            ));
        } else {
            ui.label(format!("Browse calls used: {}", summary.counts.total()));
        }
        if let Some(reset) = &summary.quota.reset_at {
            ui.label(format!("Browse quota resets {}", local_reset(reset)));
        }
        for warning in &summary.warnings {
            ui.label(warning);
        }
        for path in &summary.output_files {
            ui.label(
                RichText::new(path.display().to_string())
                    .monospace()
                    .small(),
            );
        }
    }

    fn credential_ui(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        let response = egui::Modal::new(egui::Id::new("ebay-credentials")).show(ctx, |ui| {
            ui.set_min_width(340.0);
            ui.heading("eBay credentials");
            ui.label("Enter the production key pair from the eBay Developer Program.");
            ui.label("Keys are stored in Windows Credential Manager.");
            ui.label("Client ID (App ID)");
            ui.add(
                egui::TextEdit::singleline(&mut dialog.id)
                    .password(true)
                    .desired_width(320.0),
            );
            ui.label("Client secret (Cert ID)");
            ui.add(
                egui::TextEdit::singleline(&mut dialog.secret)
                    .password(true)
                    .desired_width(320.0),
            );
            if !dialog.message.is_empty() {
                ui.label(&dialog.message);
            }
            ui.horizontal(|ui| {
                let complete = !dialog.id.trim().is_empty() && !dialog.secret.trim().is_empty();
                save = ui
                    .add_enabled(complete, Button::new("Save credentials"))
                    .clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if save {
            let credentials = Credentials {
                client_id: dialog.id.trim().to_owned(),
                client_secret: dialog.secret.trim().to_owned(),
            };
            let start = dialog.start_after_save;
            if save_credentials(&credentials).is_ok() {
                self.dialog = None;
                self.status = "eBay credentials updated.".to_owned();
                if start {
                    self.start(ctx, credentials);
                }
            } else {
                dialog.message =
                    "Could not save the keys in Windows Credential Manager.".to_owned();
            }
        } else if cancel || response.should_close() {
            self.dialog = None;
        }
    }

    fn controls_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let active = self.scan.is_some();
            let caption = if self.summary.is_some() {
                "Run again"
            } else {
                "Start scan"
            };
            let can_start = !active && !self.input.trim().is_empty();
            if ui
                .add_enabled(
                    can_start,
                    Button::new(RichText::new(caption).strong().color(if can_start {
                        egui::Color32::WHITE
                    } else {
                        ui.visuals().text_color()
                    }))
                    .fill(if can_start {
                        egui::Color32::from_rgb(20, 108, 66)
                    } else {
                        ui.visuals().widgets.inactive.bg_fill
                    })
                    .min_size(egui::vec2(145.0, 36.0)),
                )
                .clicked()
            {
                self.start_or_prompt(ui.ctx());
            }
            let cancelling = self
                .scan
                .as_ref()
                .is_some_and(|job| job.cancel.load(Ordering::Relaxed));
            if ui
                .add_enabled(active && !cancelling, Button::new("Cancel"))
                .clicked()
            {
                self.cancel_scan(false);
            }
            let result_files = self
                .summary
                .as_ref()
                .map(|s| s.output_files.clone())
                .unwrap_or_default();
            if let [path] = result_files.as_slice() {
                if ui.button("Open result").clicked() {
                    self.open_result(path);
                }
            } else if !result_files.is_empty() {
                ui.menu_button("Open result…", |ui| {
                    for path in &result_files {
                        let label = path
                            .extension()
                            .and_then(OsStr::to_str)
                            .map(str::to_uppercase)
                            .unwrap_or_else(|| "Result".to_owned());
                        if ui.button(label).clicked() {
                            self.open_result(path);
                            ui.close();
                        }
                    }
                });
            }
            let output_dir = resolve_path(&self.config.output_dir);
            if ui
                .add_enabled(output_dir.is_dir(), Button::new("Open output folder"))
                .clicked()
            {
                self.open_result(&output_dir);
            }
        });
    }

    fn open_result(&mut self, path: &Path) {
        if let Err(error) = open_path(path) {
            self.status = format!("Could not open result: {error}");
        }
    }
}

impl eframe::App for Finder {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.smoke {
            // Wait until the first frame has rendered before requesting close.
            if self.smoke_rendered {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.heading(APP_TITLE);
                });
                self.smoke_rendered = true;
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            return;
        }
        if self.scan.is_some() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_after_scan = true;
            self.cancel_scan(true);
        }
        self.tick_estimates(ctx);
        self.tick_scan(ctx);
        egui::TopBottomPanel::top("heading").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading(APP_TITLE);
                ui.weak("Rust preview");
                ui.separator();
                ui.label("Theme");
                let old = self.preferences.theme.clone();
                ComboBox::from_id_salt("theme")
                    .selected_text(theme_label(&self.preferences.theme))
                    .show_ui(ui, |ui| {
                        for (value, title) in
                            [("auto", "Auto"), ("light", "Light"), ("dark", "Dark")]
                        {
                            ui.selectable_value(
                                &mut self.preferences.theme,
                                value.to_owned(),
                                title,
                            );
                        }
                    });
                if old != self.preferences.theme {
                    ctx.set_theme(theme_preference(&self.preferences.theme));
                    self.changed_preferences(ctx, false);
                }
                if ui
                    .add_enabled(self.scan.is_none(), Button::new("Credentials…"))
                    .clicked()
                {
                    self.dialog = Some(CredentialDialog::default());
                }
            });
        });
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(egui::Margin::same(14)))
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        section(ui, "INPUT AND API USAGE", |ui| self.input_ui(ui));
                        ui.add_space(8.0);
                        section(ui, "SCAN", |ui| {
                            self.scan_ui(ui);
                            ui.add_space(2.0);
                            inset(ui, |ui| {
                                ui.label(RichText::new("Results").strong());
                                self.summary_ui(ui);
                            });
                            ui.add_space(2.0);
                            self.controls_ui(ui);
                        });
                        ui.add_space(2.0);
                        ui.weak(concat!("Version ", env!("CARGO_PKG_VERSION")));
                    });
            });
        self.credential_ui(ctx);
    }
}

fn section(ui: &mut egui::Ui, title: &str, content: impl FnOnce(&mut egui::Ui)) {
    let fill = if ui.visuals().dark_mode {
        egui::Color32::from_rgb(34, 37, 40)
    } else {
        egui::Color32::from_rgb(250, 251, 252)
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(10)
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.label(RichText::new(title).size(14.0).strong());
            content(ui);
        });
}

fn inset(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    let fill = if ui.visuals().dark_mode {
        egui::Color32::from_rgb(27, 30, 33)
    } else {
        egui::Color32::from_rgb(237, 241, 245)
    };
    egui::Frame::new()
        .fill(fill)
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(9, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            content(ui);
        });
}

fn stat(ui: &mut egui::Ui, label: &str, value: String) {
    inset(ui, |ui| {
        ui.label(label);
        ui.label(RichText::new(value).size(17.0).strong());
    });
}

fn estimate_label(e: &Estimate) -> String {
    let search = if e.search_min == e.search_max {
        e.search_min.to_string()
    } else {
        format!("{}–{}", e.search_min, e.search_max)
    };
    let detail = if e.item_detail_max > 0 {
        format!(", plus up to {} item-detail calls", e.item_detail_max)
    } else {
        String::new()
    };
    format!(
        "{} rows, {} unique listings to look up. Estimated search calls: {search}{detail}. Maximum {} shared Browse calls.",
        e.total_identifiers,
        e.unique_identifiers,
        e.total_max()
    )
}

fn local_reset(value: &str) -> String {
    DateTime::parse_from_rfc3339(value)
        .map(|time| {
            time.with_timezone(&Local)
                .format("%b %-d at %-I:%M %p %Z")
                .to_string()
        })
        .unwrap_or_else(|_| value.to_owned())
}

fn theme_preference(current: &str) -> ThemePreference {
    match current {
        "light" => ThemePreference::Light,
        "dark" => ThemePreference::Dark,
        _ => ThemePreference::System,
    }
}

fn theme_label(current: &str) -> &'static str {
    match current {
        "light" => "Light",
        "dark" => "Dark",
        _ => "Auto",
    }
}

fn output_label(format: OutputFormat) -> &'static str {
    match format {
        OutputFormat::Csv => "CSV",
        OutputFormat::Xlsx => "XLSX",
        OutputFormat::Both => "CSV and XLSX",
    }
}

fn open_path(path: &Path) -> Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let resolved = path
        .canonicalize()
        .context("The file or folder is unavailable")?;
    // Explorer and associated apps expect a regular Win32 path rather than a
    // verbatim path for normal local files. Prefer the original absolute path.
    let target = if path.is_absolute() { path } else { &resolved };
    let wide: Vec<u16> = target.as_os_str().encode_wide().chain([0]).collect();
    let verb: [u16; 5] = [111, 112, 101, 110, 0]; // "open"
    let status = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    } as isize;
    anyhow::ensure!(status > 32, "Windows returned error {status}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_estimate_explains_the_shared_budget() {
        let estimate = Estimate {
            total_identifiers: 14,
            unique_identifiers: 10,
            isbn_identifiers: 7,
            search_min: 10,
            search_max: 17,
            item_detail_max: 30,
        };
        let label = estimate_label(&estimate);
        assert!(label.contains("14 rows"));
        assert!(label.contains("10–17"));
        assert!(label.contains("30 item-detail calls"));
        assert!(label.contains("47 shared Browse calls"));
    }

    #[test]
    fn invalid_quota_reset_is_kept_readable() {
        assert_eq!(local_reset("unknown"), "unknown");
    }

    #[test]
    fn auto_theme_follows_windows() {
        assert_eq!(theme_preference("auto"), ThemePreference::System);
    }
}
