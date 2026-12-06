//! The launcher's per-system code (docs/spec.md §4.6, §6, §10): [`System`] implements
//! `launcher-core`'s `Locate`, `Launch` and `Folders` for the system this is built for, using
//! only tools that ship with it. What those tools print is read in [`parse`], tested
//! everywhere.

pub mod deb;
pub mod fetch;
pub mod login;
pub mod net;
pub mod own_update;
pub mod parse;

#[cfg(target_os = "linux")]
pub mod install_linux;
#[cfg(target_os = "macos")]
pub mod install_macos;
#[cfg(target_os = "windows")]
pub mod install_windows;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(target_os = "windows")]
use windows as os;

use launcher_core::catalog::{App, LAUNCHER_ID};
use launcher_core::platform::{Folders, Installed, Launch, Locate, Opened};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The launcher's window couldn't open. On Windows, which shows a program's errors nowhere, a
/// message of the system's own says why; elsewhere the error itself is enough.
pub fn no_window(error: &str) {
    let text = no_window_text(error);
    #[cfg(target_os = "windows")]
    os::message(text);
    #[cfg(not(target_os = "windows"))]
    eprintln!("{text}");
}

/// What to say: one of two fixed sentences, never the error's own words.
fn no_window_text(error: &str) -> &'static str {
    if error.to_ascii_lowercase().contains("opengl") {
        "Method Launcher could not open its window. It needs a graphics driver with OpenGL 2.0 or later. Updating the graphics driver usually fixes this. Until then you can download the apps from methodproduction.com"
    } else {
        "Method Launcher could not open its window. Restarting the computer may help. If it does not, please tell us at github.com/method-production-suite/method-launcher/issues"
    }
}

/// This computer.
#[derive(Clone, Copy, Debug, Default)]
pub struct System;

impl Locate for System {
    fn locate(&self, app: &App) -> Option<Installed> {
        os::locate(app)
    }
}

impl Launch for System {
    fn is_running(&self, app: &App, installed: &Installed) -> bool {
        os::is_running(app, installed)
    }

    fn open_app(&self, app: &App, installed: &Installed, args: &[&str]) -> Result<Opened, String> {
        os::open_app(app, installed, args)
    }

    fn open_file(&self, app: &App, installed: &Installed, file: &Path) -> Result<(), String> {
        os::open_file(app, installed, file)
    }

    fn show_location(&self, path: &Path) -> Result<(), String> {
        os::show_location(path)
    }

    fn open_url(&self, url: &str) -> Result<(), String> {
        // Only links the launcher itself makes: https, no spaces or quotes to misread.
        if !url.starts_with("https://") || url.contains(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
            return Err(format!("not a link the launcher opens: {url}"));
        }
        os::open_url(url)
    }
}

/// Where an install is: shown on the app's card (docs/spec.md §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Finding the latest release.
    Finding,
    /// Downloading, with the bytes so far.
    Downloading(u64),
    /// Checking the download.
    Checking,
    /// Copying into place.
    Copying,
    /// Asking the running app to quit before it is replaced.
    Quitting,
    /// Waiting for an administrator's password (Linux's system package).
    Authorizing,
}

/// The person's choices about where and how apps are installed (docs/spec.md §3.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Choices {
    /// macOS: new installs go into `~/Applications` instead of `/Applications`.
    pub home_applications: bool,
    /// Linux on a system with apt: install the `.deb` instead of the AppImage.
    pub deb: bool,
}

/// Why an install stopped: one plain sentence for the card, and the technical detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallError {
    pub message: String,
    pub details: String,
    /// A page that helps, as (its label, its https address): the release, or how to fix it.
    pub link: Option<(String, String)>,
    /// The person cancelled it: nothing went wrong, and nothing was changed.
    pub cancelled: bool,
}

impl InstallError {
    pub fn new(message: impl Into<String>, details: impl Into<String>) -> Self {
        InstallError { message: message.into(), details: details.into(), link: None, cancelled: false }
    }

    /// A cancelled install.
    pub fn cancelled() -> Self {
        InstallError { cancelled: true, ..InstallError::new("Cancelled. Nothing was installed.", "") }
    }

    pub fn with_link(mut self, label: impl Into<String>, url: impl Into<String>) -> Self {
        self.link = Some((label.into(), url.into()));
        self
    }
}

/// Where a new install goes on macOS: `/Applications`, or `~/Applications` when Settings says
/// so (made if it isn't there yet).
#[cfg(target_os = "macos")]
pub fn new_install_folder(choices: Choices) -> PathBuf {
    if choices.home_applications
        && let Some(home) = env_path("HOME")
    {
        let dir = home.join("Applications");
        let _ = std::fs::create_dir_all(&dir);
        return dir;
    }
    PathBuf::from("/Applications")
}

/// Whether this system installs packages with apt, so the `.deb` can be offered (spec §3.4).
pub fn apt_available() -> bool {
    cfg!(target_os = "linux") && Path::new("/usr/bin/apt-get").is_file()
}

/// This system's name, as the messages say it.
pub fn system_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    }
}

/// The message for a disk that is full: how much the install needs, when that is known.
pub fn no_space(app: &App, needed: Option<u64>, details: impl Into<String>) -> InstallError {
    let message = match needed {
        Some(bytes) => format!("There isn't enough free space to install {} (it needs {}).", app.name, megabytes(bytes)),
        None => format!("There isn't enough free space to install {}.", app.name),
    };
    InstallError::new(message, details)
}

/// Bytes as the messages say them: "210 MB", rounded up.
pub fn megabytes(bytes: u64) -> String {
    format!("{} MB", bytes.div_ceil(1_000_000).max(1))
}

/// The free space where `dir` is, from the system's `df` (macOS and Linux), if it can be read.
#[cfg(unix)]
pub fn free_space(dir: &Path) -> Option<u64> {
    let text = output("df", &["-Pk", "--", &dir.to_string_lossy()])?;
    parse::df_available(&text)
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.details.is_empty() { write!(f, "{}", self.message) } else { write!(f, "{} ({})", self.message, self.details) }
    }
}

impl System {
    /// Installs or updates `app` from its latest release on this system (spec §4): over
    /// `current` when there is one, asking it to quit first when `quit` says the person agreed.
    /// `icon_png` is the app's mark, for the Linux menu entry; `choices` are the person's
    /// Settings.
    pub fn install(
        &self,
        app: &App,
        current: Option<&Installed>,
        quit: bool,
        icon_png: Option<&[u8]>,
        choices: Choices,
        stage: &dyn Fn(Stage),
    ) -> Result<Installed, InstallError> {
        #[cfg(target_os = "macos")]
        {
            let _ = icon_png;
            // An update goes where the installed copy is; a new install where Settings says.
            let dest = current.and_then(|c| c.path.parent().map(PathBuf::from)).unwrap_or_else(|| new_install_folder(choices));
            install_macos::install(app, &dest, current, quit, stage)
        }
        #[cfg(target_os = "windows")]
        {
            let _ = (icon_png, choices);
            install_windows::install(app, current, quit, stage)
        }
        #[cfg(target_os = "linux")]
        {
            install_linux::install(app, current, quit, icon_png, choices, stage)
        }
    }

    /// Leftovers from an install the launcher was quit in the middle of (spec §4.5): partial
    /// downloads, and each system's own staging copies and mounts. Only what is more than an
    /// hour old, so a check or an install running now is never touched.
    pub fn clean_up(&self) {
        if let Some(cache) = self.cache() {
            for entry in std::fs::read_dir(cache.join("downloads")).into_iter().flatten().flatten() {
                if stale(&entry.path()) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        own_update::clean_up();
        #[cfg(target_os = "macos")]
        install_macos::clean_up(&[PathBuf::from("/Applications"), env_path("HOME").unwrap_or_default().join("Applications")]);
        #[cfg(target_os = "linux")]
        install_linux::clean_up();
    }

    /// Stops `app`'s install while it is still finding, downloading or checking (spec §4.1);
    /// once copying has begun it finishes. Nothing happens if `app` isn't the one installing.
    pub fn cancel(&self, app: &App) {
        fetch::cancel(app.slug);
    }

    /// A fresh path in the launcher's cache for a scratch or downloaded file.
    pub fn scratch(&self, name: &str) -> Option<PathBuf> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = self.cache()?.join("downloads");
        std::fs::create_dir_all(&dir).ok()?;
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Some(dir.join(format!("{name}-{}-{n}", std::process::id())))
    }

    /// The version of the launcher's own latest release, from where `releases/latest`
    /// redirects (spec §5.2). The launcher doesn't update itself yet; it offers the download.
    pub fn launcher_latest(&self) -> Result<String, String> {
        let scratch = self.scratch("launcher-redirect").ok_or("no cache folder")?;
        let location = net::redirect_of(launcher_core::catalog::LAUNCHER_RELEASES, &scratch).map_err(|e| e.to_string())?;
        let tag = launcher_core::release::tag_from_location(&location).ok_or("the latest release has no version tag")?;
        Ok(tag.trim_start_matches('v').to_string())
    }

    /// An app's latest published release (spec §5.1), decided at run time: `Ok(None)` when it
    /// has none yet (its `releases/latest` answers 404). The version is the tag's; the date and
    /// the line of what's new come from its `latest.json` when it has one. The flag says
    /// whether the release offers an installer for this system: false only when its
    /// `SHA256SUMS`, which lists every file, lacks one (or the suite builds none here).
    pub fn latest_release(&self, app: &App) -> Result<Option<(launcher_core::release::Release, bool)>, String> {
        use launcher_core::release::{Release, manifest, tag_from_location};
        let scratch = |name: &str| self.scratch(&format!("{}-{name}", app.slug)).ok_or("no cache folder");
        let location = match net::redirect_of(&app.latest_url(), &scratch("redirect")?) {
            Ok(location) => location,
            Err(net::NetError::NotFound) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let tag = tag_from_location(&location).ok_or("the latest release has no version tag")?;
        let version = tag.trim_start_matches('v').to_string();
        let mut release = Release { version: version.clone(), date: None, summary: None };
        // On an Intel Mac, a release whose manifest offers no `darwin-x86_64` update has no
        // Intel code (every app's releases before it went universal): no install offered.
        let mut intel_missing = false;
        if let Ok(json) = net::fetch_text(&app.asset_url(&tag, "latest.json"), &scratch("latest.json")?)
            && let Some(found) = manifest(&json)
            && found.version == version
        {
            release = found;
            intel_missing = launcher_core::platform::Target::current() == Some(launcher_core::platform::Target::MacosX64)
                && !launcher_core::release::manifest_platforms(&json).iter().any(|p| p.starts_with("darwin-x86_64"));
        }
        let kinds = launcher_core::platform::Target::current().map(|t| t.kinds()).unwrap_or_default();
        let name = launcher_core::checksums::FILE;
        let listed = match net::fetch_text(&app.asset_url(&tag, name), &scratch(name)?) {
            Ok(sums) => kinds.iter().filter_map(|&k| app.installer(k)).any(|file| launcher_core::checksums::lookup(&sums, &file).is_some()),
            Err(_) => true,
        };
        let has_installer = !kinds.is_empty() && listed && !intel_missing;
        Ok(Some((release, has_installer)))
    }

    /// The suite's list of apps from its website (spec §9), checked; `None` when it can't be
    /// read or fails any check, and the launcher keeps the list it has.
    pub fn website_catalog(&self) -> Option<(String, Vec<App>)> {
        let json = net::fetch_text(launcher_core::catalog::CATALOG_URL, &self.scratch("apps.json")?).ok()?;
        let apps = launcher_core::catalog::parse_remote(&json)?;
        Some((json, apps))
    }

    /// An installed app's own icon as PNG bytes, about 256 pixels, if this system can read it
    /// (macOS today: the bundle's `.icns`). Cached under the launcher's cache folder.
    pub fn app_icon(&self, app: &App, installed: &Installed) -> Option<Vec<u8>> {
        let cache = self.cache()?.join("icons");
        os::app_icon(app, installed, &cache)
    }
}

/// A file an app opened lately, with when (the list's time, or else the file's own).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recent {
    pub path: PathBuf,
    pub opened: std::time::SystemTime,
}

impl System {
    /// The files `app` lists in its `recent.json` that still exist, newest first (spec §6).
    /// The list is only read; a missing or unreadable one is no files.
    pub fn recent_files(&self, app: &App) -> Vec<Recent> {
        let Some(json) = self.app_data(app).into_iter().find_map(|dir| std::fs::read_to_string(dir.join("recent.json")).ok()) else {
            return Vec::new();
        };
        launcher_core::recent::parse(&json)
            .into_iter()
            .filter(|e| e.path.is_file())
            .filter_map(|e| {
                let opened = match e.opened {
                    Some(secs) => std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(u64::try_from(secs).ok()?))?,
                    None => std::fs::metadata(&e.path).and_then(|m| m.modified()).ok()?,
                };
                Some(Recent { path: e.path, opened })
            })
            .collect()
    }
}

impl Folders for System {
    fn cache(&self) -> Option<PathBuf> {
        os::cache_root().map(|root| root.join(LAUNCHER_ID))
    }

    fn data(&self) -> Option<PathBuf> {
        os::data_roots().into_iter().next().map(|root| root.join(LAUNCHER_ID))
    }

    fn app_data(&self, app: &App) -> Vec<PathBuf> {
        os::data_roots().into_iter().map(|root| root.join(app.bundle_id)).collect()
    }
}

/// Older than an hour: a leftover, not something running now.
fn stale(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > std::time::Duration::from_secs(3600))
}

/// An environment variable that is set and not empty.
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// Runs a tool and returns what it printed, or `None` if it couldn't run or failed.
fn output(program: &str, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).stderr(Stdio::null());
    quiet(&mut command);
    let out = command.output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Runs a tool to completion, for ones that return at once (`open`, `xdg-open`).
fn run(command: &mut Command) -> Result<(), String> {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    quiet(command);
    let status = command.status().map_err(|e| e.to_string())?;
    if status.success() { Ok(()) } else { Err(format!("{:?} exited with {status}", command.get_program())) }
}

/// Starts a program that keeps running (an app), and reaps it on a thread when it exits.
/// (macOS opens apps through `open` instead.)
#[cfg(not(target_os = "macos"))]
fn start(command: &mut Command) -> Result<(), String> {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    quiet(command);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// No console window flashes up on Windows for the tools the launcher runs.
#[cfg(target_os = "windows")]
fn quiet(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(target_os = "windows"))]
fn quiet(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    #[test]
    fn a_window_that_will_not_open_says_why() {
        assert!(super::no_window_text("OpenGL(PainterError(\"egui_glow requires opengl 2.0+. \"))").contains("graphics driver"));
        assert!(super::no_window_text("something else").contains("tell us"));
        // They go into a Windows command between single quotes.
        for error in ["opengl", "x"] {
            let text = super::no_window_text(error);
            assert!(text.bytes().all(|b| b.is_ascii_alphanumeric() || b" .,/-".contains(&b)), "{text}");
        }
    }
}
