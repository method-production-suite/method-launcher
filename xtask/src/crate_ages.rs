//! scripts/check-crate-ages.py's exceptions, executed (SUITE-STANDARDS.md §6). The script is
//! the suite's shared one, copied verbatim from method-libs; these tests pin the rules this
//! repository's release depends on: `--release` honours the RUSTSEC lines and an
//! owner-approved override only when it names the release being tagged (`--tag`), and
//! release.yml, rehearsals included, passes that tag. They drive the script's own `check()` with a registry that
//! calls every listed version young, so nothing touches the network. Skipped, saying so,
//! where no Python 3.11 or later is on PATH.
//!
//! A unit test, not one in `tests/`, for the reason given in `release_workflow.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// A Python that has tomllib (3.11+), or None.
fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|p| Command::new(p).args(["-I", "-c", "import tomllib"]).output().is_ok_and(|o| o.status.success()))
}

fn scratch(name: &str, text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("launcher-crate-ages-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(name);
    std::fs::write(&file, text).unwrap();
    file
}

/// Loads the script, locks every listed version as young, and prints the ones `check()`
/// lets through, sorted.
const HONOURED: &str = r#"
import sys, datetime as dt, importlib.util
spec = importlib.util.spec_from_file_location("check_crate_ages", sys.argv[1])
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
exceptions, errors = m.read_exceptions(sys.argv[2])
assert not errors, errors
release = sys.argv[3] == "release"
tag = None if sys.argv[4] == "-" else sys.argv[4]
now = dt.datetime(2026, 11, 1, tzinfo=dt.timezone.utc)
class Young:
    def published(self, name, version, cutoff):
        return now, False
    def index(self, name):
        return {}
pkgs = {(n, v, m.CRATES_IO) for n, v in exceptions}
bad, _, _ = m.check(pkgs, Young(), now=now, exceptions=exceptions, release=release, tag=tag, out=lambda line: None)
for n, v in sorted(exceptions):
    if f"{n} {v}" not in bad:
        print(n, v)
"#;

fn honoured(py: &str, exceptions: &Path, release: bool, tag: Option<&str>) -> Vec<String> {
    // -B: loading the script as a module must not leave a __pycache__ in the repository.
    let out = Command::new(py)
        .arg("-I")
        .arg("-B")
        .arg("-c")
        .arg(HONOURED)
        .arg(root().join("scripts/check-crate-ages.py"))
        .arg(exceptions)
        .arg(if release { "release" } else { "main" })
        .arg(tag.unwrap_or("-"))
        .output()
        .expect("python runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect()
}

const BASE: &str = "# header\n\nrustls 0.23.46   # RUSTSEC-2026-0346 for rustls\nparley 0.7.0     # ages-out 2026-10-23: cannot be pinned back\n";

#[test]
fn an_owner_approved_override_holds_for_its_named_release_only() {
    let Some(py) = python() else {
        eprintln!("skipped: no Python 3.11 or later on PATH");
        return;
    };
    let f = scratch("override.txt", &format!("{BASE}foo 1.2.3   # owner-approved override, the owner, 2026-10-27, release v0.2.2: \"Yes\"\n"));
    // Main honours every line.
    assert_eq!(honoured(py, &f, false, None), ["foo 1.2.3", "parley 0.7.0", "rustls 0.23.46"]);
    // A release honours the override only when it is the release named; never the age-out.
    assert_eq!(honoured(py, &f, true, Some("v0.2.2")), ["foo 1.2.3", "rustls 0.23.46"]);
    for other in [Some("v0.2.3"), Some("v1.0.0"), Some(""), None] {
        assert_eq!(honoured(py, &f, true, other), ["rustls 0.23.46"], "{other:?}");
    }
}

#[test]
fn an_override_for_a_prerelease_is_not_the_release() {
    let Some(py) = python() else {
        eprintln!("skipped: no Python 3.11 or later on PATH");
        return;
    };
    let f = scratch("prerelease.txt", &format!("{BASE}foo 1.2.3   # owner-approved override, the owner, 2026-10-27, release v0.2.2-rc1\n"));
    assert_eq!(honoured(py, &f, true, Some("v0.2.2")), ["rustls 0.23.46"]);
    assert_eq!(honoured(py, &f, true, Some("v0.2.2-rc1")), ["foo 1.2.3", "rustls 0.23.46"]);
}

#[test]
fn the_committed_exceptions_parse() {
    let Some(py) = python() else {
        eprintln!("skipped: no Python 3.11 or later on PATH");
        return;
    };
    let f = root().join("scripts/crate-age-exceptions.txt");
    honoured(py, &f, false, None);
    honoured(py, &f, true, None);
}

#[test]
fn the_git_allowlist_names_only_the_locked_method_libs_commit() {
    let list = std::fs::read_to_string(root().join("scripts/crate-age-git-allow.txt")).unwrap();
    let lines: Vec<&str> = list.lines().filter_map(|l| l.split('#').next()).map(str::trim).filter(|l| !l.is_empty()).collect();
    let [line] = lines[..] else { panic!("one commit expected: {lines:?}") };
    let (url, commit) = line.split_once(' ').expect("URL COMMIT");
    assert_eq!(url, "https://github.com/method-production-suite/method-libs");
    let lock = std::fs::read_to_string(root().join("Cargo.lock")).unwrap();
    assert!(lock.contains(&format!("git+{url}?rev={commit}#{commit}")), "Cargo.lock does not pin {commit}");
}

/// The lines of a workflow that run the script.
fn runs(workflow: &str) -> Vec<String> {
    let text = std::fs::read_to_string(root().join(".github/workflows").join(workflow)).unwrap();
    text.lines()
        .map(str::trim)
        .filter(|l| l.contains("python") && l.contains("check-crate-ages.py") && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

#[test]
fn every_release_and_rehearsal_runs_the_strict_check_with_its_tag() {
    assert_eq!(runs("release.yml"), ["run: python3 -I scripts/check-crate-ages.py --release --tag \"$TAG\""]);
    let wf = std::fs::read_to_string(root().join(".github/workflows/release.yml")).unwrap();
    assert!(wf.contains("TAG: ${{ steps.tag.outputs.tag }}"), "or no override can hold");
}

#[test]
fn ci_checks_the_copy_against_method_libs_and_runs_it_isolated() {
    let ci = runs("ci.yml");
    assert_eq!(ci.len(), 2, "{ci:?}");
    assert!(ci.iter().all(|l| l.starts_with("python3 -I scripts/")), "{ci:?}");
    let wf = std::fs::read_to_string(root().join(".github/workflows/ci.yml")).unwrap();
    let compared = wf.find("| cmp - scripts/check-crate-ages.py").expect("the copy is compared");
    assert!(compared < wf.find("python3 -I scripts/check-crate-ages.py").unwrap(), "compared before it runs");
}
