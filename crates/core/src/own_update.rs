//! Which of the launcher's own releases it may move to on Windows and Linux (docs/spec.md
//! §5.2). A release is offered only when the signed `SHA256SUMS` itself belongs to the version
//! its tag says, and that version is newer than the one running.

use crate::version::{Version, is_newer};

/// The version a launcher release's checksum list is for: the one in the name of the Mac
/// update it lists, `Method-Launcher_<version>_universal.app.tar.gz`, which every release
/// since 0.1.2 has. `None` unless exactly one line names one.
pub fn listed_version(sums: &str) -> Option<&str> {
    let mut found = sums.lines().filter_map(|line| {
        let (_, name) = line.trim_end_matches('\r').split_once(' ')?;
        let name = name.trim_start_matches(' ').trim_start_matches('*');
        name.strip_prefix("Method-Launcher_")?.strip_suffix("_universal.app.tar.gz")
    });
    let version = found.next()?;
    (found.next().is_none() && Version::parse(version).is_some()).then_some(version)
}

/// The version `tag` offers to a launcher at version `running`: `None` when it isn't newer, or
/// is a pre-release.
pub fn offered<'a>(tag: &'a str, running: &str) -> Option<&'a str> {
    let version = tag.strip_prefix('v')?;
    (Version::parse(version)?.pre.is_empty() && is_newer(version, running)).then_some(version)
}

/// Whether the signed list `sums` is `version`'s own.
pub fn list_is_for(sums: &str, version: &str) -> bool {
    listed_version(sums) == Some(version)
}

/// The launcher's own AppImage for this chip, as its releases name it.
pub fn appimage() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("Method-Launcher-linux-x86_64.AppImage"),
        "aarch64" => Some("Method-Launcher-linux-aarch64.AppImage"),
        _ => None,
    }
}

/// The launcher's own system package for this chip.
pub fn deb() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("Method-Launcher-linux-amd64.deb"),
        "aarch64" => Some("Method-Launcher-linux-arm64.deb"),
        _ => None,
    }
}

/// The launcher's own Windows setup.
pub const SETUP: &str = "Method-Launcher-windows-x64-setup.exe";

#[cfg(test)]
mod tests {
    use super::*;

    const SUMS: &str = "a1bd  Method-Launcher-linux-x86_64.AppImage\n0382 *Method-Launcher-windows-x64-setup.exe\r\nb8ad  Method-Launcher_0.3.0_universal.app.tar.gz\n585a  Method-Launcher_0.3.0_universal.app.tar.gz.sig\n";

    #[test]
    fn a_list_says_which_version_it_is_for() {
        assert_eq!(listed_version(SUMS), Some("0.3.0"));
        assert!(list_is_for(SUMS, "0.3.0"));
        assert!(!list_is_for(SUMS, "0.3.1"), "another release's list");
        let two = format!("{SUMS}b8ad  Method-Launcher_0.4.0_universal.app.tar.gz\n");
        for bad in [two.as_str(), "", "a1bd  Method-Launcher-linux-x86_64.AppImage\n", "b8ad  Method-Launcher_soon_universal.app.tar.gz\n"] {
            assert_eq!(listed_version(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_newer_release_is_offered() {
        assert_eq!(offered("v0.3.0", "0.2.4"), Some("0.3.0"));
        for tag in ["v0.2.4", "v0.2.3", "v0.3.0-rc.1", "0.3.0", "v", "vsoon", ""] {
            assert_eq!(offered(tag, "0.2.4"), None, "{tag}");
        }
        assert_eq!(offered("v0.3.0", "dev"), None);
    }
}
