//! The launcher's own updates on Windows and Linux (docs/spec.md §5.2). On a Mac the suite's
//! updater does this.
//!
//! [`find`] looks at the latest release: its checksum list must be signed with the launcher's
//! own key and be that version's own list, and the version must be newer than this one.
//! [`fetch`] downloads this copy's kind of file and checks it against the list. [`install`],
//! when the person chooses Restart to Update, checks it again, puts it in place and starts it:
//!
//! - an AppImage is staged beside the running one, started once to see that it runs, and
//!   renamed over it;
//! - the `.deb` goes through the administrator step every app's does (src/deb.rs);
//! - on Windows, where a running program can't be replaced, a copy of this launcher in a fresh
//!   folder of the person's own waits for this one to close, checks the setup once more while
//!   nothing can change it, runs it, and opens the launcher again: the new one, or the old one
//!   with what went wrong ([`finish`]).
//!
//! Until the last step of each, the installed launcher is untouched.

use crate::fetch::{fail, hash_file};
use crate::net::{self, LARGE, NetError, Reach};
use crate::{InstallError, System};
use launcher_core::platform::Folders;
use launcher_core::release::tag_from_location;
use launcher_core::{checksums, own_update};
use std::path::{Path, PathBuf};

/// Where the launcher's releases are, and the key they are signed with.
#[derive(Clone, Debug)]
pub struct Source {
    /// `https://github.com/<org>/method-launcher`.
    pub repo: String,
    /// The public key's base64 line.
    pub key: String,
    pub reach: Reach,
}

/// How this copy was installed, for the ones that can be replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Copy {
    AppImage(PathBuf),
    Deb,
    /// Windows, with whether it was installed for everyone.
    Setup {
        all_users: bool,
    },
}

/// A release newer than this launcher, its list checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub version: String,
    tag: String,
    file: String,
    sha256: String,
}

impl Copy {
    fn file(&self) -> Option<&'static str> {
        match self {
            Copy::AppImage(_) => own_update::appimage(),
            Copy::Deb => own_update::deb(),
            Copy::Setup { .. } => Some(own_update::SETUP),
        }
    }
}

/// This copy, if it can be replaced where it is.
pub fn this_copy() -> Option<Copy> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(target_os = "linux")]
    {
        linux_copy(
            &exe,
            crate::env_path("APPIMAGE").as_deref(),
            crate::env_path("APPDIR").as_deref(),
            Path::new("/var/lib/dpkg/info/method-launcher.list").is_file() && crate::apt_available(),
        )
        .filter(|copy| match copy {
            Copy::AppImage(path) => can_write_beside(path),
            _ => true,
        })
    }
    #[cfg(target_os = "windows")]
    {
        windows::this_copy(&exe)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = exe;
        None
    }
}

/// Linux: the AppImage this runs from, or the package. `$APPIMAGE` alone isn't enough: a
/// launcher started by another app's AppImage inherits that app's, so this program must be in
/// the folder the AppImage is mounted at.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_copy(exe: &Path, appimage: Option<&Path>, appdir: Option<&Path>, packaged: bool) -> Option<Copy> {
    if let (Some(appimage), Some(appdir)) = (appimage, appdir)
        && appdir.is_absolute()
        && appdir.parent().is_some()
        && exe.starts_with(appdir)
    {
        return appimage.canonicalize().ok().filter(|p| p.is_file()).map(Copy::AppImage);
    }
    (packaged && exe == Path::new(DEB_BINARY)).then_some(Copy::Deb)
}

/// Windows: which of the launcher's two possible installs, for one person or for everyone, is
/// the one in `folder`, from what the system says of each. Both can be there at once. The
/// folder's name isn't readable when it has letters the system's tool can't print; then the
/// only install there is must be it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_install(folder: &str, person: Option<&str>, everyone: Option<&str>) -> Option<bool> {
    let plain = |path: &str| path.trim().trim_matches('"').trim_end_matches(['\\', '/']).to_lowercase();
    let here = |location: Option<&str>| location.is_some_and(|l| !plain(l).is_empty() && plain(l) == plain(folder));
    match (here(person), here(everyone)) {
        (true, false) => return Some(false),
        (false, true) => return Some(true),
        (true, true) => return None,
        (false, false) => {}
    }
    if folder.is_ascii() {
        return None;
    }
    match (person, everyone) {
        (Some(_), None) => Some(false),
        (None, Some(_)) => Some(true),
        _ => None,
    }
}

/// Where the package puts the launcher.
const DEB_BINARY: &str = "/usr/bin/method-launcher-app";

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn can_write_beside(path: &Path) -> bool {
    let Some(probe) = staging(path) else { return false };
    let made = std::fs::OpenOptions::new().write(true).create_new(true).open(&probe).is_ok();
    made && std::fs::remove_file(&probe).is_ok()
}

/// The staging name beside an AppImage, hidden, on the same disk.
#[cfg_attr(not(unix), allow(dead_code))]
fn staging(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_string_lossy();
    Some(path.with_file_name(format!(".{name}.update-{}", std::process::id())))
}

/// The newer release, if one is out.
pub fn find(source: &Source, copy: &Copy, running: &str) -> Result<Option<Offer>, String> {
    let scratch = |name: &str| System.scratch(&format!("launcher-{name}")).ok_or_else(|| "the launcher has no cache folder".to_string());
    let say = |e: NetError| e.to_string();
    let location = net::redirect_within(&source.reach, &format!("{}/releases/latest", source.repo), &scratch("redirect")?).map_err(say)?;
    let tag = tag_from_location(&location).ok_or("the latest release has no version tag")?;
    if own_update::offered(&tag, running).is_none() {
        return Ok(None);
    }
    let base = format!("{}/releases/download/{tag}", source.repo);
    let text = |file: &str| net::fetch_text_within(&source.reach, &format!("{base}/{file}"), &scratch(file)?).map_err(say);
    let sums = text(checksums::FILE)?;
    let signature = text(checksums::SIGNATURE)?;
    let file = copy.file().ok_or("there is no build for this computer")?;
    offer(&tag, running, file, &sums, &signature, &source.key).map(Some)
}

/// The release `tag` as an offer, once its list is checked.
fn offer(tag: &str, running: &str, file: &str, sums: &str, signature: &str, key: &str) -> Result<Offer, String> {
    let version = own_update::offered(tag, running).ok_or("the release isn't newer")?;
    if !checksums::signed_by(sums, signature, key) {
        return Err("the release isn't signed with Method Launcher's key".into());
    }
    if !own_update::list_is_for(sums, version) {
        return Err("the release's signed list isn't that version's".into());
    }
    let sha256 = checksums::lookup(sums, file).ok_or_else(|| format!("the release doesn't list {file}"))?;
    Ok(Offer { version: version.into(), tag: tag.into(), file: file.into(), sha256 })
}

/// Where updates are kept until they are installed: one folder per running launcher.
fn folder() -> Option<PathBuf> {
    System.cache().map(|c| c.join("own-update"))
}

/// The offer, downloaded and checked against the signed list.
pub fn fetch(source: &Source, offer: &Offer) -> Result<PathBuf, String> {
    let dir = folder().ok_or("the launcher has no cache folder")?.join(format!("ready-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(&offer.file);
    if matches(&path, &offer.sha256) {
        return Ok(path);
    }
    let url = format!("{}/releases/download/{}/{}", source.repo, offer.tag, offer.file);
    net::download_within(&source.reach, &url, &path, LARGE, &|| false).map_err(|e| e.to_string())?;
    if !matches(&path, &offer.sha256) {
        let _ = std::fs::remove_file(&path);
        return Err("the download doesn't match the release's signed list".into());
    }
    Ok(path)
}

fn matches(path: &Path, sha256: &str) -> bool {
    hash_file(path).is_ok_and(|actual| actual.eq_ignore_ascii_case(sha256))
}

/// Puts the update in place and starts it; the caller then closes at once. Anything that goes
/// wrong before that leaves this launcher as it was.
pub fn install(source: &Source, copy: &Copy, offer: &Offer) -> Result<(), InstallError> {
    // Fetched again only if it has gone since.
    let path = fetch(source, offer).map_err(|e| fail("The update couldn't be downloaded. Method Launcher is unchanged.", e))?;
    match copy {
        #[cfg(unix)]
        Copy::AppImage(target) => {
            replace_appimage(&path, target, offer)?;
            start_new(target, &[])
        }
        #[cfg(target_os = "linux")]
        Copy::Deb => {
            install_deb(&path, offer)?;
            start_new(Path::new(DEB_BINARY), &[])
        }
        #[cfg(target_os = "windows")]
        Copy::Setup { all_users } => windows::hand_over(&path, *all_users, offer),
        #[allow(unreachable_patterns)]
        _ => Err(fail(UNCHANGED, "this copy isn't one that can be replaced")),
    }
}

const UNCHANGED: &str = "The update didn't install. Method Launcher is unchanged.";
/// Stopped where the system may have replaced some of it.
const UNFINISHED: &str = "The update didn't finish. If Method Launcher won't open next time, install it again from methodproduction.com.";

/// Starts the new launcher, free of what the old AppImage put in the environment.
#[cfg(unix)]
fn start_new(program: &Path, args: &[&str]) -> Result<(), InstallError> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(program);
    for name in APPIMAGE_ENVIRONMENT {
        command.env_remove(name);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| fail("The update installed, but Method Launcher couldn't restart. Open it again.", e.to_string()))
}

#[cfg(unix)]
const APPIMAGE_ENVIRONMENT: [&str; 4] = ["APPIMAGE", "APPDIR", "ARGV0", "OWD"];

/// The new AppImage over the running one, which goes on running from the file it opened.
#[cfg(unix)]
fn replace_appimage(new: &Path, target: &Path, offer: &Offer) -> Result<(), InstallError> {
    let staged = staging(target).ok_or_else(|| fail(UNCHANGED, "the AppImage has no name"))?;
    let result =
        stage_appimage(new, &staged, target, offer).and_then(|()| std::fs::rename(&staged, target).map_err(|e| format!("{}: {e}", target.display())));
    result.map_err(|details| {
        let _ = std::fs::remove_file(&staged);
        fail(UNCHANGED, details)
    })
}

#[cfg(unix)]
fn stage_appimage(new: &Path, staged: &Path, target: &Path, offer: &Offer) -> Result<(), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    {
        let mut from = std::fs::File::open(new).map_err(|e| e.to_string())?;
        let mut to = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(staged).map_err(|e| e.to_string())?;
        std::io::copy(&mut from, &mut to).and_then(|_| to.sync_all()).map_err(|e| e.to_string())?;
    }
    // The staged copy is what will run, so it is the one checked.
    if !matches(staged, &offer.sha256) {
        return Err("the staged copy doesn't match the release's signed list".into());
    }
    let mode = std::fs::metadata(target).map(|m| m.permissions().mode()).unwrap_or(0o755);
    std::fs::set_permissions(staged, std::fs::Permissions::from_mode((mode & 0o777) | 0o700)).map_err(|e| e.to_string())?;
    says_its_version(staged, &offer.version)
}

/// Starts `program --version`, which opens no window, and waits for it to name `version`.
#[cfg(unix)]
fn says_its_version(program: &Path, version: &str) -> Result<(), String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut command = Command::new(program);
    for name in APPIMAGE_ENVIRONMENT {
        command.env_remove(name);
    }
    let mut child = command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("the new version doesn't start: {e}"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the new version didn't answer".into());
            }
        }
    };
    let mut said = String::new();
    if let Some(out) = child.stdout.take() {
        let _ = out.take(1000).read_to_string(&mut said);
    }
    let expected = format!("method-launcher-app {version} (");
    if status.success() && said.starts_with(&expected) { Ok(()) } else { Err(format!("the new version said {said:?} ({status})")) }
}

/// The new package, through the administrator step (src/deb.rs): root checks its own copy of
/// the file, and apt refuses to go back to an older version.
#[cfg(target_os = "linux")]
fn install_deb(file: &Path, offer: &Offer) -> Result<(), InstallError> {
    use std::process::{Command, Stdio};
    const PACKAGE: &str = "method-launcher";
    let args = crate::deb::pkexec_args(file, &offer.sha256, PACKAGE, Path::new(crate::deb::HELPER).is_file())
        .ok_or_else(|| fail(UNCHANGED, "no SHA-256 for the .deb"))?;
    let out = Command::new(crate::deb::pkexec())
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| fail(UNCHANGED, e.to_string()))?;
    let code = out.status.code();
    if code != Some(0) {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(fail(deb_refused(code), format!("the administrator step ended with {code:?}: {stderr}")));
    }
    let installed = crate::output("dpkg-query", &["-W", "-f", "${Status}\t${Version}", PACKAGE]).and_then(|out| crate::parse::dpkg_version(&out));
    if installed.as_deref() == Some(offer.version.as_str()) { Ok(()) } else { Err(fail(UNFINISHED, format!("dpkg says {installed:?}"))) }
}

/// What the administrator step's exit code says (src/deb.rs, `INSTALL`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn deb_refused(code: Option<i32>) -> &'static str {
    match code {
        Some(126 | 127) => "Not updated: the password wasn't given. Method Launcher is unchanged.",
        Some(3..=5) => UNCHANGED,
        // apt itself, which may have begun.
        _ => UNFINISHED,
    }
}

/// Run by the Windows helper, `--finish-update ...`: see the module's comment. Its exit code.
pub fn finish(args: &[std::ffi::OsString]) -> i32 {
    #[cfg(target_os = "windows")]
    {
        windows::finish(args)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = args;
        2
    }
}

/// What the launcher says when the helper has opened it again (`--after-update <how>`), and
/// whether something went wrong.
pub fn after(how: &str, version: &str) -> Option<(String, bool)> {
    let unchanged = |why: &str| Some((format!("{why} Method Launcher is unchanged."), true));
    match how {
        "done" => Some((format!("Updated to Method Launcher {version}."), false)),
        "open" => unchanged("The update didn't install, because another Method Launcher was open."),
        "changed" => unchanged("The update was changed after it was checked, so it wasn't installed."),
        "cancelled" => unchanged("The update was cancelled."),
        "failed" => unchanged("The update didn't install."),
        "unfinished" => Some((UNFINISHED.to_string(), true)),
        _ => None,
    }
}

/// Leftovers at each start: updates downloaded by launchers long gone, and Windows helpers'
/// folders. Only what is more than an hour old, so an update under way is never touched; a
/// helper deletes its own setup as it ends.
pub fn clean_up() {
    let Some(dir) = folder() else { return };
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if (name.starts_with("helper-") || name.starts_with("ready-")) && crate::stale(&entry.path()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use super::{Copy, Offer, UNCHANGED, fail, folder};
    use crate::InstallError;
    use launcher_core::own_update::SETUP;
    use std::ffi::OsString;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// The launcher's uninstall entry (packaging/windows/method-launcher.iss, AppId).
    const ENTRY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{A03F8A0C-C2A9-4F7D-8A3A-85521D927141}_is1";
    const HELPER: &str = "method-launcher-update.exe";
    /// Others may read the file, and so run it, while this one has it open; none may change,
    /// move or delete it.
    const SHARE_READ: u32 = 1;

    fn system32(tool: &str) -> PathBuf {
        crate::env_path("SystemRoot").unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("System32").join(tool)
    }

    /// What is installed for the person, or for everyone.
    fn entry(all_users: bool) -> Option<crate::parse::RegEntry> {
        let key = format!("{}\\{ENTRY}", if all_users { "HKLM" } else { "HKCU" });
        let listing = crate::output(&system32("reg.exe").to_string_lossy(), &["query", &key])?;
        crate::parse::reg_uninstall(&listing, "Method Launcher")
    }

    /// A copy the setup installed has its uninstaller beside it.
    pub fn this_copy(exe: &Path) -> Option<Copy> {
        if !exe.with_file_name("unins000.exe").is_file() {
            return None;
        }
        let (person, everyone) = (entry(false), entry(true));
        let location = |e: &Option<crate::parse::RegEntry>| e.as_ref().map(|e| e.install_location.clone());
        super::windows_install(&exe.parent()?.to_string_lossy(), location(&person).as_deref(), location(&everyone).as_deref())
            .map(|all_users| Copy::Setup { all_users })
    }

    /// Starts the helper in a folder of its own. The launcher closes next.
    pub fn hand_over(setup: &Path, all_users: bool, offer: &Offer) -> Result<(), InstallError> {
        let problem = |e: std::io::Error| fail(UNCHANGED, e.to_string());
        let exe = std::env::current_exe().map_err(problem)?;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
        let dir = folder().ok_or_else(|| fail(UNCHANGED, "no cache folder"))?.join(format!("helper-{}-{now}", std::process::id()));
        // Under the person's own AppData; made here, so it isn't one already there.
        std::fs::create_dir(&dir).map_err(problem)?;
        let start = || -> std::io::Result<()> {
            let helper = dir.join(HELPER);
            std::fs::copy(&exe, &helper)?;
            std::fs::copy(setup, dir.join(SETUP))?;
            let mut command = Command::new(&helper);
            command
                .current_dir(&dir)
                .arg("--finish-update")
                .args([offer.sha256.as_str(), offer.version.as_str(), if all_users { "everyone" } else { "person" }])
                .arg(&exe)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::quiet(&mut command);
            command.spawn().map(|_| ())
        };
        start().map_err(|e| {
            let _ = std::fs::remove_dir_all(&dir);
            problem(e)
        })
    }

    /// The helper: `<sha256> <version> <person|everyone> <the launcher>`.
    pub fn finish(args: &[OsString]) -> i32 {
        let (Ok(me), [sha256, version, who, exe]) = (std::env::current_exe(), args) else { return 2 };
        let Some(dir) = me.parent().filter(|d| me.ends_with(HELPER) && d.join(SETUP).is_file()) else { return 2 };
        let (sha256, version, exe) = (sha256.to_string_lossy(), version.to_string_lossy(), PathBuf::from(exe));
        let all_users = who == "everyone";
        let how = run(dir, &sha256, &version, all_users, &exe);
        let _ = std::fs::remove_file(dir.join(SETUP));
        // Should the setup have stopped with the program gone, this is a copy of it.
        if !exe.is_file() {
            let _ = std::fs::copy(&me, &exe);
        }
        let mut command = Command::new(&exe);
        command.args(["--after-update", how]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if let Some(home) = exe.parent() {
            command.current_dir(home);
        }
        match command.spawn() {
            Ok(_) if how == "done" => 0,
            _ => 1,
        }
    }

    fn run(dir: &Path, sha256: &str, version: &str, all_users: bool, exe: &Path) -> &'static str {
        if !closed(exe) {
            return "open";
        }
        let setup = dir.join(SETUP);
        // Held open until the setup has ended, so what was checked is what runs.
        let Ok(mut held) = std::fs::OpenOptions::new().read(true).share_mode(SHARE_READ).open(&setup) else { return "changed" };
        if !same(&mut held, sha256) {
            return "changed";
        }
        // Its progress shows and can be cancelled; it asks nothing, closes no other program
        // and never restarts the computer. Windows still asks for an administrator when the
        // launcher was installed for everyone.
        let status = Command::new(&setup)
            .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/NOCLOSEAPPLICATIONS"])
            .arg(if all_users { "/ALLUSERS" } else { "/CURRENTUSER" })
            .stdin(Stdio::null())
            .status();
        drop(held);
        let code = status.ok().and_then(|s| s.code());
        // For anyone asking what happened: deleted with the folder at a later start.
        let now = entry(all_users).map(|e| e.version);
        let _ = std::fs::write(dir.join("ended.txt"), format!("The setup ended with {code:?}; {now:?} is installed.\n"));
        match code {
            Some(0) if now.as_deref() == Some(version) => "done",
            // Inno Setup's codes for ending before it changed anything: cancelled, or it
            // couldn't begin.
            Some(2) => "cancelled",
            Some(1 | 3 | 7 | 8) => "failed",
            // Cancelled or stopped part-way: it doesn't put back what it replaced.
            _ => "unfinished",
        }
    }

    fn same(file: &mut std::fs::File, sha256: &str) -> bool {
        use std::io::Read;
        let mut hasher = launcher_core::checksums::Hasher::default();
        let mut buffer = vec![0; 1 << 16];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => return hasher.hex().eq_ignore_ascii_case(sha256),
                Ok(n) => hasher.update(buffer.get(..n).unwrap_or_default()),
                Err(_) => return false,
            }
        }
    }

    /// Waits up to a minute for every launcher to close.
    fn closed(exe: &Path) -> bool {
        let Some(name) = exe.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) else { return false };
        let tasklist = system32("tasklist.exe");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let running = crate::output(&tasklist.to_string_lossy(), &["/FI", &format!("IMAGENAME eq {name}"), "/NH"]);
            if running.is_some_and(|out| !out.to_ascii_lowercase().contains(&name)) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The launcher's own 0.2.4 release.
    const SUMS: &str = include_str!("../../core/fixtures/launcher-0.2.4.SHA256SUMS");
    const SIGNATURE: &str = include_str!("../../core/fixtures/launcher-0.2.4.minisig");
    const KEY: &str = "RWT5De6azeIV4V+DSChsU8nVwm7fUwmM1yAxw7L/IQELDB2xBRdO+DNS";
    const FILE: &str = "Method-Launcher-linux-x86_64.AppImage";

    #[test]
    fn a_real_release_is_offered_to_an_older_launcher_only() {
        let offered = offer("v0.2.4", "0.2.3", FILE, SUMS, SIGNATURE, KEY).unwrap();
        assert_eq!((offered.version.as_str(), offered.file.as_str()), ("0.2.4", FILE));
        assert_eq!(offered.sha256, "930dd1afa91d010f6e5c76a66794e9c03feef0188332be74178732916153f61c");
        assert!(offer("v0.2.4", "0.2.4", FILE, SUMS, SIGNATURE, KEY).is_err());
        assert!(offer("v0.2.4", "0.3.0", FILE, SUMS, SIGNATURE, KEY).is_err());
    }

    #[test]
    fn a_list_must_be_signed_complete_and_its_own_release_s() {
        let no = |tag: &str, file: &str, sums: &str, signature: &str, key: &str| offer(tag, "0.2.3", file, sums, signature, key).unwrap_err();
        assert!(no("v0.2.4", FILE, &SUMS.replace("930dd1", "030dd1"), SIGNATURE, KEY).contains("isn't signed"));
        assert!(no("v0.2.4", FILE, SUMS, "", KEY).contains("isn't signed"));
        let reader = launcher_core::catalog::apps().iter().find(|a| a.slug == "reader").and_then(|a| a.update_key).unwrap();
        assert!(no("v0.2.4", FILE, SUMS, SIGNATURE, reader).contains("isn't signed"));
        // A tag the list is not for.
        assert!(no("v0.2.5", FILE, SUMS, SIGNATURE, KEY).contains("isn't that version's"));
        assert!(no("v0.2.4", "Method-Launcher-linux-riscv.AppImage", SUMS, SIGNATURE, KEY).contains("doesn't list"));
    }

    // Linux paths, which Windows doesn't read as absolute.
    #[cfg(unix)]
    #[test]
    fn a_copy_knows_how_it_was_installed() {
        let dir = std::env::temp_dir().join(format!("launcher-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("Method-Launcher.AppImage");
        std::fs::write(&image, "x").unwrap();
        let mounted = Path::new("/tmp/.mount_MethodX");
        let inside = mounted.join("usr/bin/method-launcher-app");
        let package = Path::new(DEB_BINARY);
        assert_eq!(linux_copy(&inside, Some(&image), Some(mounted), false), Some(Copy::AppImage(image.canonicalize().unwrap())));
        // The package, opened by another app's AppImage, is still the package.
        assert_eq!(linux_copy(package, Some(&image), Some(mounted), true), Some(Copy::Deb));
        assert_eq!(linux_copy(package, None, None, false), None, "not from the package");
        assert_eq!(linux_copy(Path::new("/home/you/target/release/method-launcher-app"), Some(&image), Some(mounted), true), None, "a build");
        assert_eq!(linux_copy(package, Some(&image), Some(Path::new("/")), false), None);
        assert_eq!(linux_copy(&inside, Some(&dir.join("gone")), Some(mounted), false), None);
        assert!(can_write_beside(&image) && !can_write_beside(Path::new("/nowhere/x.AppImage")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_windows_copy_is_the_install_in_its_own_folder() {
        let (mine, shared) = (r"C:\Users\you\AppData\Local\Programs\Method Launcher", r"C:\Program Files\Method Launcher");
        let (mine_said, shared_said) = (format!("{mine}\\"), format!("{shared}\\"));
        let which = |folder: &str, person, everyone| windows_install(folder, person, everyone);
        // Both installed: the one running is the one updated.
        assert_eq!(which(mine, Some(&mine_said), Some(&shared_said)), Some(false));
        assert_eq!(which(shared, Some(&mine_said), Some(&shared_said)), Some(true));
        assert_eq!(which(&shared.to_uppercase(), None, Some(&shared_said)), Some(true));
        // A copy that is neither.
        assert_eq!(which(r"D:\copied", Some(&mine_said), Some(&shared_said)), None);
        assert_eq!(which(mine, None, Some(&shared_said)), None);
        assert_eq!(which(mine, None, None), None);
        // A name the system's tool can't print.
        let named = "C:\\Users\\Zoë\\AppData\\Local\\Programs\\Method Launcher";
        let garbled = "C:\\Users\\Zo\u{fffd}\\AppData\\Local\\Programs\\Method Launcher\\";
        assert_eq!(which(named, Some(garbled), None), Some(false));
        assert_eq!(which(named, Some(garbled), Some(&shared_said)), None, "can't tell");
    }

    #[cfg(unix)]
    #[test]
    fn an_appimage_is_replaced_only_by_one_that_is_checked_and_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("launcher-appimage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (target, new) = (dir.join("Launcher.AppImage"), dir.join("new"));
        let offer_of = |path: &Path| Offer { version: "0.3.0".into(), tag: "v0.3.0".into(), file: FILE.into(), sha256: hash_file(path).unwrap() };
        let script = |says: &str| format!("#!/bin/sh\necho 'method-launcher-app {says} (Method Launcher)'\n");
        let old = script("0.2.4");
        let reset = || {
            let _ = std::fs::remove_file(&target);
            std::fs::write(&target, &old).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let unchanged = |why: &str| {
            assert_eq!(std::fs::read_to_string(&target).unwrap(), old, "{why}");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "{why}: nothing left behind");
        };
        reset();
        // Not what the signed list says.
        std::fs::write(&new, script("0.3.0")).unwrap();
        let good = offer_of(&new);
        std::fs::write(&new, script("0.3.0 ")).unwrap();
        assert!(replace_appimage(&new, &target, &good).is_err());
        unchanged("altered");
        // Listed, but it doesn't start, or is another version.
        for bad in ["#!/bin/sh\nexit 1\n".to_string(), "not a program".into(), script("0.3.1")] {
            std::fs::write(&new, &bad).unwrap();
            assert!(replace_appimage(&new, &target, &offer_of(&new)).is_err());
            unchanged(&bad);
        }
        // The real one.
        std::fs::write(&new, script("0.3.0")).unwrap();
        replace_appimage(&new, &target, &offer_of(&new)).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), script("0.3.0"));
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_ending_has_words() {
        assert_eq!(after("done", "0.3.0"), Some(("Updated to Method Launcher 0.3.0.".into(), false)));
        for how in ["open", "changed", "cancelled", "failed"] {
            assert!(after(how, "0.2.4").is_some_and(|(text, wrong)| wrong && text.ends_with("Method Launcher is unchanged.")));
        }
        assert_eq!(after("<b>", "0.2.4"), None, "nothing else is ever shown");
        assert!(after("unfinished", "0.2.4").is_some_and(|(text, wrong)| wrong && !text.contains("unchanged")));
        assert!(deb_refused(Some(126)).starts_with("Not updated"));
        assert_eq!((deb_refused(Some(3)), deb_refused(Some(100)), deb_refused(None)), (UNCHANGED, UNFINISHED, UNFINISHED));
    }
}
