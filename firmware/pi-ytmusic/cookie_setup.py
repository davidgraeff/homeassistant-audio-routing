#!/usr/bin/env python3
"""Give the YouTube Music add-on a working YouTube login, from this workstation.

    ./cookie_setup.py                 # do whatever is missing, ask only when it must
    ./cookie_setup.py --replace       # replace a login that still works (other account)

Each run checks every step again, so it is safe to rerun at any point and it
continues where the last run stopped. When a step needs you, it prints it as
">>> Next step: ..." and waits for it.

  1. yt-dlp: a current yt-dlp (with the yt-dlp-ejs solver scripts) in
     ~/.local/share/ytdlp-venv, created or upgraded from PyPI as needed. A
     distro yt-dlp is months old, and with a signed-in jar YouTube then answers
     "The page needs to be reloaded".
  2. The add-on: if its jar already holds a login that still works, there is
     nothing to do. That is also the only case where pushing would hurt: the
     add-on's jar rotates, and an export from the browser would roll it back.
  3. Firefox profile "ytm", created if missing. It exists only for this login:
     after the export it is never opened again, so the session in it cannot
     rotate against the add-on's copy (see push_cookies.py's header).
  4. Sign-in: if the profile has no login, or its login no longer works, the
     script opens Firefox with that profile at music.youtube.com and waits until
     you have signed in and closed the window. It never sees your password.
  5. Export, check and push: the cookies are exported with the profile closed,
     checked locally, installed in the add-on and resolved there once.

Run it again whenever songs that are not cached stop resolving. It opens the
profile only when the add-on's login has really stopped working.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import sqlite3
import subprocess
import sys
import time
import urllib.request

import push_cookies as pc
from cookie_jar import APISID_FAMILY, SID_FAMILY, analyse, filter_google, parse_jar, write_jar

#: The yt-dlp this tool installs and uses, kept outside the repo.
VENV = pathlib.Path("~/.local/share/ytdlp-venv").expanduser()
YTDLP = VENV / "bin" / "yt-dlp"
PYPI_JSON = "https://pypi.org/pypi/yt-dlp/json"
#: The dedicated Firefox profile and the page it is opened on.
PROFILE = "ytm"
YTM_URL = "https://music.youtube.com/"
#: How long Firefox may take to show its window after launching.
LAUNCH_TIMEOUT_S = 90
INSTALLED_BY = "firmware/pi-ytmusic/cookie_setup.py"


def step(n: int, text: str) -> None:
    print(f"\n[{n}] {text}")


def next_step(text: str) -> None:
    print(f"\n>>> Next step: {text}\n")


# --- 1. yt-dlp ---------------------------------------------------------------


def version_key(version: str | None) -> tuple[int, ...] | None:
    """yt-dlp's version as numbers, so PyPI's "2026.1.5" equals "2026.01.05"."""
    try:
        return tuple(int(x) for x in (version or "").strip().split("."))
    except ValueError:
        return None


def installed_version() -> str | None:
    if not YTDLP.exists():
        return None
    r = subprocess.run([str(YTDLP), "--version"], capture_output=True, text=True)
    return r.stdout.strip() if r.returncode == 0 else None


def latest_version() -> str | None:
    """The newest yt-dlp on PyPI, or None when PyPI cannot be reached."""
    try:
        with urllib.request.urlopen(PYPI_JSON, timeout=15) as resp:
            return json.load(resp)["info"]["version"]
    except (OSError, ValueError, KeyError):
        return None


def ensure_ytdlp() -> None:
    have, latest = installed_version(), latest_version()
    current = latest is None or (
        version_key(have) is not None and version_key(latest) is not None
        and version_key(have) >= version_key(latest))
    if have and current:
        note = "" if latest else " (PyPI not reachable, kept as is)"
        print(f"  yt-dlp {have} in {VENV}{note}")
        return
    if not (VENV / "bin" / "pip").exists():
        print(f"  creating {VENV}")
        subprocess.run([sys.executable, "-m", "venv", str(VENV)], check=True)
    print(f"  installing yt-dlp {latest or '(latest)'} (was {have or 'not installed'})")
    r = subprocess.run([str(VENV / "bin" / "pip"), "install", "-q", "-U", "yt-dlp", "yt-dlp-ejs"])
    if r.returncode != 0 or not installed_version():
        sys.exit("installing yt-dlp failed, see pip's output above")
    print(f"  yt-dlp {installed_version()} in {VENV}")


# --- 2. the add-on -------------------------------------------------------------


def addon_login() -> str:
    """'ok', 'dead' (login cookies Google no longer accepts), 'anonymous' or 'missing'.

    The jar is read into memory only to judge it; nothing of it is printed.
    """
    r = pc.addon_sh(f"cat {pc.ADDON_JAR} 2>/dev/null || true", capture=True)
    if r.returncode != 0:
        sys.exit(f"cannot reach the add-on through {pc.HA_HOST}: {(r.stderr or '').strip()}")
    rows = filter_google(parse_jar(r.stdout or ""))
    if not rows:
        return "missing"
    if not analyse(rows)["ok"]:
        return "anonymous"
    probe = pc.addon_sh(
        f"{pc.ADDON_YTDLP} --js-runtimes {pc.ADDON_JS_RUNTIME} --cookies {pc.ADDON_JAR} "
        f"--skip-download --simulate --print '%(title)s' '{pc.PROBE_URL}'",
        capture=True)
    if any(m in (probe.stderr or "") for m in pc.SESSION_DEAD_MARKERS):
        return "dead"
    return "ok" if probe.returncode == 0 else "dead"


# --- 3./4. the Firefox profile -------------------------------------------------


def profile_dir() -> str | None:
    for name, path, _ in pc.firefox_profiles():
        if name == PROFILE:
            return path
    return None


def ensure_profile() -> str:
    path = profile_dir()
    if path:
        print(f"  profile {PROFILE!r}: {path}")
        return path
    print(f"  creating the Firefox profile {PROFILE!r}")
    subprocess.run(["firefox", "-CreateProfile", PROFILE],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    path = profile_dir()
    if not path:
        sys.exit(f"`firefox -CreateProfile {PROFILE}` did not register a profile")
    print(f"  profile {PROFILE!r}: {path}")
    return path


def lock_pid(lock_target: str) -> int | None:
    """The PID in Firefox's lock symlink, which points at "<host>:+<pid>"."""
    _, _, pid = lock_target.rpartition("+")
    return int(pid) if pid.isdigit() else None


def process_alive(pid: int) -> bool:
    """Whether `pid` runs. A zombie (state Z) has exited and only waits to be
    reaped, which is what a Firefox this script launched looks like once closed."""
    try:
        with open(f"/proc/{pid}/stat") as f:
            stat = f.read()
    except OSError:
        return False
    return stat.rpartition(")")[2].split()[:1] != ["Z"]


def profile_running(path: str) -> bool:
    """Whether a Firefox has this profile open. Firefox puts a `lock` symlink in
    the profile while it runs and does not always remove it on exit, so the PID
    it names decides."""
    lock = os.path.join(path, "lock")
    if not os.path.lexists(lock):
        return False
    try:
        pid = lock_pid(os.readlink(lock))
    except OSError:
        return True
    return pid is None or process_alive(pid)


def wait_until_closed(path: str, *, started: subprocess.Popen | None) -> None:
    """Wait until the profile is closed. `started` is the Firefox this script
    launched; polling it reaps it, so it does not linger as a zombie."""
    if started:
        deadline = time.monotonic() + LAUNCH_TIMEOUT_S
        while not profile_running(path):
            if time.monotonic() > deadline:
                sys.exit("Firefox did not open the profile; start it with "
                         f"`firefox --new-instance -P {PROFILE} {YTM_URL}` and rerun")
            time.sleep(1)
    print("  waiting for that Firefox window to close (Ctrl-C to stop; a rerun continues here)")
    while profile_running(path):
        if started:
            started.poll()
        time.sleep(2)
    if started:
        started.poll()
    print("  closed")


def sign_in(path: str) -> None:
    started = None
    if not profile_running(path):
        started = subprocess.Popen(["firefox", "--new-instance", "-P", PROFILE, YTM_URL],
                                   stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL, start_new_session=True)
    next_step(
        f"Sign in to YouTube Music in the Firefox window of profile {PROFILE!r} "
        f"({'just opened' if started else 'already open'}). Once the page shows your "
        "account, close that window. Don't sign out.")
    wait_until_closed(path, started=started)


def profile_has_login(path: str) -> bool:
    """Whether the profile's cookie store holds both halves of a login. Names only."""
    if not os.path.isfile(os.path.join(path, "cookies.sqlite")):
        return False  # a profile Firefox has never opened
    snapshot = pc.firefox_snapshot(f"firefox:{path}")
    if snapshot is None:
        return False
    try:
        con = sqlite3.connect(os.path.join(snapshot[1], "cookies.sqlite"))
        try:
            names = {n for (n,) in con.execute(
                "SELECT name FROM moz_cookies WHERE host LIKE '%youtube.com' OR host LIKE '%google.com'")}
        finally:
            con.close()
    finally:
        shutil.rmtree(snapshot[1], ignore_errors=True)
    return bool(names & set(SID_FAMILY)) and bool(names & set(APISID_FAMILY))


# --- 5. export -----------------------------------------------------------------


def export(path: str) -> list[list[str]] | None:
    """The profile's Google/YouTube cookies, or None when its login does not work."""
    try:
        raw = pc.extract_from_browser(f"firefox:{PROFILE}")
    except pc.DeadSession:
        print("  Google no longer accepts the login in this profile")
        return None
    rows = filter_google(parse_jar(raw))
    return rows if rows and pc.inspect(rows) else None


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--replace", action="store_true",
                    help="Replace the add-on's login even though it still works.")
    ap.add_argument("--ha-host", default=pc.DEFAULT_HA_HOST,
                    help=f"SSH target for the Home Assistant host (default {pc.DEFAULT_HA_HOST}).")
    args = ap.parse_args()
    pc.HA_HOST = args.ha_host
    pc.YTDLP = str(YTDLP)
    pc.REMOTE_COMPONENTS = None  # the venv has yt-dlp-ejs

    step(1, "yt-dlp")
    ensure_ytdlp()

    step(2, "the add-on's YouTube login")
    state = addon_login()
    print({"ok": "  works",
           "dead": "  has login cookies, but Google no longer accepts them",
           "anonymous": "  has cookies, but no login",
           "missing": "  has no cookies"}[state])
    if state == "ok" and not args.replace:
        print("\nNothing to do: the add-on's login works. (--replace swaps it anyway.)")
        return

    step(3, f"Firefox profile {PROFILE!r}")
    path = ensure_profile()

    step(4, "sign-in")
    rows = None
    for attempt in range(3):
        if profile_running(path):
            next_step(f"Close the Firefox window of profile {PROFILE!r}. Don't sign out.")
            wait_until_closed(path, started=None)
        if profile_has_login(path):
            step(5, "export and check")
            rows = export(path)
            if rows:
                break
        else:
            print("  the profile is not signed in")
        if attempt < 2:
            sign_in(path)
    if not rows:
        sys.exit("\nStill no working login in the profile. Rerun to try again.")

    pc.addon_push(write_jar(rows, installed_by=INSTALLED_BY), force=True)
    if addon_login() != "ok":
        sys.exit("\nThe cookies are installed, but the add-on's check failed; see above.")
    print(
        f"\nDone: the add-on's YouTube login works.\n"
        f"Don't open the Firefox profile {PROFILE!r} again: using that session there\n"
        "would rotate it against the add-on's copy. Rerun this script when songs that\n"
        "are not cached stop resolving.")


if __name__ == "__main__":
    main()
