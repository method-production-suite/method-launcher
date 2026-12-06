//! Fetching from GitHub (docs/spec.md §4.1, §4.2) with the system's own `curl`, which ships
//! with macOS, Windows 10 and later, and Linux. The launcher follows redirects itself, one
//! at a time, so every hop is checked against `launcher_core::net`'s allow-list; `curl`
//! itself never follows one and accepts only https.

use launcher_core::net::is_allowed;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// At most this many redirects per request.
const MAX_REDIRECTS: usize = 6;

/// Small files (manifests, checksums): at most 1 MiB.
pub const SMALL: u64 = 1 << 20;

/// Installers: at most 1 GiB (spec §4.2).
pub const LARGE: u64 = 1 << 30;

/// Why a request failed, in words a person can be shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetError {
    /// No network: the name couldn't be looked up.
    Offline(String),
    /// curl couldn't connect, or timed out.
    Unreachable(String),
    /// The server answered 404.
    NotFound,
    /// Any other status.
    Status(u16),
    /// A redirect to a host not on the list, or not https.
    Redirected(String),
    /// Over the size limit, or the download stalled.
    Stopped(String),
    /// The disk is full.
    NoSpace(String),
    /// The person cancelled it.
    Cancelled,
    /// curl isn't there, or a local file couldn't be written.
    Local(String),
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Offline(e) => write!(f, "You're offline. Connect to the internet and try again. ({e})"),
            NetError::Unreachable(e) => write!(f, "GitHub didn't answer. Try again in a few minutes. ({e})"),
            NetError::NotFound => write!(f, "The release has no such file."),
            NetError::Status(code) => write!(f, "GitHub answered {code}. Try again in a few minutes."),
            NetError::Redirected(url) => write!(f, "The download came from somewhere unexpected, so it was stopped. ({url})"),
            NetError::Stopped(e) => write!(f, "The download stopped. Try again. ({e})"),
            NetError::NoSpace(e) => write!(f, "There isn't enough free space for the download. ({e})"),
            NetError::Cancelled => write!(f, "Cancelled."),
            NetError::Local(e) => write!(f, "{e}"),
        }
    }
}

/// Where a request, and any redirect it meets, may go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// The launcher's allow-list, over https ([`is_allowed`]).
    Web,
    /// An update rehearsal's own server on this computer (`http://127.0.0.1:<port>`), and
    /// nothing else. Only a build with the app's `rehearsal` feature makes one.
    Rehearsal(String),
}

impl Reach {
    fn allows(&self, url: &str) -> bool {
        match self {
            Reach::Web => is_allowed(url),
            Reach::Rehearsal(origin) => url.strip_prefix(origin.as_str()).is_some_and(|rest| rest.starts_with('/')),
        }
    }
}

fn curl() -> PathBuf {
    #[cfg(target_os = "macos")]
    return PathBuf::from("/usr/bin/curl");
    #[cfg(target_os = "windows")]
    return crate::env_path("SystemRoot").unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join(r"System32\curl.exe");
    // The system's own, by full path where it is, so a PATH of the person's own can't stand in.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    return ["/usr/bin/curl", "/bin/curl"].into_iter().map(PathBuf::from).find(|p| p.is_file()).unwrap_or_else(|| PathBuf::from("curl"));
}

/// One request, no redirects followed: the status and the redirect target, with the body
/// written to `dest` (nothing written for a redirect).
fn once(reach: &Reach, url: &str, dest: &Path, max: u64, stop: &dyn Fn() -> bool) -> Result<(u16, String), NetError> {
    let proto = match reach {
        Reach::Web => "=https",
        Reach::Rehearsal(_) => "=http",
    };
    let mut command = Command::new(curl());
    command
        .args(["--silent", "--show-error", "--proto", proto, "--proto-redir", proto])
        .args(["--connect-timeout", "20", "--speed-limit", "1", "--speed-time", "60"])
        .args(["--max-filesize", &max.to_string()])
        .args(["--user-agent", concat!("method-launcher/", env!("CARGO_PKG_VERSION"))])
        .arg("--output")
        .arg(dest)
        .args(["--write-out", "%{http_code} %{redirect_url}", "--", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::quiet(&mut command);
    let mut child = command.spawn().map_err(|e| NetError::Local(format!("curl couldn't run: {e}")))?;
    // Polled, so a cancel stops curl at once (it prints only a line or two, so the pipes
    // never fill while it runs).
    loop {
        if stop() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(dest);
            return Err(NetError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(e) => return Err(NetError::Local(format!("curl couldn't be watched: {e}"))),
        }
    }
    let out = child.wait_with_output().map_err(|e| NetError::Local(format!("curl's answer couldn't be read: {e}")))?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if let Some(e) = curl_failure(out.status.code(), &stderr) {
        return Err(e);
    }
    let written = String::from_utf8_lossy(&out.stdout).into_owned();
    let (code, redirect) = written.split_once(' ').unwrap_or((written.as_str(), ""));
    let code = code.trim().parse().map_err(|_| NetError::Unreachable(format!("unexpected answer {written:?}")))?;
    Ok((code, redirect.trim().to_string()))
}

/// What curl's exit code means, or `None` when it succeeded (spec §8). 6: the name couldn't be
/// looked up, which is how being offline shows; 7: no connection; 63: over --max-filesize;
/// 28: timed out or too slow (a stall at the connection is GitHub not answering); 23: couldn't
/// write, which is usually a full disk.
pub fn curl_failure(code: Option<i32>, stderr: &str) -> Option<NetError> {
    let detail = stderr.to_string();
    match code {
        Some(0) => None,
        Some(6) => Some(NetError::Offline(detail)),
        Some(63) => Some(NetError::Stopped("the file is larger than the launcher allows".into())),
        Some(28) if stderr.contains("onnect") => Some(NetError::Unreachable(detail)),
        Some(28) => Some(NetError::Stopped(detail)),
        Some(23) if is_disk_full(stderr) => Some(NetError::NoSpace(detail)),
        Some(23) => Some(NetError::Local(format!("The download couldn't be saved. {stderr}"))),
        _ => Some(NetError::Unreachable(detail)),
    }
}

/// Whether an error's text says the disk is full, on any system.
pub fn is_disk_full(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("no space left") || text.contains("not enough space") || text.contains("disk full") || text.contains("disk quota")
}

/// The redirect a URL answers with, without following it (`releases/latest` names its tag
/// this way).
pub fn redirect_of(url: &str, scratch: &Path) -> Result<String, NetError> {
    redirect_within(&Reach::Web, url, scratch)
}

/// [`redirect_of`], where `reach` allows.
pub fn redirect_within(reach: &Reach, url: &str, scratch: &Path) -> Result<String, NetError> {
    if !reach.allows(url) {
        return Err(NetError::Redirected(url.into()));
    }
    let (code, location) = once(reach, url, scratch, SMALL, &|| false)?;
    let _ = std::fs::remove_file(scratch);
    match code {
        300..=399 if !location.is_empty() => Ok(location),
        404 => Err(NetError::NotFound),
        _ => Err(NetError::Status(code)),
    }
}

/// Downloads `url` to `dest`, following allowed redirects, at most `max` bytes.
pub fn download(url: &str, dest: &Path, max: u64) -> Result<(), NetError> {
    download_until(url, dest, max, &|| false)
}

/// [`download`], stopped (and the partial file deleted) as soon as `stop` says so.
pub fn download_until(url: &str, dest: &Path, max: u64, stop: &dyn Fn() -> bool) -> Result<(), NetError> {
    download_within(&Reach::Web, url, dest, max, stop)
}

/// [`download_until`], where `reach` allows.
pub fn download_within(reach: &Reach, url: &str, dest: &Path, max: u64, stop: &dyn Fn() -> bool) -> Result<(), NetError> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        if !reach.allows(&url) {
            return Err(NetError::Redirected(url));
        }
        let (code, location) = once(reach, &url, dest, max, stop)?;
        match code {
            200 => return Ok(()),
            300..=399 if !location.is_empty() => {
                let _ = std::fs::remove_file(dest);
                url = location;
            }
            404 => return Err(NetError::NotFound),
            _ => return Err(NetError::Status(code)),
        }
    }
    Err(NetError::Redirected(url))
}

/// A small text file (a manifest, checksums), read into memory through a scratch file.
pub fn fetch_text(url: &str, scratch: &Path) -> Result<String, NetError> {
    fetch_text_within(&Reach::Web, url, scratch)
}

/// [`fetch_text`], where `reach` allows.
pub fn fetch_text_within(reach: &Reach, url: &str, scratch: &Path) -> Result<String, NetError> {
    let result = download_within(reach, url, scratch, SMALL, &|| false)
        .and_then(|()| std::fs::read_to_string(scratch).map_err(|e| NetError::Local(e.to_string())));
    let _ = std::fs::remove_file(scratch);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_curl_s_failures_as_spec_8_says() {
        assert_eq!(curl_failure(Some(0), ""), None);
        assert!(matches!(curl_failure(Some(6), "Could not resolve host: github.com"), Some(NetError::Offline(_))));
        assert!(matches!(curl_failure(Some(7), "Failed to connect"), Some(NetError::Unreachable(_))));
        assert!(matches!(curl_failure(Some(28), "Connection timed out after 20001 milliseconds"), Some(NetError::Unreachable(_))));
        assert!(matches!(curl_failure(Some(28), "Operation too slow"), Some(NetError::Stopped(_))));
        assert!(matches!(curl_failure(Some(63), ""), Some(NetError::Stopped(_))));
        assert!(matches!(curl_failure(Some(23), "Failure writing output: No space left on device"), Some(NetError::NoSpace(_))));
        assert!(matches!(curl_failure(Some(23), "Failure writing output"), Some(NetError::Local(_))));
        assert!(matches!(curl_failure(None, "killed"), Some(NetError::Unreachable(_))));
    }

    #[test]
    fn a_rehearsal_reaches_its_own_server_and_nothing_else() {
        let own = Reach::Rehearsal("http://127.0.0.1:8123".into());
        assert!(own.allows("http://127.0.0.1:8123/x"));
        for url in ["http://127.0.0.1:81234/x", "http://127.0.0.1:8123@evil.example/x", "http://127.0.0.1:8123", "https://github.com/x"] {
            assert!(!own.allows(url), "{url}");
        }
        assert!(Reach::Web.allows("https://github.com/x"));
        assert!(!Reach::Web.allows("http://127.0.0.1:8123/x"));
    }

    #[test]
    fn a_cancel_stops_before_anything_is_fetched() {
        let dest = std::env::temp_dir().join(format!("launcher-cancel-{}", std::process::id()));
        let result = download_until("https://github.com/method-production-suite/method-launcher/releases/latest", &dest, SMALL, &|| true);
        assert_eq!(result, Err(NetError::Cancelled));
        assert!(!dest.exists());
    }

    #[test]
    fn knows_a_full_disk_on_every_system() {
        assert!(is_disk_full("No space left on device (os error 28)"));
        assert!(is_disk_full("There is not enough space on the disk. (os error 112)"));
        assert!(!is_disk_full("Permission denied"));
    }
}
