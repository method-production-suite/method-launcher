#!/usr/bin/env python3
"""The launcher's own update on Windows and Linux, for real: install an older launcher the way
a person would, serve a newer one from this computer, update, and look at what is installed.
Then everything that must be refused, with the old launcher still there and still starting.

Run on a throwaway machine only (.github/workflows/update-rehearsal.yml): it installs and
removes Method Launcher. Both launchers are rehearsal builds, which take updates from this
script's server, signed with a throwaway key; a release build never does.

    python3 scripts/update-rehearsal.py --set-version 90.0.0
    python3 scripts/update-rehearsal.py --old DIR --new DIR --key DIR --other-key DIR --xtask FILE

The first sets the workspace's version, for building; --old and --new hold the packages of
versions OLD and NEW.
"""

import argparse
import hashlib
import http.server
import os
import pathlib
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

OLD, NEW = "90.0.0", "90.1.0"
PORT = 8123
REPO = "/method-production-suite/method-launcher"
WINDOWS = sys.platform == "win32"
SETUP = "Method-Launcher-windows-x64-setup.exe"
EXE = "method-launcher-app.exe" if WINDOWS else "method-launcher-app"


class Site:
    """GitHub's releases, as far as the launcher looks."""

    def __init__(self):
        self.tag, self.files, self.slow = None, {}, False
        site = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path == f"{REPO}/releases/latest" and site.tag:
                    self.send_response(302)
                    self.send_header("Location", f"http://127.0.0.1:{PORT}{REPO}/releases/tag/{site.tag}")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                body = site.files.get(self.path)
                if body is None:
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                try:
                    if site.slow and len(body) > 1 << 20:
                        for start in range(0, len(body), 1 << 16):
                            self.wfile.write(body[start:start + (1 << 16)])
                            time.sleep(0.5)
                    else:
                        self.wfile.write(body)
                except OSError:
                    pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()


class Rehearsal:
    def __init__(self, args):
        self.args, self.site = args, Site()
        self.work = pathlib.Path(tempfile.mkdtemp(prefix="launcher-rehearsal-"))
        self.failures = []

    # -- the release being served

    def release(self, name, *, tag=f"v{NEW}", lists=NEW, body=None, listed=None, key="key", sums=True, signature=True):
        """Serves one release: the file `name`, its list and the list's signature."""
        body = body if body is not None else (self.args.new / name).read_bytes()
        listed = listed if listed is not None else body
        text = (f"{hashlib.sha256(listed).hexdigest()}  {name}\n"
                f"{'0' * 64}  Method-Launcher_{lists}_universal.app.tar.gz\n")
        path = self.work / "SHA256SUMS"
        path.write_bytes(text.encode())
        subprocess.run([self.args.xtask, "rehearsal-sign", "--file", path, "--key-dir", getattr(self.args, key)], check=True)
        base = f"{REPO}/releases/download/{tag}/"
        self.site.tag, self.site.slow, self.site.files = tag, False, {base + name: body}
        if sums:
            self.site.files[base + "SHA256SUMS"] = text.encode()
        if signature:
            self.site.files[base + "SHA256SUMS.minisig"] = pathlib.Path(f"{path}.minisig").read_bytes()

    # -- running the launcher

    def start(self, program, *words):
        """Starts it with its output in a file: a pipe would stay open with whatever it starts."""
        self.starts = self.work / "starts.txt"
        self.starts.unlink(missing_ok=True)
        self.out = self.work / "out.txt"
        env = dict(os.environ, METHOD_LAUNCHER_REHEARSAL_STARTS=str(self.starts))
        with open(self.out, "wb") as out:
            return subprocess.Popen([program, *words], stdout=out, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, env=env)

    def update(self, program):
        code = self.start(program, "--rehearse-update").wait(timeout=300)
        return code, self.out.read_text(errors="replace").strip()

    def reopened(self, line, seconds=180):
        """Waits for a launcher to start saying `line`."""
        for _ in range(seconds * 2):
            if self.starts.exists() and line in [each.strip() for each in self.starts.read_text().splitlines()]:
                return True
            time.sleep(0.5)
        print("  starts:", self.starts.read_text() if self.starts.exists() else "none")
        self.tell()
        return False

    @staticmethod
    def tell():
        """What a Windows machine says about the launcher, when something went wrong."""
        if not WINDOWS:
            return
        for note in pathlib.Path(os.environ["LOCALAPPDATA"], "com.methodlauncher.desktop").rglob("ended.txt"):
            print(f"  {note}: {note.read_text()}")
        key = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{A03F8A0C-C2A9-4F7D-8A3A-85521D927141}_is1"
        for root in ("HKCU", "HKLM"):
            print(subprocess.run(["reg", "query", rf"{root}\{key}"], capture_output=True, text=True).stdout)
        for folder in (os.environ["ProgramFiles"], os.path.join(os.environ["LOCALAPPDATA"], "Programs")):
            here = pathlib.Path(folder, "Method Launcher")
            print(f"  {here}: {[p.name for p in here.iterdir()] if here.exists() else 'none'}")

    @staticmethod
    def says(program):
        done = subprocess.run([program, "--version"], capture_output=True, text=True, timeout=60)
        words = done.stdout.split()
        return words[1] if done.returncode == 0 and len(words) > 1 else f"nothing ({done.returncode})"

    @staticmethod
    def stop_all():
        if WINDOWS:
            # With what each started: a message that its window can't open.
            for name in (EXE, "method-launcher-update.exe"):
                subprocess.run(["taskkill", "/F", "/T", "/IM", name], capture_output=True)
        else:
            subprocess.run(["pkill", "-x", EXE[:15]], capture_output=True)
        time.sleep(1)

    @staticmethod
    def running():
        if WINDOWS:
            listed = subprocess.run(["tasklist", "/FI", f"IMAGENAME eq {EXE}", "/NH"], capture_output=True, text=True)
            return EXE in listed.stdout
        return subprocess.run(["pgrep", "-x", EXE[:15]], capture_output=True).returncode == 0

    def check(self, what, ok, detail=""):
        print(f"{'ok  ' if ok else 'FAIL'} {what}{'' if ok else f': {detail}'}", flush=True)
        if not ok:
            self.failures.append(what)

    # -- the cases

    def refused(self, kind, why, expect):
        """The update must not happen, and the old launcher must still be there."""
        code, said = self.update(kind.program)
        ok = code == 1 and "refused:" in said and expect in said
        now = kind.version()
        self.check(f"{kind.name}: {why} is refused, and {OLD} stays", ok and now == OLD, f"{code}, {said!r}, {now}")

    def refusals(self, kind):
        name = kind.file
        self.release(name, signature=False)
        self.refused(kind, "no signature", "no such file")
        self.release(name, sums=False)
        self.refused(kind, "no list", "no such file")
        self.release(name, key="other_key")
        self.refused(kind, "another key's signature", "isn't signed")
        self.release(name, lists=OLD)
        self.refused(kind, "a list that isn't the version's own", "isn't that version's")
        self.release(name, tag="v89.0.0", lists="89.0.0")
        self.refused(kind, "an older version", "idle")
        self.release(name, tag=f"v{OLD}", lists=OLD)
        self.refused(kind, "the same version", "idle")
        self.release(name, tag="v90.1.0-rc.1", lists="90.1.0-rc.1")
        self.refused(kind, "a pre-release", "idle")
        real = (self.args.new / name).read_bytes()
        self.release(name, body=real[:-1] + bytes([real[-1] ^ 1]), listed=real)
        self.refused(kind, "an altered download", "doesn't match")
        # Killed part-way through the download.
        self.release(name)
        self.site.slow = True
        running = self.start(kind.program, "--rehearse-update")
        time.sleep(6)
        alive = running.poll() is None
        running.kill()
        running.wait()
        self.stop_all()
        self.check(f"{kind.name}: killed while downloading, {OLD} stays", alive and kind.version() == OLD, f"{alive}, {kind.version()}")

    def works(self, kind):
        self.release(kind.file)
        code, said = self.update(kind.program)
        self.check(f"{kind.name}: {OLD} starts its update", code == 0 and f"installing {NEW}" in said, f"{code}, {said!r}")
        self.check(f"{kind.name}: {NEW} opens by itself", self.reopened(kind.opens))
        time.sleep(8)
        # GitHub's Windows machines have no OpenGL for the window: there the launcher says so in
        # a message, and stays until it is closed.
        if WINDOWS:
            titles = subprocess.run(["powershell", "-NoProfile", "-Command", "(Get-Process | Where-Object MainWindowTitle -eq 'Method Launcher').Name"],
                                    capture_output=True, text=True).stdout.split()
            self.check(f"{kind.name}: {NEW} shows its window, or why it can't ({', '.join(titles)})", self.running() and bool(titles), titles)
        else:
            self.check(f"{kind.name}: {NEW} is still open 8 seconds later", self.running())
        self.check(f"{kind.name}: {NEW} is installed", kind.version() == NEW, kind.version())
        self.stop_all()
        code, said = self.update(kind.program)
        self.check(f"{kind.name}: {NEW} then has nothing to do", code == 1 and "idle" in said, f"{code}, {said!r}")

    def run(self, kind):
        print(f"== {kind.name}", flush=True)
        self.forget()
        kind.install(self.args.old)
        self.check(f"{kind.name}: {OLD} is installed", kind.version() == OLD, kind.version())
        self.refusals(kind)
        for extra in kind.extra:
            extra(self, kind)
        self.forget()
        self.works(kind)
        kind.remove()

    @staticmethod
    def forget():
        """What a launcher remembers, between kinds."""
        roots = ([os.environ["APPDATA"], os.environ["LOCALAPPDATA"]] if WINDOWS
                 else [os.path.expanduser("~/.local/share"), os.path.expanduser("~/.cache")])
        for root in roots:
            shutil.rmtree(pathlib.Path(root) / "com.methodlauncher.desktop", ignore_errors=True)


class AppImage:
    name = "AppImage"
    file = f"Method-Launcher-linux-{platform.machine()}.AppImage"
    opens = NEW
    extra = []

    def __init__(self):
        self.program = pathlib.Path.home() / "My Apps" / "Method Launcher.AppImage"

    def install(self, source):
        self.program.parent.mkdir(exist_ok=True)
        shutil.copy(source / self.file, self.program)
        self.program.chmod(0o755)

    def version(self):
        left = [p.name for p in self.program.parent.iterdir() if p != self.program]
        return Rehearsal.says(self.program) if not left else f"leftovers {left}"

    def remove(self):
        shutil.rmtree(self.program.parent)


def without_the_password(rehearsal, kind):
    # Nobody is here to give one: as if the box was dismissed.
    rehearsal.release(kind.file)
    rehearsal.refused(kind, "an update without the password", "Not updated")
    # From here on it is given. (A throwaway machine: every request is answered yes.)
    rule = "polkit.addRule(function(action, subject) { return polkit.Result.YES; });\n"
    subprocess.run(["sudo", "tee", Deb.RULE], input=rule, text=True, check=True, stdout=subprocess.DEVNULL)
    subprocess.run(["sudo", "systemctl", "restart", "polkit"], check=True)
    rehearsal.release(kind.file, body=b"not a package")
    rehearsal.refused(kind, "a file that isn't a package", "didn't install")
    rehearsal.forget()


class Deb:
    name = "deb"
    file = f"Method-Launcher-linux-{'arm64' if platform.machine() == 'aarch64' else 'amd64'}.deb"
    opens = NEW
    program = pathlib.Path("/usr/bin/method-launcher-app")
    extra = [without_the_password]
    RULE = pathlib.Path("/etc/polkit-1/rules.d/49-launcher-rehearsal.rules")

    def install(self, source):
        # apt reads the file as its own user.
        package = shutil.copy(source / self.file, "/tmp/launcher-rehearsal.deb")
        subprocess.run(["sudo", "apt-get", "install", "-y", package], check=True, stdout=subprocess.DEVNULL)

    def version(self):
        package = subprocess.run(["dpkg-query", "-W", "-f", "${Version}", "method-launcher"], capture_output=True, text=True).stdout
        said = Rehearsal.says(self.program)
        return said if said == package else f"{said}, but the package is {package}"

    def remove(self):
        subprocess.run(["sudo", "rm", "-f", self.RULE], check=True)
        subprocess.run(["sudo", "apt-get", "remove", "-y", "method-launcher"], check=True, stdout=subprocess.DEVNULL)


def another_open(rehearsal, kind):
    other = subprocess.Popen([kind.program, "--rehearse-open"])
    rehearsal.release(kind.file)
    rehearsal.update(kind.program)
    kind.ends(rehearsal, "another launcher is open", "open")
    other.kill()


def setup_fails(rehearsal, kind):
    # A signed, listed program that isn't a setup: it doesn't know the words and ends with 1.
    broken = pathlib.Path(os.environ["SystemRoot"], "System32", "whoami.exe").read_bytes()
    rehearsal.release(kind.file, body=broken)
    rehearsal.update(kind.program)
    kind.ends(rehearsal, "the setup fails", "failed")
    rehearsal.forget()


def changed_after(rehearsal, kind):
    folder = rehearsal.work / "helper"
    folder.mkdir()
    shutil.copy(kind.program, folder / "method-launcher-update.exe")
    real = (rehearsal.args.new / SETUP).read_bytes()
    (folder / SETUP).write_bytes(real + b"x")
    rehearsal.start(folder / "method-launcher-update.exe", "--finish-update", hashlib.sha256(real).hexdigest(), NEW, "person", kind.program)
    kind.ends(rehearsal, "the setup was changed after it was checked", "changed")


def setup_killed(rehearsal, kind):
    rehearsal.release(kind.file)
    rehearsal.update(kind.program)
    # As soon as it is seen, with everything it started.
    killed = False
    for _ in range(1200):
        if subprocess.run(["taskkill", "/F", "/T", "/IM", SETUP], capture_output=True).returncode == 0:
            killed = True
            break
        time.sleep(0.05)
    for _ in range(120):
        if rehearsal.starts.exists() and "--after-update" in rehearsal.starts.read_text():
            break
        time.sleep(0.5)
    rehearsal.stop_all()
    now = kind.version()
    rehearsal.check(f"{kind.name}: the setup is killed, and a whole launcher is left ({now})", killed and now in (OLD, NEW), f"{killed}, {now}")
    kind.remove()
    kind.install(rehearsal.args.old)


class Setup:
    file = SETUP
    opens = f"{NEW} --after-update done"

    def __init__(self, everyone):
        self.name = "Windows, for everyone" if everyone else "Windows, for one person"
        root = os.environ["ProgramFiles"] if everyone else os.path.join(os.environ["LOCALAPPDATA"], "Programs")
        self.program = pathlib.Path(root) / "Method Launcher" / EXE
        self.mode = "/ALLUSERS" if everyone else "/CURRENTUSER"
        self.extra = [] if everyone else [another_open, setup_fails, changed_after, setup_killed]

    def install(self, source):
        subprocess.run([source / SETUP, "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", self.mode], check=True, timeout=300)

    def version(self):
        return Rehearsal.says(self.program)

    def ends(self, rehearsal, why, how):
        ok = rehearsal.reopened(f"{OLD} --after-update {how}")
        time.sleep(2)
        rehearsal.stop_all()
        rehearsal.check(f"{self.name}: {why}, and {OLD} opens again and says so", ok and self.version() == OLD, f"{ok}, {self.version()}")

    def remove(self):
        subprocess.run([self.program.with_name("unins000.exe"), "/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"], timeout=300)
        # It goes on working after this returns, its own file last.
        for _ in range(120):
            if not self.program.parent.exists() or not list(self.program.parent.iterdir()):
                break
            time.sleep(0.5)
        time.sleep(5)


def set_version(version):
    """The workspace's version, in its manifest and its own crates' lines of the lock."""
    root = pathlib.Path(__file__).resolve().parent.parent
    manifest, lock = root / "Cargo.toml", root / "Cargo.lock"
    text = manifest.read_text(encoding="utf-8")
    old = re.search(r'\[workspace\.package\]\nversion = "([^"]+)"', text).group(1)
    manifest.write_text(text.replace(f'[workspace.package]\nversion = "{old}"', f'[workspace.package]\nversion = "{version}"'), encoding="utf-8", newline="\n")
    ours = r'(name = "(?:launcher-[a-z]+|method-launcher|xtask)"\nversion = ")' + re.escape(old) + '"'
    lock.write_text(re.sub(ours, rf'\g<1>{version}"', lock.read_text(encoding="utf-8")), encoding="utf-8", newline="\n")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--set-version", metavar="X.Y.Z")
    for name in ("old", "new", "key", "other-key", "xtask"):
        ap.add_argument(f"--{name}", type=lambda p: pathlib.Path(p).resolve())
    args = ap.parse_args()
    if os.environ.get("GITHUB_ACTIONS") != "true":
        sys.exit("This installs and removes Method Launcher: it runs on GitHub's machines only.")
    if args.set_version:
        set_version(args.set_version)
        return 0
    rehearsal = Rehearsal(args)
    for kind in [Setup(False), Setup(True)] if WINDOWS else [AppImage(), Deb()]:
        try:
            rehearsal.run(kind)
        except Exception as e:  # the next kind still runs
            rehearsal.check(f"{kind.name}: ran to the end", False, repr(e))
            rehearsal.stop_all()
    if rehearsal.failures:
        print(f"\n{len(rehearsal.failures)} failed")
        return 1
    print("\nEverything passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
