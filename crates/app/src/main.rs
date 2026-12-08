//! Method Launcher's window (docs/spec.md §3): one card per suite app, with its icon, whether
//! it is installed here and at which version, whether a newer release is out, and one main
//! button: Open, Update, or Install. Installing and updating run the checked install of
//! launcher-sys (spec §4) off the interface thread, one at a time.
// No console window behind it on Windows.
#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

mod flows;
mod help;
mod images;
mod state;
mod theme;
mod updates;

#[cfg(test)]
mod screens;

use images::{WINDOW_ICON, WORDMARK, WORDMARK_DARK, decode_png, mark_png, trim};
use launcher_core::catalog::App;
use launcher_core::platform::Folders;
use launcher_core::platform::{Installed, Launch, Locate};
use launcher_sys::{InstallError, Recent, Stage, System};
use state::{Badge, Found, Job, Latest, Primary, installs_here, primary, primary_label, status};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};

const APP_NAME: &str = "Method Launcher";

/// Wide enough for two cards side by side.
const TWO_COLUMNS_FROM: f32 = 820.0;

/// The smallest the window goes, in points.
const MIN_WINDOW: egui::Vec2 = egui::vec2(760.0, 560.0);

// The window's grid, in points: everything sits on multiples of 4.
const PAD: f32 = 32.0;
const CARD_GAP: f32 = 16.0;
const CARD_PAD: f32 = 24.0;
const CARD_RADIUS: f32 = 14.0;
const ICON: f32 = 56.0;
const ACTION_HEIGHT: f32 = 36.0;
const WORDMARK_HEIGHT: f32 = 28.0;

/// Text on an accent button in dark mode (the sites' `--accent-ink`).
const DARK_INK: egui::Color32 = egui::Color32::from_rgb(0x11, 0x14, 0x17);

fn main() -> eframe::Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let word = |n: usize| args.get(n).and_then(|a| a.to_str());
    #[cfg(feature = "rehearsal")]
    rehearsal_note(&args);
    let mut after_update = None;
    match word(0) {
        Some("--version") => {
            println!("method-launcher-app {} ({APP_NAME})", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        // The launcher's own update on Windows, in two halves (launcher_sys::own_update): the
        // helper that runs the setup, and the launcher it then opens.
        Some("--finish-update") => std::process::exit(launcher_sys::own_update::finish(args.get(1..).unwrap_or_default())),
        Some("--after-update") => after_update = word(1).and_then(|how| launcher_sys::own_update::after(how, env!("CARGO_PKG_VERSION"))),
        #[cfg(feature = "rehearsal")]
        Some("--rehearse-open") => {
            // "Another launcher is open", on a machine that can't show one.
            std::thread::sleep(std::time::Duration::from_secs(120));
            return Ok(());
        }
        #[cfg(feature = "rehearsal")]
        Some("--rehearse-update") => std::process::exit(rehearse_update()),
        _ => {}
    }
    let mut viewport = egui::ViewportBuilder::default().with_title(APP_NAME).with_inner_size([1000.0, 820.0]).with_min_inner_size(MIN_WINDOW);
    if let Some(icon) = decode_png(WINDOW_ICON) {
        viewport =
            viewport.with_icon(Arc::new(egui::IconData { width: icon.width() as u32, height: icon.height() as u32, rgba: icon.as_raw().to_vec() }));
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    // Puts back a launcher bundle an interrupted self-update left hidden.
    updates::sweep_at_startup();
    let ended = eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            let mut launcher = Launcher::new(&cc.egui_ctx);
            launcher.notice = after_update;
            Ok(Box::new(launcher))
        }),
    );
    // With no window and, on Windows, no console, this is the only place left to say so.
    if let Err(e) = &ended {
        launcher_sys::no_window(&e.to_string());
    }
    ended
}

/// A rehearsal build's note that it started, and how, in the file the test names.
#[cfg(feature = "rehearsal")]
fn rehearsal_note(args: &[std::ffi::OsString]) {
    use std::io::Write;
    if args.first().is_some_and(|a| a == "--version") {
        return;
    }
    let Some(path) = std::env::var_os("METHOD_LAUNCHER_REHEARSAL_STARTS") else { return };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let words: Vec<String> = args.iter().take(2).map(|a| a.to_string_lossy().into_owned()).collect();
        let _ = writeln!(file, "{} {}", env!("CARGO_PKG_VERSION"), words.join(" "));
    }
}

/// `--rehearse-update`: the launcher's own update without its window.
#[cfg(feature = "rehearsal")]
fn rehearse_update() -> i32 {
    let updates = updates::Updates::start(&egui::Context::default(), System.data().map(|d| d.join("updates.json")), true);
    let (line, code) = match updates.rehearse() {
        Ok(done) => (done, 0),
        Err(e) => (format!("refused: {e}"), 1),
    };
    println!("{line}");
    code
}

/// One app as a search found it: where it is, its own icon if it could be read, and the files
/// it opened lately.
type Scanned = (Option<Installed>, Option<egui::ColorImage>, Vec<Recent>);

/// How many recent files the window lists.
const RECENT_SHOWN: usize = 10;

/// News from the worker threads.
enum Event {
    /// Results carry the generation of the app list they were asked about, and are dropped
    /// when the list has changed since.
    Scanned(u64, Vec<Scanned>),
    Latest(u64, usize, Latest),
    /// The website's list of apps, checked, with the text to keep for the next launch.
    Catalog(String, Vec<App>),
    /// The launcher's own latest release, when it is newer than this one.
    LauncherNewer(String),
    /// The launcher's own update didn't install: what to say.
    OwnUpdateFailed(String),
    Stage(usize, Stage),
    Done(usize, Result<Installed, InstallError>),
}

struct Launcher {
    /// The apps shown, as the list stood when the window last took it (the website's, or the
    /// built-in one); every per-app list below lines up with it.
    apps: &'static [App],
    /// Which list `apps` is; bumped each time the list is replaced.
    generation: u64,
    /// A newer list from the website, waiting for the installs to finish before it is shown.
    pending_list: Option<Vec<App>>,
    found: Vec<Found>,
    latest: Vec<Latest>,
    jobs: Vec<Job>,
    /// Installs waiting for the one running to finish (spec §3.1: one at a time), each with
    /// whether the person agreed to quit the app first.
    queue: VecDeque<(usize, bool)>,
    /// Installs waiting for the person to agree to quit the apps that are open: the batch,
    /// and which of them are running.
    confirm: Option<(Vec<usize>, Vec<usize>)>,
    scanning: bool,
    /// Version checks still running, and when the last round finished.
    checking: usize,
    checked: Option<std::time::SystemTime>,
    /// A newer release of the launcher itself (spec §5.2).
    launcher_newer: Option<String>,
    /// The suite's recent files, newest first, each with its app's index.
    recent: Vec<(usize, Recent)>,
    settings: Settings,
    /// The launcher's own updates (spec §5.2), and whether one is being put in place.
    updates: updates::Updates,
    updating: bool,
    send: mpsc::Sender<Event>,
    receive: mpsc::Receiver<Event>,
    /// Each app's mark, and its own icon once found installed, ready to draw.
    marks: Vec<Option<egui::TextureHandle>>,
    icons: Vec<Option<egui::TextureHandle>>,
    /// The suite's wordmark, light and dark.
    wordmark: [Option<egui::TextureHandle>; 2],
    /// Cards whose failure details are open.
    details: HashSet<usize>,
    /// One line about the last thing the person did, and whether it went wrong.
    notice: Option<(String, bool)>,
    /// The Help window that is open, if any.
    help: Option<help::Window>,
    /// Whether the Settings window is open.
    settings_open: bool,
    /// Whether the launcher opens at login, as the system says, read when Settings opens.
    opens_at_login: bool,
    focused: bool,
}

impl Launcher {
    fn new(ctx: &egui::Context) -> Self {
        theme::apply(ctx);
        theme::use_system_font(ctx);
        // The website's list as last read, until a fresh one arrives (spec §9).
        if let Some(apps) = saved_catalog() {
            launcher_core::catalog::set_apps(apps);
        }
        let apps = launcher_core::catalog::apps();
        let texture = |name: String, png: &[u8]| decode_png(png).map(|image| ctx.load_texture(name, image, egui::TextureOptions::LINEAR));
        let (send, receive) = mpsc::channel();
        let mut launcher = Launcher {
            apps,
            generation: 0,
            pending_list: None,
            found: vec![Found::Looking; apps.len()],
            latest: vec![Latest::Unknown; apps.len()],
            jobs: vec![Job::Idle; apps.len()],
            queue: VecDeque::new(),
            confirm: None,
            scanning: false,
            checking: 0,
            checked: None,
            launcher_newer: None,
            recent: Vec::new(),
            updates: {
                let settings = Settings::load();
                updates::Updates::start(ctx, System.data().map(|d| d.join("updates.json")), settings.check_for_updates)
            },
            updating: false,
            settings: Settings::load(),
            send,
            receive,
            marks: load_marks(ctx, apps),
            icons: vec![None; apps.len()],
            wordmark: [texture("wordmark".into(), WORDMARK), texture("wordmark-dark".into(), WORDMARK_DARK)],
            details: HashSet::new(),
            notice: None,
            help: None,
            settings_open: false,
            opens_at_login: false,
            focused: true,
        };
        // Leftovers from an install the launcher was quit in the middle of (spec §4.5), and
        // the login item pointed at the copy running now, so a moved or renamed launcher (a
        // new AppImage, say) still opens at login.
        std::thread::spawn(|| {
            System.clean_up();
            launcher_sys::login::refresh();
        });
        launcher.rescan(ctx);
        // One switch for both: the updater's stored choice wins once it has one.
        launcher.settings.check_for_updates = launcher.updates.automatic();
        if launcher.settings.check_for_updates {
            launcher.check_latest(ctx);
        }
        launcher
    }

    /// Looks for the apps again, off the interface thread.
    fn rescan(&mut self, ctx: &egui::Context) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        let (send, ctx, apps, generation) = (self.send.clone(), ctx.clone(), self.apps, self.generation);
        std::thread::spawn(move || {
            let found = apps
                .iter()
                .map(|app| {
                    let installed = System.locate(app);
                    let icon = installed.as_ref().and_then(|i| System.app_icon(app, i)).and_then(|png| decode_png(&png)).map(trim);
                    (installed, icon, System.recent_files(app))
                })
                .collect();
            let _ = send.send(Event::Scanned(generation, found));
            ctx.request_repaint();
        });
    }

    /// Asks every app's repository for its latest release (spec §5.1), each on its own thread,
    /// so a first release shows up without a new launcher; and reads the suite's list of apps
    /// from its website, so a new app does too (spec §9).
    fn check_latest(&mut self, ctx: &egui::Context) {
        if self.checking > 0 {
            return;
        }
        self.checking = self.apps.len();
        {
            let (send, ctx) = (self.send.clone(), ctx.clone());
            std::thread::spawn(move || {
                if let Some((json, apps)) = System.website_catalog() {
                    let _ = send.send(Event::Catalog(json, apps));
                    ctx.request_repaint();
                }
            });
        }
        {
            let (send, ctx) = (self.send.clone(), ctx.clone());
            std::thread::spawn(move || {
                if let Ok(latest) = System.launcher_latest()
                    && launcher_core::version::is_newer(&latest, env!("CARGO_PKG_VERSION"))
                {
                    let _ = send.send(Event::LauncherNewer(latest));
                    ctx.request_repaint();
                }
            });
        }
        for (index, app) in self.apps.iter().enumerate() {
            let (send, ctx, generation) = (self.send.clone(), ctx.clone(), self.generation);
            std::thread::spawn(move || {
                let latest = match System.latest_release(app) {
                    Ok(None) => Latest::NoRelease,
                    Ok(Some((release, true))) => Latest::Release(release),
                    Ok(Some((release, false))) => Latest::NoInstaller(release),
                    Err(e) => Latest::Failed(e),
                };
                let _ = send.send(Event::Latest(generation, index, latest));
                ctx.request_repaint();
            });
        }
    }

    fn take_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.receive.try_recv() {
            match event {
                Event::Scanned(generation, _) if generation != self.generation => {}
                Event::Latest(generation, ..) if generation != self.generation => {}
                Event::Catalog(json, apps) => {
                    save_catalog(&json);
                    if apps != self.apps {
                        self.pending_list = Some(apps);
                    }
                }
                Event::Scanned(_, found) => {
                    self.icons = self
                        .apps
                        .iter()
                        .zip(&found)
                        .map(|(app, (_, icon, _))| {
                            icon.clone().map(|image| ctx.load_texture(format!("icon-{}", app.slug), image, egui::TextureOptions::LINEAR))
                        })
                        .collect();
                    let files: Vec<Vec<Recent>> = found.iter().map(|(_, _, files)| files.clone()).collect();
                    self.recent = flows::newest_files(&files, RECENT_SHOWN);
                    self.found = found.into_iter().map(|(f, _, _)| f.map_or(Found::Missing, Found::Installed)).collect();
                    self.scanning = false;
                }
                Event::Latest(_, index, latest) => {
                    set(&mut self.latest, index, latest);
                    self.checking = self.checking.saturating_sub(1);
                    if self.checking == 0 {
                        self.checked = Some(std::time::SystemTime::now());
                    }
                }
                Event::LauncherNewer(version) => self.launcher_newer = Some(version),
                Event::OwnUpdateFailed(note) => {
                    self.updating = false;
                    self.notice = Some((note, true));
                }
                Event::Stage(index, stage) => set(&mut self.jobs, index, Job::Running(stage)),
                Event::Done(index, result) => {
                    let app = self.apps.get(index).map_or("The app", |a| a.name);
                    let (job, note) = flows::finished(app, result);
                    set(&mut self.jobs, index, job);
                    if let Some(note) = note {
                        self.notice = Some((note, false));
                    }
                    self.rescan(ctx);
                    if let Some((next, quit)) = self.queue.pop_front() {
                        self.start_install(ctx, next, quit);
                    }
                }
            }
        }
    }

    /// Shows a new list of apps once no install is running or waiting, and looks again.
    fn take_pending_list(&mut self, ctx: &egui::Context) {
        if self.pending_list.is_none() || self.busy() || !self.queue.is_empty() || self.confirm.is_some() {
            return;
        }
        let Some(apps) = self.pending_list.take() else { return };
        launcher_core::catalog::set_apps(apps);
        let apps = launcher_core::catalog::apps();
        self.apps = apps;
        self.generation += 1;
        self.found = vec![Found::Looking; apps.len()];
        self.latest = vec![Latest::Unknown; apps.len()];
        self.jobs = vec![Job::Idle; apps.len()];
        self.icons = vec![None; apps.len()];
        self.marks = load_marks(ctx, apps);
        self.recent.clear();
        self.details.clear();
        self.scanning = false;
        self.checking = 0;
        self.rescan(ctx);
        self.check_latest(ctx);
    }

    /// Restart to Update. On Windows and Linux it may wait for a password, so it runs off the
    /// interface thread, and the launcher closes once the new one is on its way.
    fn restart_to_update(&mut self, ctx: &egui::Context) {
        let Some(install) = self.updates.own_install() else {
            match self.updates.install_and_relaunch() {
                Ok(()) => std::process::exit(0),
                Err(note) => self.notice = Some((note, true)),
            }
            return;
        };
        self.updating = true;
        let (send, ctx) = (self.send.clone(), ctx.clone());
        std::thread::spawn(move || match install() {
            Ok(()) => std::process::exit(0),
            Err(note) => {
                let _ = send.send(Event::OwnUpdateFailed(note));
                ctx.request_repaint();
            }
        });
    }

    fn busy(&self) -> bool {
        flows::busy(&self.jobs)
    }

    /// Installs or updates these apps, first asking to quit any that are open.
    fn request_install(&mut self, ctx: &egui::Context, batch: Vec<usize>) {
        // The launcher is about to close and open again, which would stop it.
        if self.updating {
            self.notice = Some(("Method Launcher is updating itself. Try again when it opens.".to_string(), false));
            return;
        }
        let running = flows::open_now(&batch, self.apps, &self.found, |app, installed| System.is_running(app, installed));
        if running.is_empty() {
            for index in batch {
                self.install(ctx, index, false);
            }
        } else {
            self.confirm = Some((batch, running));
        }
    }

    /// Installs or updates the app at `index`, or queues it behind the one running.
    fn install(&mut self, ctx: &egui::Context, index: usize, quit: bool) {
        self.details.remove(&index);
        if flows::enqueue(&mut self.jobs, &mut self.queue, index, quit) {
            self.start_install(ctx, index, quit);
        }
    }

    /// The apps whose main button is Update (or Install over an earlier name): Update all.
    fn updatable(&self) -> Vec<usize> {
        flows::updatable(self.apps, &self.found, &self.latest, &self.jobs)
    }

    /// The question before quitting open apps (spec §5.1).
    fn confirm_quit(&mut self, ctx: &egui::Context) {
        let Some((batch, running)) = self.confirm.clone() else { return };
        let names: Vec<&str> = running.iter().filter_map(|&i| self.apps.get(i).map(|a| a.name)).collect();
        let (title, body) = flows::quit_question(&names);
        let mut answer = None;
        egui::Modal::new(egui::Id::unique("confirm-quit")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.label(egui::RichText::new(title).size(18.0).strong());
            ui.add_space(8.0);
            ui.label(egui::RichText::new(body).size(14.0));
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                if ui.add(accent_button(ui, "Quit and update", LAUNCHER_ACCENT)).clicked() {
                    answer = Some(true);
                }
                if ui.add(egui::Button::new(egui::RichText::new("Cancel").size(15.0)).corner_radius(8.0)).clicked() {
                    answer = Some(false);
                }
            });
        });
        match answer {
            Some(true) => {
                self.confirm = None;
                for index in batch {
                    self.install(ctx, index, running.contains(&index));
                }
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }

    /// Cancel on a card: a waiting install leaves the queue; a running one stops if it is still
    /// finding, downloading or checking (spec §4.1).
    fn cancel(&mut self, index: usize) {
        if !flows::cancel_waiting(&mut self.jobs, &mut self.queue, index)
            && let Some(app) = self.apps.get(index)
        {
            System.cancel(app);
        }
    }

    fn start_install(&mut self, ctx: &egui::Context, index: usize, quit: bool) {
        let Some(app) = self.apps.get(index) else { return };
        let current = match self.found.get(index) {
            Some(Found::Installed(installed)) => Some(installed.clone()),
            _ => None,
        };
        set(&mut self.jobs, index, Job::Running(Stage::Finding));
        let choices = self.settings.choices();
        let (send, ctx) = (self.send.clone(), ctx.clone());
        std::thread::spawn(move || {
            let report = |stage: Stage| {
                let _ = send.send(Event::Stage(index, stage));
                ctx.request_repaint();
            };
            let result = System.install(app, current.as_ref(), quit, mark_png(app), choices, &report);
            let _ = send.send(Event::Done(index, result));
            ctx.request_repaint();
        });
    }

    fn open(&mut self, app: &App, installed: &Installed) {
        self.notice = Some(flows::opened_note(app.name, System.open_app(app, installed, &[])));
    }

    /// Opens one app on its Field Station sample (spec §7). `--open-sample` only works as the app
    /// starts, so an app already running is brought forward, and the note says what to choose.
    fn open_sample(&mut self, app: &App, installed: &Installed) {
        let running = System.is_running(app, installed);
        self.notice = Some(flows::sample_note(app.name, running, System.open_app(app, installed, flows::sample_arguments(running))));
    }

    /// Demo the suite: every installed app on its Field Station sample (flows::demo).
    fn demo(&mut self) {
        self.notice = Some(flows::demo(self.apps, &self.found, |app, i| System.is_running(app, i), |app, i, args| System.open_app(app, i, args)));
    }

    fn link(&mut self, url: &str) {
        if let Err(e) = System.open_url(url) {
            self.notice = Some((format!("The link couldn't be opened. {e}"), true));
        }
    }

    /// Whether the app at `index` has a second line to show (detail or a failure).
    fn has_detail(&self, index: usize) -> bool {
        let (Some(app), Some(found), Some(latest), Some(job)) =
            (self.apps.get(index), self.found.get(index), self.latest.get(index), self.jobs.get(index))
        else {
            return false;
        };
        matches!(job, Job::Failed(_)) || status(app, found, latest, job).detail.is_some()
    }

    /// One app's card. `detail` holds two lines for detail, so the cards in a row line up.
    fn card(&mut self, ui: &mut egui::Ui, index: usize, app: &App, detail: bool) {
        let dark = ui.visuals().dark_mode;
        let accent = colour(if dark { app.accent.1 } else { app.accent.0 });
        let found = self.found.get(index).cloned().unwrap_or_default();
        let latest = self.latest.get(index).cloned().unwrap_or_default();
        let job = self.jobs.get(index).cloned().unwrap_or_default();
        let picture = self.icons.get(index).cloned().flatten().or_else(|| self.marks.get(index).cloned().flatten());
        let status = status(app, &found, &latest, &job);
        let main = primary(app, &found, &latest, &job);
        let muted = ui.visuals().weak_text_color();

        egui::Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
            .corner_radius(CARD_RADIUS)
            .inner_margin(CARD_PAD)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                // Name row: icon, name and one line, centred on the icon.
                ui.horizontal(|ui| {
                    ui.set_height(ICON);
                    let size = egui::vec2(ICON, ICON);
                    match &picture {
                        Some(texture) => {
                            ui.add(egui::Image::new((texture.id(), size)).corner_radius(ICON * 0.2237));
                        }
                        None => {
                            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                            ui.painter().rect_filled(rect, ICON * 0.2237, accent);
                        }
                    }
                    ui.add_space(16.0);
                    ui.vertical(|ui| {
                        ui.add_space(7.0);
                        ui.label(egui::RichText::new(app.name).size(19.0).strong());
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(app.tagline).size(14.0).color(muted));
                    });
                });
                ui.add_space(18.0);
                // Status row: where it stands, and a tag.
                ui.horizontal(|ui| {
                    ui.set_height(22.0);
                    if status.busy {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.add_space(8.0);
                    }
                    ui.label(egui::RichText::new(&status.line).size(15.0));
                    if let Some(tag) = &status.badge {
                        ui.add_space(10.0);
                        badge(ui, tag, app);
                    }
                });
                // Two lines held for detail when any card in the row has some.
                let detail_height = if detail { 38.0 } else { 0.0 };
                ui.add_space(if detail { 6.0 } else { 0.0 });
                ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), detail_height), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_min_height(detail_height);
                    match &job {
                        Job::Failed(error) => {
                            let text = if self.details.contains(&index) && !error.details.is_empty() { &error.details } else { &error.message };
                            two_lines(ui, text, 13.5, ui.visuals().error_fg_color);
                        }
                        _ => {
                            if let Some(detail) = &status.detail {
                                two_lines(ui, detail, 13.5, muted);
                            }
                        }
                    }
                });
                ui.add_space(16.0);
                // Action row: the main button, then quieter links, on one centre line.
                ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), ACTION_HEIGHT), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.set_min_height(ACTION_HEIGHT);
                    ui.spacing_mut().item_spacing = egui::vec2(18.0, 0.0);
                    if main.filled() {
                        let label = match (&job, &main) {
                            (Job::Failed(_), Primary::Install { .. } | Primary::Update(_)) => "Try again".to_string(),
                            _ => primary_label(app, &main),
                        };
                        if ui.add(accent_button(ui, &label, app.accent)).clicked() {
                            self.act(ui.ctx(), index, app, &found, &main);
                        }
                        ui.add_space(4.0);
                    } else if main != Primary::None && link(ui, &primary_label(app, &main)) {
                        self.act(ui.ctx(), index, app, &found, &main);
                    }
                    if state::cancellable(&job) && link(ui, "Cancel") {
                        self.cancel(index);
                    }
                    if let Job::Failed(error) = &job
                        && let Some((label, url)) = &error.link
                        && link(ui, label)
                    {
                        let url = url.clone();
                        self.link(&url);
                    }
                    if let Job::Failed(error) = &job
                        && !error.details.is_empty()
                    {
                        let open = self.details.contains(&index);
                        if link(ui, if open { "Hide details" } else { "Details" }) {
                            if open {
                                self.details.remove(&index);
                            } else {
                                self.details.insert(index);
                            }
                        }
                    }
                    if let Found::Installed(installed) = &found {
                        if main != Primary::Open && !matches!(job, Job::Running(_)) && link(ui, "Open") {
                            self.open(app, installed);
                        }
                        if link(ui, SHOW_LOCATION)
                            && let Err(e) = System.show_location(&installed.path)
                        {
                            self.notice = Some((format!("{} couldn't be shown. {e}", app.name), true));
                        }
                    }
                    if app.released && link(ui, "Release notes") {
                        self.link(&app.releases_url());
                    }
                    if let Found::Installed(installed) = &found
                        && main == Primary::Open
                        && app.opens_sample(&installed.version)
                        && link(ui, "Open Sample")
                    {
                        self.open_sample(app, installed);
                    }
                    if !matches!(found, Found::Installed(_)) && main != Primary::VisitSite && link(ui, "Website") {
                        self.link(app.site);
                    }
                });
            });
    }

    /// Recent files across the suite (spec §3.2): newest first, each opening in its app.
    fn recent_files(&mut self, ui: &mut egui::Ui) {
        let muted = ui.visuals().weak_text_color();
        ui.label(egui::RichText::new("Recent files").size(17.0).strong());
        ui.add_space(12.0);
        egui::Frame::new()
            .fill(ui.visuals().faint_bg_color)
            .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
            .corner_radius(CARD_RADIUS)
            .inner_margin(egui::Margin::symmetric(24, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if self.recent.is_empty() {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Files you open in the Method apps show up here.").size(14.0).color(muted));
                    ui.add_space(6.0);
                    return;
                }
                let rows = self.recent.clone();
                for (n, (index, file)) in rows.iter().enumerate() {
                    if n > 0 {
                        ui.separator();
                    }
                    let Some(app) = self.apps.get(*index) else { continue };
                    let installed = match self.found.get(*index) {
                        Some(Found::Installed(installed)) => Some(installed.clone()),
                        _ => None,
                    };
                    let mark = self.icons.get(*index).cloned().flatten().or_else(|| self.marks.get(*index).cloned().flatten());
                    let name = file.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let folder = file.path.parent().map(shorten_home).unwrap_or_default();
                    match recent_row(ui, mark.as_ref(), &name, &folder, &day(file.opened), app.name, installed.is_none()) {
                        Some(RecentClick::Open) => match &installed {
                            Some(installed) => {
                                if let Err(e) = System.open_file(app, installed, &file.path) {
                                    self.notice = Some((format!("{name} couldn't be opened. {e}"), true));
                                }
                            }
                            None => self.notice = Some((format!("Install {} to open {name}.", app.name), true)),
                        },
                        Some(RecentClick::Show) => {
                            if let Err(e) = System.show_location(&file.path) {
                                self.notice = Some((format!("{name} couldn't be shown. {e}"), true));
                            }
                        }
                        None => {}
                    }
                }
            });
    }

    /// Help (SUITE-STANDARDS.md §1, §4): About, User Guide, Keyboard Shortcuts, What's New,
    /// Check for Updates…, the "Check for Updates Automatically" switch (on by default; it
    /// covers the launcher's own updates and the apps' checks), Report a Bug (prefilled with
    /// the version and system), Licenses and Notices, and the suite's site.
    fn help_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::containers::menu::MenuButton::new(egui::RichText::new("Help").size(15.0)).ui(ui, |ui| {
            ui.set_min_width(260.0);
            if ui.button("About Method Launcher").clicked() {
                self.help = Some(help::Window::About);
                ui.close();
            }
            if ui.button("User Guide").clicked() {
                self.link(help::USER_GUIDE);
                ui.close();
            }
            if ui.button("Keyboard Shortcuts").clicked() {
                self.help = Some(help::Window::Shortcuts);
                ui.close();
            }
            if ui.button("What's New in Method Launcher").clicked() {
                self.link(&help::whats_new_url());
                ui.close();
            }
            ui.separator();
            let unavailable = self.updates.unavailable();
            let check = ui.add_enabled(unavailable.is_none() || cfg!(not(target_os = "macos")), egui::Button::new("Check for Updates…"));
            if check.clicked() {
                if unavailable.is_none() {
                    self.updates.check(ctx);
                    self.notice = Some(("Checking for updates…".to_string(), false));
                }
                self.rescan(ctx);
                self.check_latest(ctx);
                ui.close();
            }
            let mut on = self.settings.check_for_updates;
            if ui.checkbox(&mut on, "Check for Updates Automatically").changed() {
                self.set_check_for_updates(ctx, on);
            }
            ui.separator();
            if ui.button("Report a Bug").clicked() {
                self.link(&help::new_issue_url(help::VERSION, &help::os_label()));
                ui.close();
            }
            if ui.button("Licenses and Notices").clicked() {
                self.help = Some(help::Window::Licenses(0));
                ui.close();
            }
            if ui.button("methodproduction.com").clicked() {
                self.link(help::SUITE_WEBSITE);
                ui.close();
            }
            ui.separator();
            ui.label(egui::RichText::new(format!("Method Launcher {}", env!("CARGO_PKG_VERSION"))).size(12.5).color(ui.visuals().weak_text_color()));
        });
    }

    /// The one switch for the launcher's own updates and the apps' checks (SUITE-STANDARDS.md
    /// §1), from Help or Settings.
    fn set_check_for_updates(&mut self, ctx: &egui::Context, on: bool) {
        self.settings.check_for_updates = on;
        let saved = self.settings.save().and_then(|()| self.updates.set_automatic(on).map_err(|e| e.to_string()));
        if let Err(e) = saved {
            self.notice = Some((format!("The setting couldn't be saved. {e}"), true));
        }
        if on && self.checked.is_none() {
            self.check_latest(ctx);
        }
    }

    fn save_settings(&mut self) {
        if let Err(e) = self.settings.save() {
            self.notice = Some((format!("The setting couldn't be saved. {e}"), true));
        }
    }

    fn open_settings(&mut self) {
        if !self.settings_open {
            self.opens_at_login = launcher_sys::login::enabled();
        }
        self.settings_open = true;
    }

    /// Settings (spec §3.4): the update switch, opening at login, and where and how new
    /// installs go.
    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        egui::Window::new("Settings")
            .id(egui::Id::unique("launcher.settings"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(420.0);
                let mut on = self.settings.check_for_updates;
                if ui.checkbox(&mut on, "Check for updates automatically").changed() {
                    self.set_check_for_updates(ctx, on);
                }
                let muted = ui.visuals().weak_text_color();
                ui.label(egui::RichText::new("For the launcher and every app. Refresh always checks.").size(12.5).color(muted));
                ui.add_space(8.0);
                let mut login = self.opens_at_login;
                if ui.checkbox(&mut login, "Open the launcher when I log in").changed() {
                    match launcher_sys::login::set(login) {
                        Ok(()) => self.opens_at_login = launcher_sys::login::enabled(),
                        Err(e) => self.notice = Some((format!("The launcher couldn't be set to open at login. {e}"), true)),
                    }
                }
                if cfg!(target_os = "macos") {
                    ui.add_space(12.0);
                    ui.strong("Install apps in");
                    let mut home = self.settings.home_applications;
                    let changed = ui.radio_value(&mut home, false, "Applications").changed()
                        | ui.radio_value(&mut home, true, "My Applications folder (no administrator password)").changed();
                    if changed {
                        self.settings.home_applications = home;
                        self.save_settings();
                    }
                    ui.label(egui::RichText::new("For new installs. An update goes where the app already is.").size(12.5).color(muted));
                }
                if launcher_sys::apt_available() {
                    ui.add_space(12.0);
                    ui.strong("Install apps as");
                    let mut deb = self.settings.deb;
                    let changed = ui.radio_value(&mut deb, false, "AppImage in my Applications folder").changed()
                        | ui.radio_value(&mut deb, true, "System package (.deb, asks for your password)").changed();
                    if changed {
                        self.settings.deb = deb;
                        self.save_settings();
                    }
                }
                ui.add_space(10.0);
                if ui.button("Close").clicked() {
                    open = false;
                }
            });
        self.settings_open = open && !escape;
    }

    fn act(&mut self, ctx: &egui::Context, index: usize, app: &App, found: &Found, main: &Primary) {
        match main {
            Primary::Open => {
                if let Found::Installed(installed) = found {
                    self.open(app, installed);
                }
            }
            Primary::Update(_) | Primary::Install { .. } => self.request_install(ctx, vec![index]),
            Primary::VisitSite => self.link(app.site),
            Primary::BuildFromSource => self.link(&app.source_url()),
            Primary::DownloadPage => self.link(&app.releases_url()),
            Primary::None => {}
        }
    }
}

/// The launcher's own accent, ochre, light and dark: its own main buttons only.
const LAUNCHER_ACCENT: (&str, &str) = ("#9A5B00", "#F0B54A");

/// A main button filled with an accent, as the sites draw theirs.
fn accent_button<'a>(ui: &egui::Ui, label: &str, accent: (&str, &str)) -> egui::Button<'a> {
    let dark = ui.visuals().dark_mode;
    let fill = colour(if dark { accent.1 } else { accent.0 });
    let ink = if dark { DARK_INK } else { egui::Color32::WHITE };
    egui::Button::new(egui::RichText::new(label).size(15.0).strong().color(ink)).fill(fill).corner_radius(8.0).min_size(egui::vec2(96.0, 0.0))
}

fn set<T>(list: &mut [T], index: usize, value: T) {
    if let Some(slot) = list.get_mut(index) {
        *slot = value;
    }
}

#[cfg(target_os = "macos")]
const SHOW_LOCATION: &str = "Show in Finder";
#[cfg(target_os = "windows")]
const SHOW_LOCATION: &str = "Show in Explorer";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const SHOW_LOCATION: &str = "Show in Files";

/// `#RRGGBB` to a colour; grey for anything else (the catalog's tests keep that from happening).
fn colour(hex: &str) -> egui::Color32 {
    let channel = |at: usize| hex.get(at..at + 2).and_then(|h| u8::from_str_radix(h, 16).ok());
    match (channel(1), channel(3), channel(5)) {
        (Some(r), Some(g), Some(b)) => egui::Color32::from_rgb(r, g, b),
        _ => egui::Color32::GRAY,
    }
}

impl eframe::App for Launcher {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.take_events(&ctx);
        self.take_pending_list(&ctx);
        // Look again when the window comes forward: an app may have been installed meanwhile.
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if focused && !self.focused {
            self.rescan(&ctx);
        }
        self.focused = focused;
        if ctx.input_mut(|i| i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::R))) {
            self.rescan(&ctx);
            self.check_latest(&ctx);
        }
        // "Checked 3 minutes ago" stays true, and the 6-hour check comes round (spec §5.1).
        ctx.request_repaint_after(std::time::Duration::from_secs(30));
        if self.checking == 0 && state::check_due(self.settings.check_for_updates, self.checked, std::time::SystemTime::now()) {
            self.rescan(&ctx);
            self.check_latest(&ctx);
        }

        self.confirm_quit(&ctx);
        if let Some(window) = self.help {
            let next = help::show(&ctx, window, &mut |url| self.link(url));
            self.help = next;
        }
        if ctx.input_mut(|i| i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Comma))) {
            self.open_settings();
        }
        if self.settings_open {
            self.settings_window(&ctx);
        }
        egui::CentralPanel::default().frame(egui::Frame::central_panel(ui.style()).inner_margin(PAD)).show(ui, |ui| {
            let muted = ui.visuals().weak_text_color();
            // Header: the suite's wordmark and the promise on the left, the launcher's own
            // buttons on the right, both on the cards' edges.
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let dark = ui.visuals().dark_mode;
                    if let Some(wordmark) = self.wordmark.get(usize::from(dark)).cloned().flatten() {
                        let size = wordmark.size_vec2();
                        ui.add(egui::Image::new((wordmark.id(), egui::vec2(WORDMARK_HEIGHT * size.x / size.y, WORDMARK_HEIGHT))));
                    } else {
                        ui.label(egui::RichText::new("Method Production Suite").size(24.0).strong());
                    }
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new("Install the apps you want. Each one updates itself.").size(15.0).color(muted));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    self.help_menu(ui, &ctx);
                    let settings = egui::Button::new(egui::RichText::new("Settings").size(15.0)).corner_radius(8.0);
                    if ui.add(settings).clicked() {
                        self.open_settings();
                    }
                    let updatable = self.updatable();
                    if installs_here() && !updatable.is_empty() {
                        let label = format!("Update all ({})", updatable.len());
                        if ui.add(accent_button(ui, &label, LAUNCHER_ACCENT)).clicked() {
                            self.request_install(&ctx, updatable);
                        }
                    }
                    let refresh = egui::Button::new(egui::RichText::new("Refresh").size(15.0)).corner_radius(8.0);
                    let installed_any = self.found.iter().any(|f| matches!(f, Found::Installed(_)));
                    if ui.add_enabled(!self.scanning && self.checking == 0, refresh).on_hover_text("Look again (⌘R)").clicked() {
                        self.rescan(&ctx);
                        self.check_latest(&ctx);
                    }
                    let demo = egui::Button::new(egui::RichText::new("Demo the suite").size(15.0)).corner_radius(8.0);
                    if ui.add_enabled(installed_any, demo).on_hover_text("Open every installed app on the Field Station sample").clicked() {
                        self.demo();
                    }
                    let checked = match (self.checking, self.checked) {
                        (0, Some(at)) => format!("Checked {}", ago(at)),
                        (0, None) if !self.settings.check_for_updates => "Update checks are off".to_string(),
                        (0, None) => String::new(),
                        _ => "Checking for updates".to_string(),
                    };
                    ui.label(egui::RichText::new(checked).size(13.0).color(muted));
                });
            });
            // The launcher's own update (spec §5.2): "Update ready, restart to update", or, in a
            // copy that can't replace itself, its new version as a download.
            let status = self.updates.status();
            if let Some(line) = updates::status_line(&status) {
                if status.said.is_some() {
                    // A one-time answer to Check for Updates: kept as the notice.
                    self.notice = Some((
                        line,
                        status.phase == "failed" || matches!(status.said, Some(method_update::Said::Failed | method_update::Said::InstallFailed)),
                    ));
                } else {
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 14.0;
                        ui.label(egui::RichText::new(&line).size(14.0));
                        if status.phase == "ready" {
                            // Never while an app is being installed: closing would stop it.
                            let free = !self.updating && !self.busy() && self.queue.is_empty();
                            let button = accent_button(ui, "Restart to Update", LAUNCHER_ACCENT);
                            if ui.add_enabled(free, button).clicked() {
                                self.restart_to_update(&ctx);
                            }
                        }
                    });
                }
            }
            if let Some(version) = self.launcher_newer.clone().filter(|_| self.updates.unavailable().is_some()) {
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    ui.label(egui::RichText::new(format!("Method Launcher {version} is available.")).size(14.0));
                    if link(ui, "Download it") {
                        self.link(launcher_core::catalog::LAUNCHER_RELEASES);
                    }
                });
            }
            if let Some((text, error)) = &self.notice {
                ui.add_space(14.0);
                let colour = if *error { ui.visuals().error_fg_color } else { ui.visuals().text_color() };
                ui.label(egui::RichText::new(text).size(14.0).color(colour));
            }
            ui.add_space(24.0);
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                let columns = if ui.available_width() >= TWO_COLUMNS_FROM { 2 } else { 1 };
                for (row, chunk) in self.apps.chunks(columns).enumerate() {
                    if row > 0 {
                        ui.add_space(CARD_GAP);
                    }
                    let detail = (0..chunk.len()).any(|col| self.has_detail(row * columns + col));
                    ui.columns(columns, |cols| {
                        for (col, (ui, app)) in cols.iter_mut().zip(chunk).enumerate() {
                            self.card(ui, row * columns + col, app, detail);
                        }
                    });
                }
                ui.add_space(32.0);
                self.recent_files(ui);
                // Footer: where downloads come from, and the suite's site.
                ui.add_space(24.0);
                ui.separator();
                ui.add_space(10.0);
                if footer(ui) {
                    self.link("https://methodproduction.com");
                }
            });
        });
    }
}

/// A small rounded tag (spec §3.1): in the app's accent when there is news, quiet otherwise.
fn badge(ui: &mut egui::Ui, badge: &Badge, app: &App) {
    let dark = ui.visuals().dark_mode;
    let (text, fg, bg) = match badge {
        Badge::Behind(version) => {
            let accent = colour(if dark { app.accent.1 } else { app.accent.0 });
            (format!("{version} available"), accent, accent.gamma_multiply(if dark { 0.22 } else { 0.12 }))
        }
        Badge::UpToDate => ("Up to date".to_string(), ui.visuals().weak_text_color(), ui.visuals().extreme_bg_color),
        Badge::InDevelopment => ("In development".to_string(), ui.visuals().weak_text_color(), ui.visuals().extreme_bg_color),
    };
    egui::Frame::new().fill(bg).corner_radius(10.0).inner_margin(egui::Margin::symmetric(9, 3)).show(ui, |ui| {
        ui.label(egui::RichText::new(text).size(12.5).strong().color(fg));
    });
}

/// Text that wraps to at most two lines, ending in "…" if it runs on.
fn two_lines(ui: &mut egui::Ui, text: &str, size: f32, colour: egui::Color32) {
    let mut job = egui::text::LayoutJob::single_section(
        text.to_string(),
        egui::TextFormat { font_id: egui::FontId::proportional(size), color: colour, ..Default::default() },
    );
    job.wrap = egui::text::TextWrapping { max_width: ui.available_width(), max_rows: 2, break_anywhere: false, overflow_character: Some('…') };
    ui.label(job);
}

/// What was clicked in a recent file's row.
enum RecentClick {
    Open,
    Show,
}

/// One recent file's row: its name and folder on the left, the date and Show in Finder on the
/// right. The right side is laid out first, so a long name or folder is cut short before it.
fn recent_row(
    ui: &mut egui::Ui,
    mark: Option<&egui::TextureHandle>,
    name: &str,
    folder: &str,
    date: &str,
    app: &str,
    missing: bool,
) -> Option<RecentClick> {
    let muted = ui.visuals().weak_text_color();
    let mut clicked = None;
    let row = egui::vec2(ui.available_width(), 36.0);
    ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 18.0;
        if link(ui, SHOW_LOCATION) {
            clicked = Some(RecentClick::Show);
        }
        ui.label(egui::RichText::new(date).size(13.0).color(muted));
        if missing {
            ui.label(egui::RichText::new(format!("{app} isn't installed")).size(13.0).color(muted));
        }
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            if let Some(mark) = mark {
                ui.add(egui::Image::new((mark.id(), egui::vec2(22.0, 22.0))).corner_radius(5.0));
            }
            let opened = ui
                .add(egui::Label::new(egui::RichText::new(name).size(14.5)).sense(egui::Sense::click()).truncate())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(format!("Open in {app}"));
            if opened.clicked() {
                clicked = Some(RecentClick::Open);
            }
            // No room left after a long name: no folder, rather than a lone "…".
            if ui.available_width() >= 40.0 {
                ui.add(egui::Label::new(egui::RichText::new(folder).size(13.0).color(muted)).truncate());
            }
        });
    });
    clicked
}

/// What the footer says about downloads.
const DOWNLOADS_NOTE: &str = "Every download comes from the app's own release on GitHub and is checked before anything is installed.";

/// The footer: the note on the left and the suite's site on the right. The link is laid out
/// first, so in a narrow window the note wraps before it. Returns whether the link was clicked.
fn footer(ui: &mut egui::Ui) -> bool {
    let muted = ui.visuals().weak_text_color();
    let row = egui::vec2(ui.available_width(), 0.0);
    ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Min), |ui| {
        ui.spacing_mut().item_spacing.x = 18.0;
        let clicked = link(ui, "methodproduction.com");
        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.label(egui::RichText::new(DOWNLOADS_NOTE).size(13.0).color(muted));
        });
        clicked
    })
    .inner
}

/// A quiet text link: muted, darker on hover, with the pointing hand.
fn link(ui: &mut egui::Ui, text: &str) -> bool {
    let muted = ui.visuals().weak_text_color();
    let response = ui.add(egui::Label::new(egui::RichText::new(text).size(14.0).color(muted)).sense(egui::Sense::click()));
    let hovered = response.hovered();
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    if hovered {
        let rect = response.rect;
        let y = rect.bottom() - 1.0;
        ui.painter().line_segment([egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)], egui::Stroke::new(1.0, muted));
    }
    response.clicked()
}

/// Each app's mark as a texture; an app the launcher has no mark for draws its accent.
fn load_marks(ctx: &egui::Context, apps: &[App]) -> Vec<Option<egui::TextureHandle>> {
    apps.iter()
        .map(|app| {
            mark_png(app).and_then(decode_png).map(|image| ctx.load_texture(format!("mark-{}", app.slug), image, egui::TextureOptions::LINEAR))
        })
        .collect()
}

/// Where the website's list is kept between launches.
fn catalog_path() -> Option<PathBuf> {
    System.data().map(|d| d.join("catalog.json"))
}

/// The website's list as last read, checked again; `None` without one.
fn saved_catalog() -> Option<Vec<App>> {
    launcher_core::catalog::parse_remote(&std::fs::read_to_string(catalog_path()?).ok()?)
}

fn save_catalog(json: &str) {
    if let Some(path) = catalog_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, json);
    }
}

/// A folder with the home folder shown as `~`.
fn shorten_home(path: &std::path::Path) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => path.display().to_string(),
    }
}

/// When a file was opened, as a day: "Today", "Yesterday", or a date.
fn day(at: std::time::SystemTime) -> String {
    let secs = |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (then, now) = (secs(at).div_euclid(86_400), secs(std::time::SystemTime::now()).div_euclid(86_400));
    match now - then {
        0 => "Today".to_string(),
        1 => "Yesterday".to_string(),
        _ => {
            // Days since 1970 back to a date (Howard Hinnant's civil_from_days).
            let z = then + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + i64::from(m <= 2);
            launcher_core::release::short_date((y as u32, m as u32, d as u32))
        }
    }
}

/// The launcher's own settings, in `settings.json` in its data folder.
#[derive(Clone, Debug, PartialEq)]
struct Settings {
    /// SUITE-STANDARDS.md §1: on by default; Refresh still checks by hand.
    check_for_updates: bool,
    /// macOS: new installs go into `~/Applications` (spec §3.4). Off by default.
    home_applications: bool,
    /// Linux with apt: install the `.deb` instead of the AppImage (spec §3.4, §4.4). Off by
    /// default.
    deb: bool,
}

impl Settings {
    fn path() -> Option<PathBuf> {
        System.data().map(|d| d.join("settings.json"))
    }

    fn load() -> Settings {
        let json = Settings::path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
        let flag = |name: &str, default: bool| value.get(name).and_then(|v| v.as_bool()).unwrap_or(default);
        Settings { check_for_updates: flag("check_for_updates", true), home_applications: flag("home_applications", false), deb: flag("deb", false) }
    }

    fn choices(&self) -> launcher_sys::Choices {
        launcher_sys::Choices { home_applications: self.home_applications, deb: self.deb }
    }

    fn save(&self) -> Result<(), String> {
        let path = Settings::path().ok_or("no data folder")?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let json = serde_json::json!({
            "check_for_updates": self.check_for_updates,
            "home_applications": self.home_applications,
            "deb": self.deb,
        });
        std::fs::write(&path, format!("{json:#}\n")).map_err(|e| e.to_string())
    }
}

/// How long ago, in words.
fn ago(at: std::time::SystemTime) -> String {
    let minutes = at.elapsed().map(|d| d.as_secs() / 60).unwrap_or(0);
    match minutes {
        0 => "just now".to_string(),
        1 => "a minute ago".to_string(),
        2..=59 => format!("{minutes} minutes ago"),
        60..=119 => "an hour ago".to_string(),
        _ => format!("{} hours ago", minutes / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_read_as_dates() {
        assert_eq!(day(std::time::SystemTime::now()), "Today");
        assert_eq!(day(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_772_712_000)), "5 Mar 2026");
    }

    #[test]
    fn home_is_shortened() {
        if let Some(home) = std::env::var_os("HOME") {
            let path = PathBuf::from(home).join("Films");
            assert_eq!(shorten_home(&path), format!("~{}Films", std::path::MAIN_SEPARATOR));
        }
        assert_eq!(shorten_home(std::path::Path::new("/Volumes/Films")), "/Volumes/Films");
    }

    #[test]
    fn colours_parse() {
        assert_eq!(colour("#0E7468"), egui::Color32::from_rgb(0x0E, 0x74, 0x68));
        assert_eq!(colour("nope"), egui::Color32::GRAY);
    }
}

#[cfg(test)]
mod recent_row_tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};

    /// In the narrowest window, nothing in a row runs into what's beside it or past the edge.
    #[test]
    fn long_names_and_folders_stop_before_the_date() {
        let short = "Budget.mthd".to_string();
        let long = "~/Films/Field Station/".repeat(12);
        for (name, folder) in [(short.clone(), long.clone()), (format!("{}.mthd", "Field Station ".repeat(20)), long), (short, "~/Films".into())] {
            for missing in [false, true] {
                let (n, f) = (name.clone(), folder.clone());
                let mut harness =
                    Harness::builder().with_size(egui::vec2(660.0, 80.0)).with_context_setup(theme::use_system_font).build_ui(move |ui| {
                        recent_row(ui, None, &n, &f, "Nov 30, 2026", "Method Storyteller", missing);
                    });
                harness.run();
                let rect = |text: &str| harness.query_by_label(text).map(|node| node.rect());
                let mut cells = vec![rect(&name), rect(&folder)];
                if missing {
                    cells.push(rect("Method Storyteller isn't installed"));
                }
                cells.extend([rect("Nov 30, 2026"), rect(SHOW_LOCATION)]);
                assert!(cells.first().is_some_and(Option::is_some), "the name is shown");
                // The folder gives way when there is no room for it.
                let cells: Vec<egui::Rect> = cells.into_iter().flatten().collect();
                for pair in cells.windows(2) {
                    if let [left, right] = pair {
                        assert!(left.right() <= right.left(), "{left:?} runs into {right:?} ({missing}, {folder})");
                    }
                }
                assert!(cells.last().is_some_and(|last| last.right() <= 660.0));
            }
        }
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};

    /// From the narrowest window up, the note stops before the link, below what's above it.
    #[test]
    fn the_note_stops_before_the_link() {
        // The scroll bar takes some of the width on some systems.
        let narrowest = MIN_WINDOW.x - 2.0 * PAD;
        for width in [narrowest - 20.0, narrowest, 1000.0 - 2.0 * PAD] {
            let mut harness = Harness::builder()
                .with_size(egui::vec2(width, 120.0))
                .with_context_setup(|ctx: &egui::Context| {
                    theme::apply(ctx);
                    theme::use_system_font(ctx);
                })
                .build_ui(|ui| {
                    ui.label("Above");
                    footer(ui);
                    ui.label("Below");
                });
            harness.run();
            let rect = |text: &str| harness.get_by_label(text).rect();
            let (above, note, site, below) = (rect("Above"), rect(DOWNLOADS_NOTE), rect("methodproduction.com"), rect("Below"));
            assert!(note.right() <= site.left(), "{note:?} runs into {site:?} at {width}");
            assert!(note.left() >= 0.0 && site.right() <= width, "{note:?} and {site:?} fit in {width}");
            assert!(above.bottom() <= note.top().min(site.top()), "{above:?} {note:?} {site:?}");
            assert!(note.bottom().max(site.bottom()) <= below.top(), "{note:?} {site:?} {below:?}");
        }
    }

    /// Without this feature egui keeps a clipboard of its own, and nothing copied in the
    /// launcher reaches any other app.
    #[test]
    fn the_build_has_the_system_clipboard() {
        let manifest = include_str!("../../../Cargo.toml");
        let eframe = manifest.lines().find(|line| line.starts_with("eframe = "));
        assert!(eframe.is_some_and(|line| line.contains("\"clipboard\"")), "{eframe:?}");
    }
}
