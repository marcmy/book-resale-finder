//! Native Windows interface for Ebay Deal Finder.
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
use eframe::egui::{self, Button, Color32, ComboBox, DragValue, RichText, ThemePreference};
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
const TITLE_FONT: &str = "finder-title";
// Leave room for a normal completed scan, including a wrapped output path.
const WINDOW_SIZE: [f32; 2] = [740.0, 635.0];
const MIN_WINDOW_SIZE: [f32; 2] = [620.0, 460.0];
const ACTION_HEIGHT: f32 = 36.0;
// Use the teal from the reference window trim for the filled controls.
const ACCENT: Color32 = Color32::from_rgb(0, 128, 135);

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
            .with_inner_size(WINDOW_SIZE)
            .with_min_inner_size(MIN_WINDOW_SIZE),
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
    credentials_available: bool,
}

impl CredentialDialog {
    fn status(&self) -> &str {
        if !self.message.is_empty() {
            &self.message
        } else if self.credentials_available {
            "eBay credentials are available. The fields below are only for replacements."
        } else {
            "No eBay credentials found."
        }
    }

    fn mark_saved(&mut self) {
        self.id.clear();
        self.secret.clear();
        self.credentials_available = true;
        self.message = "Saved in Windows Credential Manager.".to_owned();
    }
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
        set_title_font(ctx);
        ctx.set_visuals_of(egui::Theme::Dark, palette(true).visuals(true));
        ctx.set_visuals_of(egui::Theme::Light, palette(false).visuals(false));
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
                let width = (ui.available_width() - 86.0 - ui.spacing().item_spacing.x).max(80.0);
                changed |= ui
                    .add_sized(
                        [width, 28.0],
                        egui::TextEdit::singleline(&mut self.input)
                            .hint_text("Choose an input CSV…"),
                    )
                    .on_hover_text("Input CSV")
                    .changed();
                if ui.add_sized([86.0, 28.0], Button::new("Browse…")).clicked()
                    && let Some(path) = rfd::FileDialog::new().add_filter("CSV files", &["csv"]).pick_file()
                {
                    self.input = path.to_string_lossy().into_owned();
                    changed = true;
                }
            });
            changed |= accent_checkbox(
                ui,
                &mut self.preferences.retry_unmatched,
                "Retry unmatched ISBNs with a broader search (recommended)",
            ).changed();
            changed |= accent_checkbox(
                ui,
                &mut self.preferences.include_shipping,
                "Include shipping when choosing the best price",
            ).on_hover_text(
                "Extra item-detail calls are only made when a search result omits shipping. Both call types share the same eBay Browse quota."
            ).changed();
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
            if total > 0 {
                ui.label(format!("{:.0}%", fraction.clamp(0.0, 1.0) * 100.0));
            }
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
                .desired_height(12.0)
                .fill(ACCENT),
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
            // Use the normal body size and wrap even long file paths at narrow widths.
            ui.add(
                egui::Label::new(
                    RichText::new(path.display().to_string())
                        .color(palette(ui.visuals().dark_mode).accent_text),
                )
                .wrap(),
            );
        }
    }

    fn credential_ui(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let id_field = egui::Id::new("finder-ebay-client-id");
        let secret_field = egui::Id::new("finder-ebay-client-secret");
        let forget_fields = || {
            for field in [id_field, secret_field] {
                if let Some(mut state) = egui::TextEdit::load_state(ctx, field) {
                    state.clear_undoer();
                    egui::TextEdit::store_state(ctx, field, state);
                }
            }
        };
        let mut save = false;
        let mut cancel = false;
        let response = egui::Modal::new(egui::Id::new("ebay-credentials")).show(ctx, |ui| {
            ui.set_min_width(340.0);
            ui.heading("eBay credentials");
            ui.label(RichText::new(dialog.status()).strong());
            ui.weak("Existing keys are hidden and are only validated when a scan runs.");
            ui.add_space(6.0);
            ui.label("Client ID (App ID)");
            let id_changed = ui
                .add(
                    egui::TextEdit::singleline(&mut dialog.id)
                        .id(id_field)
                        .password(true)
                        .desired_width(320.0),
                )
                .changed();
            ui.label("Client secret (Cert ID)");
            let secret_changed = ui
                .add(
                    egui::TextEdit::singleline(&mut dialog.secret)
                        .id(secret_field)
                        .password(true)
                        .desired_width(320.0),
                )
                .changed();
            if id_changed || secret_changed {
                dialog.message.clear();
            }
            ui.horizontal(|ui| {
                let complete = !dialog.id.trim().is_empty() && !dialog.secret.trim().is_empty();
                let save_label = if dialog.start_after_save {
                    "Save and start scan"
                } else {
                    "Save credentials"
                };
                save = ui.add_enabled(complete, Button::new(save_label)).clicked();
                let has_edits = !dialog.id.is_empty() || !dialog.secret.is_empty();
                cancel = ui
                    .button(if has_edits { "Cancel" } else { "Close" })
                    .clicked();
            });
        });
        if save {
            let credentials = Credentials {
                client_id: dialog.id.trim().to_owned(),
                client_secret: dialog.secret.trim().to_owned(),
            };
            let start = dialog.start_after_save;
            if save_credentials(&credentials).is_ok() {
                forget_fields();
                if start {
                    self.dialog = None;
                    self.start(ctx, credentials);
                } else {
                    dialog.mark_saved();
                    ctx.request_repaint();
                }
            } else {
                dialog.message =
                    "Could not save the keys in Windows Credential Manager.".to_owned();
                ctx.request_repaint();
            }
        } else if cancel || response.should_close() {
            forget_fields();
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
                        ACCENT
                    } else {
                        ui.visuals().widgets.inactive.bg_fill
                    })
                    .min_size(egui::vec2(145.0, ACTION_HEIGHT)),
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
        self.render(ctx);
    }
}

impl Finder {
    fn render(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(egui::Margin::same(14)))
            .show(ctx, |ui| {
                self.heading_ui(ui);
                ui.add_space(7.0);

                // Scroll the details, not the actions. Shrink the scroll area to its
                // contents when they fit so the footer follows the cards naturally.
                let footer_height = ACTION_HEIGHT
                    + ui.text_style_height(&egui::TextStyle::Body)
                    + 3.0 * ui.spacing().item_spacing.y
                    + 12.0;
                let detail_height = (ui.available_height() - footer_height).max(0.0);
                ui.spacing_mut().scroll.floating = false;
                egui::ScrollArea::vertical()
                    .id_salt("finder-details")
                    .max_height(detail_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        section(ui, "INPUT AND API USAGE", |ui| self.input_ui(ui));
                        ui.add_space(5.0);
                        section(ui, "SCAN", |ui| {
                            self.scan_ui(ui);
                            ui.add_space(2.0);
                            inset(ui, true, |ui| {
                                ui.label(RichText::new("Results").strong());
                                self.summary_ui(ui);
                            });
                        });
                    });
                ui.add_space(6.0);
                self.controls_ui(ui);
                ui.weak(concat!("Version ", env!("CARGO_PKG_VERSION")));
            });
        self.credential_ui(ctx);
    }

    fn heading_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(APP_TITLE)
                    .font(egui::FontId::new(
                        24.0,
                        egui::FontFamily::Name(TITLE_FONT.into()),
                    ))
                    .strong(),
            );
            ui.add_space(8.0);
            ui.weak("Theme");
            let mut changed = false;
            for (value, title) in [("auto", "Auto"), ("light", "Light"), ("dark", "Dark")] {
                changed |= ui
                    .radio_value(&mut self.preferences.theme, value.to_owned(), title)
                    .changed();
            }
            if changed {
                ui.ctx()
                    .set_theme(theme_preference(&self.preferences.theme));
                self.changed_preferences(ui.ctx(), false);
            }
            ui.add_space(4.0);
            if ui
                .add_enabled(self.scan.is_none(), Button::new("Credentials…"))
                .clicked()
            {
                self.dialog = Some(CredentialDialog {
                    credentials_available: load_credentials().is_some(),
                    ..Default::default()
                });
            }
        });
    }
}

fn set_title_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mut title_family = fonts.families[&egui::FontFamily::Proportional].clone();
    // The Qt original used Segoe UI; use the installed bold face for the
    // heading rather than packaging a copy of the Windows font.
    if let Some(bytes) = std::env::var_os("SystemRoot")
        .and_then(|root| std::fs::read(Path::new(&root).join("Fonts").join("segoeuib.ttf")).ok())
    {
        fonts.font_data.insert(
            TITLE_FONT.into(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        title_family.insert(0, TITLE_FONT.into());
    }
    fonts
        .families
        .insert(egui::FontFamily::Name(TITLE_FONT.into()), title_family);
    ctx.set_fonts(fonts);
}

struct Palette {
    background: Color32,
    panel: Color32,
    field: Color32,
    stat: Color32,
    line: Color32,
    text: Color32,
    muted: Color32,
    accent_text: Color32,
}

impl Palette {
    fn visuals(&self, dark: bool) -> egui::Visuals {
        let mut visuals = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        visuals.panel_fill = self.background;
        visuals.window_fill = self.panel;
        visuals.window_stroke.color = self.line;
        visuals.extreme_bg_color = self.field;
        visuals.text_edit_bg_color = Some(self.field);
        visuals.faint_bg_color = self.stat;
        visuals.weak_text_color = Some(self.muted);
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke.color = Color32::WHITE;
        let widgets = &mut visuals.widgets;
        for (widget, fill) in [
            (&mut widgets.noninteractive, self.field),
            (&mut widgets.inactive, self.panel),
            (&mut widgets.hovered, self.stat),
            (&mut widgets.active, self.stat),
            (&mut widgets.open, self.stat),
        ] {
            widget.bg_fill = fill;
            widget.weak_bg_fill = fill;
            widget.bg_stroke = egui::Stroke::new(1.0_f32, self.line);
            widget.fg_stroke.color = self.text;
        }
        visuals
    }
}

fn palette(dark: bool) -> Palette {
    // The Python Finder's original background, panel, field, and text colors.
    if dark {
        Palette {
            background: Color32::from_rgb(0x12, 0x13, 0x12),
            panel: Color32::from_rgb(0x1c, 0x1d, 0x1f),
            field: Color32::from_rgb(0x11, 0x14, 0x11),
            stat: Color32::from_rgb(0x17, 0x1a, 0x17),
            line: Color32::from_rgb(0x3a, 0x40, 0x3a),
            text: Color32::from_rgb(0xf4, 0xf6, 0xf3),
            muted: Color32::from_rgb(0xae, 0xb8, 0xad),
            accent_text: Color32::from_rgb(0x55, 0xc6, 0xca),
        }
    } else {
        Palette {
            background: Color32::from_rgb(0xf5, 0xf7, 0xfa),
            panel: Color32::WHITE,
            field: Color32::from_rgb(0xf9, 0xfb, 0xfd),
            stat: Color32::from_rgb(0xfb, 0xfc, 0xfe),
            line: Color32::from_rgb(0xd8, 0xde, 0xe8),
            text: Color32::from_rgb(0x17, 0x20, 0x33),
            muted: Color32::from_rgb(0x60, 0x70, 0x89),
            accent_text: Color32::from_rgb(0x00, 0x6f, 0x75),
        }
    }
}

fn accent_checkbox(ui: &mut egui::Ui, checked: &mut bool, label: &str) -> egui::Response {
    let colors = palette(ui.visuals().dark_mode);
    ui.scope(|ui| {
        let fill = if *checked { ACCENT } else { colors.field };
        let border = if *checked { ACCENT } else { colors.line };
        let widgets = &mut ui.visuals_mut().widgets;
        for widget in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
        ] {
            widget.bg_fill = fill;
            widget.bg_stroke.color = border;
            widget.fg_stroke.color = if *checked {
                Color32::WHITE
            } else {
                colors.text
            };
        }
        let response = ui.checkbox(checked, RichText::new(label).color(colors.text));
        if response.changed() {
            ui.ctx().request_repaint();
        }
        response
    })
    .inner
}

fn section(ui: &mut egui::Ui, title: &str, content: impl FnOnce(&mut egui::Ui)) {
    let fill = palette(ui.visuals().dark_mode).panel;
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

fn inset(ui: &mut egui::Ui, results: bool, content: impl FnOnce(&mut egui::Ui)) {
    let colors = palette(ui.visuals().dark_mode);
    let fill = if results { colors.field } else { colors.stat };
    egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0_f32, colors.line))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(9, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            content(ui);
        });
}

fn stat(ui: &mut egui::Ui, label: &str, value: String) {
    inset(ui, false, |ui| {
        ui.weak(label);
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

    fn visible_text(
        output: &egui::FullOutput,
        screen: egui::Rect,
        matches: impl Fn(&str) -> bool,
    ) -> Option<egui::Rect> {
        output.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(text) if matches(text.galley.text()) => {
                let rect = text.visual_bounding_rect();
                shape
                    .clip_rect
                    .intersect(screen)
                    .contains_rect(rect)
                    .then_some(rect)
            }
            _ => None,
        })
    }

    #[test]
    fn completed_scan_actions_and_version_stay_visible_at_minimum_height() {
        let ctx = egui::Context::default();
        let mut app = Finder::new(&ctx, true);
        app.summary = Some(Summary {
            total_identifiers: 20,
            found: 9,
            output_files: vec![
                format!(r"C:\{}\book_resale_results.csv", "Long folder ".repeat(25)).into(),
            ],
            warnings: vec![
                "The quota warning still needs to be readable after resizing. ".repeat(5),
            ],
            quota: book_resale_finder::model::Quota {
                reset_at: Some("2026-12-19T08:00:00Z".into()),
                ..Default::default()
            },
            ..Default::default()
        });
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, MIN_WINDOW_SIZE.into());
        let mut render = |size, events| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(size),
                    events,
                    ..Default::default()
                },
                |ctx| app.render(ctx),
            )
        };
        // Start with a larger window, then shrink it as in the reported bug.
        let large =
            egui::Rect::from_min_size(egui::Pos2::ZERO, screen.size() + egui::vec2(0.0, 150.0));
        render(large, vec![]);
        let resized = render(screen, vec![]);
        let actions = |output: &egui::FullOutput| {
            [
                "Run again",
                "Open result",
                "Open output folder",
                concat!("Version ", env!("CARGO_PKG_VERSION")),
            ]
            .map(|label| {
                visible_text(output, screen, |text| text == label)
                    .unwrap_or_else(|| panic!("{label:?} was missing or clipped at minimum height"))
            })
        };
        let before = actions(&resized);
        let is_output_path = |text: &str| text.ends_with("book_resale_results.csv");
        assert!(visible_text(&resized, screen, is_output_path).is_none());
        render(
            screen,
            vec![
                egui::Event::PointerMoved(screen.center()),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -1000.0),
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let scrolled = render(screen, vec![]);
        assert!(visible_text(&scrolled, screen, is_output_path).is_some());
        assert_eq!(before, actions(&scrolled));
    }

    #[test]
    fn default_window_fits_a_completed_scan_with_a_wrapped_result_path() {
        let ctx = egui::Context::default();
        let mut app = Finder::new(&ctx, true);
        app.status = "Scan complete.".into();
        app.estimate_text = "20 rows, 20 unique listings to look up. Estimated search calls: 20–31. Maximum 31 shared Browse calls.".into();
        app.summary = Some(Summary {
            total_identifiers: 20,
            found: 9,
            no_match: 11,
            elapsed_seconds: 7.0,
            counts: book_resale_finder::model::Counts { search: 29, detail: 0 },
            quota: book_resale_finder::model::Quota {
                remaining: Some(4811),
                estimated: true,
                reset_at: Some("2026-12-19T08:00:00Z".into()),
                ..Default::default()
            },
            warnings: vec!["eBay quota reporting had not caught up; the remaining Browse quota was adjusted locally.".into()],
            output_files: vec![
                format!(r"C:\Documents\{}\output\book_resale_results.csv", "Long project folder ".repeat(6)).into(),
            ],
            ..Default::default()
        });

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, WINDOW_SIZE.into());
        let mut render = |events| {
            let mut input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .native_pixels_per_point = Some(1.25);
            ctx.run(input, |ctx| app.render(ctx))
        };
        render(vec![]);
        let initial = render(vec![]);
        let is_path = |text: &str| text.ends_with("book_resale_results.csv");
        let path = visible_text(&initial, screen, is_path)
            .expect("the whole result path should fit at the default height");
        assert!(path.height() > 20.0, "the fixture path should wrap");
        assert!(visible_text(&initial, screen, |text| text == "Run again").is_some());

        render(vec![
            egui::Event::PointerMoved(screen.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -500.0),
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        assert_eq!(
            visible_text(&render(vec![]), screen, is_path),
            Some(path),
            "ordinary results should not need to scroll at startup size"
        );
    }

    #[test]
    fn idle_actions_follow_the_content_in_a_tall_window() {
        let ctx = egui::Context::default();
        let mut app = Finder::new(&ctx, true);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(740.0, 850.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.render(ctx),
        );
        let hint = visible_text(&output, screen, |text| {
            text.starts_with("Results and quota")
        })
        .unwrap();
        let start = visible_text(&output, screen, |text| text == "Start scan").unwrap();
        assert!(start.top() > hint.bottom());
        assert!(start.top() - hint.bottom() < 55.0);
    }

    #[test]
    fn credential_dialog_distinguishes_missing_keys_from_blank_fields() {
        let ctx = egui::Context::default();
        let mut app = Finder::new(&ctx, true);
        app.dialog = Some(CredentialDialog::default());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, WINDOW_SIZE.into());
        let mut render = || {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.render(ctx),
            )
        };
        render();
        assert!(
            visible_text(&render(), screen, |text| {
                text == "No eBay credentials found."
            })
            .is_some()
        );
    }

    #[test]
    fn save_confirmation_clears_entries_and_explains_reopening() {
        let mut dialog = CredentialDialog {
            id: "fixture-id".to_owned(),
            secret: "fixture-secret".to_owned(),
            ..Default::default()
        };
        dialog.mark_saved();
        assert_eq!(dialog.status(), "Saved in Windows Credential Manager.");
        assert!(dialog.id.is_empty() && dialog.secret.is_empty());
        let reopened = CredentialDialog {
            credentials_available: true,
            ..Default::default()
        };
        assert!(reopened.status().contains("only for replacements"));
        assert!(reopened.id.is_empty() && reopened.secret.is_empty());
    }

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
