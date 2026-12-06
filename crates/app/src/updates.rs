//! The launcher's own updates (docs/spec.md §5.2): Help > Check for Updates, the automatic
//! checks (2 minutes after launch, then every 6 hours, with the switch) and "Restart to
//! Update", through the suite's updater (`method-update`, SUITE-STANDARDS.md §1), the way the
//! apps update themselves. That updater installs on Macs only (Apple silicon and Intel); on
//! Windows and Linux the same schedule, switch and button drive `launcher_sys::own_update`. A
//! copy neither can replace (a build being tried out) offers its new versions as a download.
//!
//! Releases are signed with the launcher's update key ([`PUBKEY`], key ID E115E2CD9AEE0DF9).
//! This is the one documented place its public half lives (docs/RELEASING.md points here); an
//! update whose signature does not check against it is never installed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use launcher_sys::net::Reach;
use launcher_sys::own_update::{self, Copy, Offer, Source};
use method_update::policy::TICK;
use method_update::{AppConfig, Said, Status, Updater, baked};

/// Where this app looks for a new version.
const ENDPOINT: &str = "https://github.com/method-production-suite/method-launcher/releases/latest/download/latest.json";
/// The minisign public key the releases are signed with (key ID E115E2CD9AEE0DF9), as the
/// base64 of its key box. The private half lives with the release workflow's secrets and in
/// 1Password ("Method Launcher - Update signing key"); it is never in the repository.
const PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEUxMTVFMkNEOUFFRTBERjkKUldUNURlNmF6ZUlWNFYrRFNDaHNVOG5Wd203ZlV3bU0xeUF4dzdML0lRRUxEQjJ4QlJkTytETlMK";

/// The bundle as the installer names it.
pub const BUNDLE_NAME: &str = "Method Launcher.app";

/// The suite's updater serves Macs (`darwin-aarch64` and, since method-libs#7,
/// `darwin-x86_64`).
const MAC: bool = cfg!(all(target_os = "macos", any(target_arch = "aarch64", target_arch = "x86_64")));

/// What the menu says when this build cannot update itself (a version that is not semver, say).
pub const UPDATES_LATER: &str = "This build cannot update itself; download new versions from methodproduction.com";
/// Windows or Linux, in a copy that wasn't installed the usual way.
pub const NOT_INSTALLED: &str = "This copy wasn't installed, so it can't update itself; download new versions from methodproduction.com";

pub fn update_config() -> AppConfig {
    AppConfig::new(
        crate::APP_NAME,
        BUNDLE_NAME,
        concat!("method-launcher-update/", env!("CARGO_PKG_VERSION")),
        // A rehearsal build may bake a local endpoint, a throwaway key and plain HTTP from
        // METHOD_LAUNCHER_UPDATE_ENDPOINT, _PUBKEY and _INSECURE; build.rs refuses them in any
        // other build.
        baked!(prefix = "METHOD_LAUNCHER_UPDATE", rehearsal = cfg!(feature = "rehearsal"), endpoint = ENDPOINT, pubkey = PUBKEY,),
    )
}

/// Puts back a bundle an interrupted update left hidden, before the window opens.
pub fn sweep_at_startup() {
    if MAC && let Ok(exe) = std::env::current_exe() {
        let swept = method_update::install::sweep_at_startup(&exe, &update_config().bundle);
        if swept.restored.is_some() || !swept.removed.is_empty() {
            eprintln!("update sweep: restored {:?}, removed {:?}", swept.restored, swept.removed);
        }
    }
}

/// This copy on Windows or Linux, where the launcher replaces itself.
struct Own {
    source: Source,
    copy: Copy,
    /// What the last check found, downloaded and checked.
    ready: Mutex<Option<Offer>>,
}

impl Own {
    fn this() -> Option<Self> {
        let copy = own_update::this_copy()?;
        Some(Own { source: source()?, copy, ready: Mutex::default() })
    }

    /// One check, and the download if a newer version is out, in the suite updater's own
    /// states. What it keeps of a download is whether there is one; the file is here.
    fn check(&self, updater: &Updater, manual: bool) -> Option<Said> {
        let found: Mutex<Option<Offer>> = Mutex::default();
        updater.check_with(
            manual,
            || {
                let offer = own_update::find(&self.source, &self.copy, env!("CARGO_PKG_VERSION"))?;
                if let Ok(mut slot) = found.lock() {
                    slot.clone_from(&offer);
                }
                Ok(offer.map(|o| method_update::Update {
                    current_version: env!("CARGO_PKG_VERSION").into(),
                    version: o.version,
                    body: None,
                    date: None,
                    target: std::env::consts::OS.into(),
                    download_url: self.source.repo.clone(),
                    signature: String::new(),
                    raw_json: serde_json::Value::Null,
                }))
            },
            |_| {
                let offer = found.lock().ok().and_then(|mut slot| slot.take()).ok_or("nothing was found")?;
                own_update::fetch(&self.source, &offer)?;
                if let Ok(mut slot) = self.ready.lock() {
                    *slot = Some(offer);
                }
                Ok(Vec::new())
            },
        )
    }
}

/// Where the launcher's releases are, and their key, as this build has them.
fn source() -> Option<Source> {
    let config = update_config();
    let repo = config.endpoint.strip_suffix("/releases/latest/download/latest.json")?.to_string();
    // Only a rehearsal build's values allow plain http, to its server on this computer.
    let reach = if config.allow_insecure {
        let (scheme, rest) = repo.split_once("://")?;
        Reach::Rehearsal(format!("{scheme}://{}", rest.split('/').next()?))
    } else {
        Reach::Web
    };
    Some(Source { repo, key: key_line(&config.pubkey)?, reach })
}

/// The key's own line in its key box (`PUBKEY` is the base64 of the whole box).
fn key_line(pubkey: &str) -> Option<String> {
    use base64::Engine;
    let text = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(pubkey.trim()).ok()?).ok()?;
    text.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("untrusted comment:")).map(str::to_string)
}

/// The running app's updater and the answer to the last check the writer asked for.
pub struct Updates {
    updater: Arc<Updater>,
    said: Arc<Mutex<Option<Said>>>,
    asking: Arc<AtomicBool>,
    own: Option<Arc<Own>>,
}

fn check(updater: &Updater, own: Option<&Own>, manual: bool) -> Option<Said> {
    match own {
        Some(own) => own.check(updater, manual),
        None => updater.check_now(manual),
    }
}

impl Updates {
    /// `settings`: the `updates.json` file (`None` keeps the switch in memory, for tests).
    /// `initial_automatic`: the switch from older settings, used while nothing is stored yet.
    pub fn start(ctx: &egui::Context, settings: Option<PathBuf>, initial_automatic: bool) -> Self {
        let mut updater =
            Updater::new(update_config(), env!("CARGO_PKG_VERSION"), settings, Instant::now()).with_initial_automatic(initial_automatic);
        if let Some(bundle) = std::env::current_exe().ok().as_deref().and_then(method_update::install::bundle_of_exe) {
            updater = updater.with_bundle(bundle);
        }
        let updater = Arc::new(updater);
        let own = Own::this().map(Arc::new);
        // The schedule: a look every TICK, a check when one is due. A build that cannot
        // update itself starts no timer at all.
        if (MAC || own.is_some()) && updater.unavailable().is_none() {
            let (u, own, ctx) = (updater.clone(), own.clone(), ctx.clone());
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(TICK);
                    if u.due(Instant::now()) {
                        check(&u, own.as_deref(), false);
                        ctx.request_repaint();
                    }
                }
            });
        }
        Updates { updater, said: Arc::default(), asking: Arc::default(), own }
    }

    /// Why Check for Updates cannot run here, for the menu's tooltip; `None` when it can.
    pub fn unavailable(&self) -> Option<&'static str> {
        if !MAC && self.own.is_none() {
            Some(NOT_INSTALLED)
        } else if self.updater.unavailable().is_some() {
            Some(UPDATES_LATER)
        } else {
            None
        }
    }

    pub fn automatic(&self) -> bool {
        self.updater.automatic()
    }

    pub fn set_automatic(&self, on: bool) -> std::io::Result<()> {
        self.updater.set_automatic(on)
    }

    /// Help > Check for Updates…: checks off the UI thread; the answer shows on the next frame.
    pub fn check(&self, ctx: &egui::Context) {
        if self.unavailable().is_some() || self.asking.swap(true, Ordering::SeqCst) {
            return;
        }
        let (u, own, said, asking, ctx) = (self.updater.clone(), self.own.clone(), self.said.clone(), self.asking.clone(), ctx.clone());
        std::thread::spawn(move || {
            let answer = check(&u, own.as_deref(), true);
            if let Ok(mut slot) = said.lock() {
                *slot = answer;
            }
            asking.store(false, Ordering::SeqCst);
            ctx.request_repaint();
        });
    }

    /// What to show now: the phase, plus a one-time answer, handed over once. A failure is
    /// shown once: then the updater goes back to idle.
    pub fn status(&self) -> Status {
        let said = self.said.lock().ok().and_then(|mut slot| slot.take());
        let status = self.updater.status(said);
        if status.phase == "failed" {
            self.updater.dismiss();
        }
        status
    }

    /// The work of "Restart to Update" on Windows and Linux, to run off the interface thread
    /// (it may wait for a password): puts the new version in place and starts it, and the
    /// caller exits. `None` on a Mac ([`Self::install_and_relaunch`]).
    pub fn own_install(&self) -> Option<impl FnOnce() -> Result<(), String> + Send + 'static> {
        let own = self.own.clone()?;
        Some(move || {
            let offer = own.ready.lock().ok().and_then(|slot| slot.clone()).ok_or("No update is ready.")?;
            own_update::install(&own.source, &own.copy, &offer).map_err(|e| {
                eprintln!("the launcher's own update: {e}");
                e.message
            })
        })
    }

    /// A rehearsal build's update from start to finish, with no window: one check, then the
    /// install. What it found, for the test to read.
    #[cfg(feature = "rehearsal")]
    pub fn rehearse(&self) -> Result<String, String> {
        let own = self.own.as_deref().ok_or("this copy can't update itself")?;
        let said = check(&self.updater, Some(own), true);
        let status = self.updater.status(said);
        if status.phase != "ready" {
            return Err(format!("{} {:?}", status.phase, status.message));
        }
        let install = self.own_install().ok_or("no install")?;
        install()?;
        Ok(format!("installing {}", status.version.unwrap_or_default()))
    }

    /// "Restart to Update" on a Mac: swaps the bundle, starts the new one, and the caller exits.
    pub fn install_and_relaunch(&self) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let bundle = method_update::install::bundle_of_exe(&exe).ok_or("Method Launcher is not running from an app bundle")?;
        let names = self.updater.app().bundle.clone();
        let installed = self
            .updater
            .install_ready(&bundle, &|b: &Path, new: &Path| method_update::install::admin_swap(b, new, &names))
            .map_err(|e| install_failed_note(&e))?;
        method_update::restart::relaunch(&installed.bundle)
            .map_err(|e| format!("The update installed, but Method Launcher couldn't restart ({e}). Open it again."))
    }
}

/// What the window says when Restart to Update didn't install. A code signature that isn't
/// the suite's team (method-update checks it before the swap) won't pass on a second try, so
/// it never says to try again.
pub fn install_failed_note(error: &method_update::InstallError) -> String {
    use method_update::codesign::SignatureError;
    match error {
        method_update::InstallError::Signature(SignatureError::RunningUnreadable { .. }) => {
            "This copy of Method Launcher couldn't read its own signature, so the update wasn't installed. Download the new version from methodproduction.com.".to_string()
        }
        method_update::InstallError::Signature(_) => {
            "This update isn't signed by the suite's developer, so it wasn't installed. Method Launcher is unchanged.".to_string()
        }
        e => format!("The update didn't install ({e}). It is still ready: Restart to Update tries again."),
    }
}

/// A check that failed, in words, with what to do.
fn update_check_failed(detail: Option<&str>) -> String {
    match detail.map(str::trim).filter(|d| !d.is_empty()) {
        Some(detail) => format!("Couldn't check for updates ({detail}). Help > Check for Updates tries again."),
        None => "Couldn't check for updates. Help > Check for Updates tries again.".to_string(),
    }
}

/// The status line for an update status, or `None` when there is nothing to say.
pub fn status_line(status: &Status) -> Option<String> {
    let version = status.version.as_deref().unwrap_or("");
    match (status.phase, status.said) {
        (_, Some(Said::Current)) => Some(format!("{} {} is up to date.", crate::APP_NAME, env!("CARGO_PKG_VERSION"))),
        (_, Some(Said::ReadOnly)) | ("read-only", _) if status.manual || status.said.is_some() => status.message.clone(),
        (_, Some(Said::Failed)) | ("failed", _) => Some(update_check_failed(status.message.as_deref())),
        (_, Some(Said::InstallFailed)) => Some("The update did not install. It is still ready: Restart to Update tries again.".to_string()),
        ("checking", _) if status.manual => Some("Checking for updates…".into()),
        ("downloading", _) if status.manual => Some(format!("Downloading {version}…")),
        ("ready", _) => Some(format!("Update ready: Method Launcher {version}. Restart to update.")),
        ("installing", _) => Some(format!("Installing {version}…")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(phase: &'static str, said: Option<Said>) -> Status {
        Status { phase, version: Some("0.3.0".into()), manual: true, message: Some("offline".into()), said, automatic: true, available: true }
    }

    #[test]
    fn this_build_can_update_itself() {
        let config = update_config();
        assert_eq!(config.unavailable_reason(), None, "the key decodes and the endpoint is https");
        assert!(config.endpoint.starts_with("https://github.com/method-production-suite/method-launcher/"));
    }

    #[test]
    fn its_own_releases_come_from_github_signed_with_its_key() {
        let source = source().unwrap();
        assert_eq!(source.repo, "https://github.com/method-production-suite/method-launcher");
        assert_eq!(source.key, "RWT5De6azeIV4V+DSChsU8nVwm7fUwmM1yAxw7L/IQELDB2xBRdO+DNS");
        assert_eq!(source.reach, Reach::Web);
        for bad in ["", "not base64!", "dW50cnVzdGVkIGNvbW1lbnQ6IHg="] {
            assert_eq!(key_line(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_refused_signature_says_so_plainly() {
        use method_update::InstallError;
        use method_update::codesign::SignatureError;
        let other_team = InstallError::Signature(SignatureError::TeamMismatch { expected: "A".into(), found: Some("B".into()) });
        assert_eq!(
            install_failed_note(&other_team),
            "This update isn't signed by the suite's developer, so it wasn't installed. Method Launcher is unchanged."
        );
        let invalid = InstallError::Signature(SignatureError::Invalid { team: "A".into(), detail: "x".into() });
        assert!(!install_failed_note(&invalid).contains("tries again"), "a bad signature won't pass on a second try");
        let unreadable = InstallError::Signature(SignatureError::RunningUnreadable { detail: "x".into() });
        assert!(install_failed_note(&unreadable).ends_with("Download the new version from methodproduction.com."));
        let busy = InstallError::Io("Could not move it".into());
        assert_eq!(install_failed_note(&busy), "The update didn't install (Could not move it). It is still ready: Restart to Update tries again.");
    }

    /// The launcher builds its updater with `Updater::new` and a settings file, so the
    /// high-water mark is kept beside it: once a version's download has passed its signature
    /// check, a later offer of an older one is refused before anything is downloaded.
    #[test]
    fn an_older_offer_than_one_accepted_is_refused() {
        let dir = std::env::temp_dir().join(format!("launcher-highwater-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("updates.json");
        let offer = |version: &str| method_update::Update {
            current_version: "0.2.3".into(),
            version: version.into(),
            body: None,
            date: None,
            target: "darwin-aarch64".into(),
            download_url: "https://github.com/method-production-suite/method-launcher/releases/download/x".into(),
            signature: "s".into(),
            raw_json: serde_json::Value::Null,
        };
        let updater = || Updater::new(update_config(), "0.2.3", Some(settings.clone()), Instant::now());
        let ready = |version: &str| {
            let u = updater();
            u.check_with(true, || Ok(Some(offer(version))), |_| Ok(vec![1]));
            u.status(None).phase
        };
        // 0.3.0 is offered and its download verifies (it is never installed).
        assert_eq!(ready("0.3.0"), "ready");
        assert!(dir.join("updates.high-water.json").is_file(), "kept beside updates.json");
        // A later run, still on 0.2.3, is offered 0.2.9: refused, and nothing is downloaded.
        let later = updater();
        assert_eq!(later.check_with(true, || Ok(Some(offer("0.2.9"))), |_| -> Result<Vec<u8>, String> { panic!("downloaded") }), Some(Said::Failed));
        assert!(later.status(None).message.unwrap_or_default().contains("0.3.0"));
        // The same version again, or a newer one, still passes.
        assert_eq!(ready("0.3.0"), "ready");
        assert_eq!(ready("0.3.1"), "ready");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn status_lines() {
        assert_eq!(status_line(&status("idle", Some(Said::Current))).as_deref().map(|s| s.ends_with("is up to date.")), Some(true));
        assert_eq!(
            status_line(&status("failed", Some(Said::Failed))).as_deref(),
            Some("Couldn't check for updates (offline). Help > Check for Updates tries again.")
        );
        assert_eq!(status_line(&status("checking", None)).as_deref(), Some("Checking for updates…"));
        assert_eq!(status_line(&status("ready", None)).as_deref(), Some("Update ready: Method Launcher 0.3.0. Restart to update."));
        assert_eq!(status_line(&Status { manual: false, ..status("checking", None) }), None, "automatic checks are quiet");
        assert_eq!(status_line(&status("idle", None)), None);
    }
}
