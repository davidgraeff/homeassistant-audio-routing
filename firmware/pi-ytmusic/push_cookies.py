#!/usr/bin/env python3
"""Provision the receiver's YouTube cookie jar from this workstation.

Runs on the **desktop** (where a browser and a logged-in session exist), not on
the Pi. It extracts cookies, keeps only the Google/YouTube ones, tells you what
you are about to ship and when it expires, then installs it on the Pi as the
receiver's jar and proves it actually resolves a video there.

    ./push_cookies.py --from-browser firefox:ytm            # extract + push
    ./push_cookies.py --file ~/cookies.txt                  # push an existing jar
    ./push_cookies.py --file ~/cookies.txt --inspect        # look, don't push
    ./push_cookies.py --check                               # liveness only, on the Pi
    ./push_cookies.py --from-browser firefox --addon        # target the HA add-on
    ./push_cookies.py --addon --check                       # liveness only, in the add-on

For the add-on, ./cookie_setup.py wraps all of this into one guided run.

WHY THIS IS "PROVISION", NOT "SYNC"
-----------------------------------
`yt-dlp --cookies FILE` *reads from and dumps the jar back into* FILE. The copy on
the Pi is therefore a **live, rotating credential**, not a static file:

  - It must stay writable by the receiver service, or refreshed cookies are lost.
  - Re-pushing an older export **over** a rotated jar rolls it back, and can
    invalidate the session. So this tool refuses to overwrite a jar that is newer
    than what you are pushing unless you pass --force.
  - Above all: if the same login session stays live in your everyday browser
    *and* on the Pi, the two rotate against each other and Google invalidates
    both. Export from a **dedicated or private browser session**, then close it
    **without logging out** and never use that session again. This is yt-dlp's own
    documented advice and it is the difference between "works for months" and
    "breaks by tomorrow".

The cookies grant full access to the Google account they came from. They are
installed mode 0600 and this tool never prints cookie *values*.
"""

from __future__ import annotations

import argparse
import datetime as dt
import os
import pathlib
import shlex
import shutil
import sqlite3
import subprocess
import sys
import tempfile

#: Default Pi target (user@host), matching the rest of this role.
DEFAULT_TARGET = "david@turnerstr-bluetooth.local"
#: Local yt-dlp used for extraction; overridable with --ytdlp.
YTDLP = "yt-dlp"
#: `--remote-components` value used by default, so a yt-dlp *without* the
#: yt-dlp-ejs package can still fetch the JS challenge-solver script it needs.
#:
#: **`ejs:github`, not `ejs:npm`.** Both are accepted values of the option, but for
#: the challenge solver yt-dlp only downloads from GitHub — with `ejs:npm` it logs
#: "Remote component challenge solver script (node) was skipped ... enable the
#: download with --remote-components ejs:github (recommended)" and then finds no
#: formats. Verified on this workstation: `ejs:npm` fails, `ejs:github` resolves.
#: See https://github.com/yt-dlp/yt-dlp/wiki/EJS
DEFAULT_REMOTE_COMPONENTS = "ejs:github"
REMOTE_COMPONENTS = DEFAULT_REMOTE_COMPONENTS
#: Where the receiver expects its jar (must match YTCR_COOKIES in the unit that
#: setup_pi_ytmusic.py writes).
REMOTE_JAR = ".local/state/pi-ytmusic-receiver/cookies.txt"

#: --- add-on target -------------------------------------------------------
#: The Home Assistant add-on keeps its jar in the add-on's persistent /data.
#: That directory is NOT reachable over the HA SSH add-on (which only mounts
#: /addons, /config, /share, /ssl, /backup), so the jar goes in through Docker
#: instead — the socket IS available there. Add-on containers are named
#: `app_<slug>` on this Supervisor version (checked with `docker ps`).
DEFAULT_HA_HOST = "root@homeassistant.local"
#: SSH target for the HA host; set from --ha-host in main().
HA_HOST = DEFAULT_HA_HOST
ADDON_CONTAINER = "app_local_ytmusic_receiver"
ADDON_JAR = "/data/cookies.txt"
ADDON_YTDLP = "/opt/ytdlp/bin/yt-dlp"
#: node, not quickjs: the add-on image has node 22, which yt-dlp accepts.
ADDON_JS_RUNTIME = "node"
#: The Pi's yt-dlp (the venv one setup_pi_ytmusic.py installs — deliberately not
#: the stale apt package).
REMOTE_YTDLP = ".local/share/pi-ytmusic-venv/bin/yt-dlp"
#: Only for printing a copy-pasteable diagnostic command.
REMOTE_TARGET_HINT = DEFAULT_TARGET

#: Reading a jar — which domains are kept, which cookie families carry the login,
#: how an expiry reads, and the verdict itself — lives in the receiver app, because
#: the add-on's web UI judges an *uploaded* jar with the same vocabulary. A jar the
#: UI accepts and this tool refuses would be a bug nobody could explain from either
#: end. Everything below is transport and presentation.
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent / "receiver"))
from cookie_jar import (  # noqa: E402
    DEFAULT_PROBE_URL,
    JS_CHALLENGE_MARKERS,
    PROBE_DEAD_MARKERS,
    SESSION_DEAD_MARKERS,
    analyse,
    filter_google,
    parse_jar,
    write_jar,
)

#: Named in the installed jar's header comment, so the copy on the far end says
#: where it came from.
INSTALLED_BY = "firmware/pi-ytmusic/push_cookies.py"

#: The probe video and the markers for reading a failed probe are shared with the
#: receiver's web UI (cookie_jar.py), which runs the same check with the add-on's
#: own yt-dlp. `--probe-url` overrides this one per run.
PROBE_URL = DEFAULT_PROBE_URL

#: JS runtimes for YouTube's `n` signature challenge — **different on each side**,
#: which is not a quirk but the actual constraint:
#:
#:   - Workstation: `node`. A normal desktop has a recent enough one (verified with
#:     node 22).
#:   - Pi (armv7l): `quickjs`. `deno`/`bun` have no 32-bit ARM builds, and Raspbian
#:     trixie's node 20 is reported `(unsupported)` by yt-dlp's provider. Debian's
#:     `quickjs` package works — verified with cookies on the hardware.
#:
#: yt-dlp enables only `deno` by default, so both sides must be passed explicitly or
#: authenticated requests find NO formats at all.
LOCAL_JS_RUNTIME = "node"
REMOTE_JS_RUNTIME = "quickjs"

def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    print("  $", " ".join(cmd))
    return subprocess.run(cmd, text=True, **kw)


def list_firefox_profiles() -> list[str]:
    """Profile names registered in profiles.ini, with the default marked.

    Only used to make a signed-out export actionable: the most common cause is
    naming a profile directory that exists on disk but is not the one the browser
    actually uses.
    """
    return [
        f"{name}{' (default)' if default else ''}"
        for name, _path, default in firefox_profiles()
    ]


#: Where Firefox keeps profiles.ini: the classic location, the snap (Ubuntu's
#: default Firefox), the flatpak, and the XDG location newer builds use.
FIREFOX_ROOTS = (
    "~/.mozilla/firefox",
    "~/snap/firefox/common/.mozilla/firefox",
    "~/.var/app/org.mozilla.firefox/.mozilla/firefox",
    "~/.config/mozilla/firefox",
)


def firefox_profiles() -> list[tuple[str, str, bool]]:
    """(name, absolute directory, is_default) for every profile in every
    profiles.ini found under FIREFOX_ROOTS."""
    import configparser

    out = []
    for root in FIREFOX_ROOTS:
        root = os.path.expanduser(root)
        ini = os.path.join(root, "profiles.ini")
        if not os.path.isfile(ini):
            continue
        cp = configparser.ConfigParser()
        try:
            cp.read(ini)
        except configparser.Error:
            continue
        for section in cp.sections():
            if not section.startswith("Profile"):
                continue
            sec = cp[section]
            name, rel = sec.get("Name"), sec.get("Path")
            if not name or not rel:
                continue
            path = os.path.join(root, rel) if sec.get("IsRelative", "1") == "1" else rel
            out.append((name, path, sec.get("Default") == "1"))
    return out


def firefox_profile_dir(profile: str | None) -> str:
    """The profile directory a `firefox[:PROFILE]` spec names: a path as given,
    else a profile NAME from profiles.ini, else (no profile) the default one."""
    if profile and os.sep in profile:
        path = os.path.expanduser(profile)
        if not os.path.isdir(path):
            sys.exit(f"no Firefox profile directory at {path}")
        return path
    profiles = firefox_profiles()
    if not profiles:
        sys.exit("no Firefox profiles.ini found under " + ", ".join(FIREFOX_ROOTS))
    if profile:
        for name, path, _ in profiles:
            if name == profile:
                return path
        sys.exit(
            f"no Firefox profile named {profile!r}; registered: "
            + ", ".join(n for n, _, _ in profiles)
        )
    for _, path, default in profiles:
        if default:
            return path
    return profiles[0][1]


def firefox_snapshot(spec: str) -> tuple[str, str] | None:
    """For a Firefox spec, a merged private copy of the profile's cookie store.

    Returns (spec for yt-dlp, temp directory to delete), or None for any other
    browser. While Firefox runs, recent cookies (a fresh login among them) sit
    in cookies.sqlite-wal, and yt-dlp copies only cookies.sqlite, so it would
    see a signed-out store. Copying both files and checkpointing the copy
    folds the log in; yt-dlp then reads that copy.
    """
    browser, _, rest = spec.partition(":")
    if browser != "firefox":
        return None
    profile, _, container = rest.partition("::")
    src = firefox_profile_dir(profile or None)
    db = os.path.join(src, "cookies.sqlite")
    if not os.path.isfile(db):
        sys.exit(f"no cookies.sqlite in the Firefox profile {src}")
    tmp = tempfile.mkdtemp(prefix="ytm-ff-")  # 0700
    try:
        # Database first, log second: a log frame copied mid-write fails its
        # checksum and SQLite drops it, which only loses that newest frame.
        shutil.copyfile(db, os.path.join(tmp, "cookies.sqlite"))
        if os.path.isfile(db + "-wal"):
            shutil.copyfile(db + "-wal", os.path.join(tmp, "cookies.sqlite-wal"))
        if container and os.path.isfile(os.path.join(src, "containers.json")):
            shutil.copyfile(os.path.join(src, "containers.json"), os.path.join(tmp, "containers.json"))
        for name in os.listdir(tmp):
            os.chmod(os.path.join(tmp, name), 0o600)
        con = sqlite3.connect(os.path.join(tmp, "cookies.sqlite"))
        try:
            con.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            con.execute("PRAGMA journal_mode=DELETE")
        finally:
            con.close()
    except (OSError, sqlite3.Error) as e:
        shutil.rmtree(tmp, ignore_errors=True)
        sys.exit(f"could not copy the Firefox cookie store from {src}: {e}")
    print(f"  reading a merged copy of {db} (+ -wal)")
    return (f"firefox:{tmp}" + (f"::{container}" if container else ""), tmp)


def inspect(rows: list[list[str]]) -> bool:
    """Report what is in the jar. Returns whether it looks like a signed-in session.

    The verdict is `cookie_jar.analyse()`; everything here is presentation — plus
    the browser-profile hints, which only mean anything on a workstation.

    Never prints cookie values — only names, domains and expiry.
    """
    verdict = analyse(rows)
    print(f"\n  cookies for Google/YouTube: {verdict['count']}")

    if verdict["login"]:
        print("  login cookies:")
        for entry in verdict["login"]:
            print(f"    {entry['name']:<20} expires {entry['expiry']['text']}")
        for entry in verdict["rotating"]:
            print(f"    {entry['name']:<20} expires {entry['expiry']['text']}"
                  f"   <- rotates hourly; not a session lifetime")
    else:
        # Say what IS there rather than listing what is absent: an anonymous jar
        # is a *recognisable* thing, and naming it points straight at the cause.
        print("  login cookies:              NONE")
        print(f"  cookies present:            {', '.join(verdict['names']) if verdict['names'] else '(none)'}")
        print(f"\n  {verdict['summary']}")
        profiles = list_firefox_profiles()
        if profiles:
            print(f"\n  Firefox profiles registered in profiles.ini: {', '.join(profiles)}")
            print("  (A profile *directory* can exist on disk without being")
            print("   listed here — extracting from one of those gets you a stale, and often")
            print("   signed-out, cookie store. Pass the profile NAME, not the directory.)")
        print(
            "\n  Set up a dedicated session and export from that:\n"
            "    firefox -CreateProfile ytm\n"
            "    firefox -no-remote -P ytm      # log in to music.youtube.com, then QUIT\n"
            "    ./push_cookies.py --from-browser firefox:ytm\n"
            "  ...then never open that profile again (see this file's header for why).\n"
            "  A Private Window does NOT work: Firefox keeps private cookies in memory\n"
            "  only, never in cookies.sqlite, so there is nothing for yt-dlp to read."
        )
        return False
    if not verdict["ok"]:
        # Login cookies, but not both halves of the SAPISIDHASH pair: requests would
        # go out unauthenticated despite the jar "having login cookies".
        print(f"\n  {verdict['summary']}")
        return False
    if verdict["expiry"]:
        print(f"\n  Session should last until {verdict['expiry']['text']}")
    print(
        "  ...but treat that as a LOWER BOUND only: Google invalidates server-side at\n"
        "  will, and logging this session out anywhere kills the jar immediately."
    )
    return True


# --- extraction / transport --------------------------------------------------


#: A local yt-dlp older than this gets named as the likely cause of a failure.
STALE_YTDLP_DAYS = 60


def ytdlp_age_days() -> int | None:
    """Days since the release of `YTDLP`, from its date-shaped version (YYYY.MM.DD)."""
    try:
        v = subprocess.run([YTDLP, "--version"], capture_output=True, text=True, timeout=30).stdout.strip()
        released = dt.date(*(int(x) for x in v.split(".")[:3]))
    except (OSError, ValueError, TypeError, subprocess.SubprocessError):
        return None
    return (dt.date.today() - released).days


class DeadSession(Exception):
    """The browser's login cookies are there, but Google no longer accepts them."""


def _extract(jar: str, spec: str, remote: list[str]) -> subprocess.CompletedProcess:
    return run([
        YTDLP,
        "--js-runtimes", LOCAL_JS_RUNTIME,
        *remote,
        "--cookies-from-browser", spec,
        "--cookies", jar,
        "--skip-download", "--simulate",
        "--quiet",  # no --no-warnings: SESSION_DEAD_MARKERS is a warning
        "--print", "%(title)s",
        PROBE_URL,
    ], capture_output=True)


def extract_from_browser(spec: str) -> str:
    """Dump cookies via yt-dlp's own browser support (handles Firefox's sqlite and
    Chromium's keyring-encrypted store, so we do not reimplement either).

    yt-dlp has no "just dump cookies" mode: it writes the jar as a side effect of
    a request, so this does one metadata-only fetch. That doubles as a check that
    the cookies work *here* before they are shipped anywhere.
    """
    tmp = tempfile.NamedTemporaryFile("w+", suffix=".txt", delete=False)
    # `--cookies FILE` LOADS before it dumps, and an empty file is not a valid
    # Netscape jar — yt-dlp then fails with "does not look like a Netscape format
    # cookies file" before it ever touches the browser. Seed the magic header so it
    # parses as an empty jar. (Creating the file ourselves, rather than passing a
    # bare path, is deliberate: it lets us set 0600 *before* every cookie in the
    # browser lands in it.)
    tmp.write("# Netscape HTTP Cookie File\n")
    tmp.close()
    os.chmod(tmp.name, 0o600)
    remote = ["--remote-components", REMOTE_COMPONENTS] if REMOTE_COMPONENTS else []
    snapshot = firefox_snapshot(spec)
    try:
        r = _extract(tmp.name, snapshot[0] if snapshot else spec, remote)
    finally:
        if snapshot:
            shutil.rmtree(snapshot[1], ignore_errors=True)
    if r.returncode != 0:
        os.unlink(tmp.name)
        err = (r.stderr or "").strip()
        if any(m in err for m in PROBE_DEAD_MARKERS):
            sys.exit(
                f"extraction failed, but on the PROBE VIDEO, not your cookies:\n{err}\n\n"
                f"Pass a different --probe-url (any public video)."
            )
        if any(m in err for m in JS_CHALLENGE_MARKERS):
            sys.exit(
                f"the cookies were read, but resolution failed on YouTube's JS challenge:\n{err}\n\n"
                f"This is NOT a cookie problem. `{YTDLP}` needs BOTH:\n"
                f"  - a JS runtime ({LOCAL_JS_RUNTIME} — check `{LOCAL_JS_RUNTIME} --version`; yt-dlp\n"
                f"    rejects versions it considers too old, logging '(unsupported)'), and\n"
                f"  - the yt-dlp-ejs solver scripts.\n"
                f"A distro yt-dlp usually lacks the latter. Easiest fix: point --ytdlp at a\n"
                f"venv that has both, the way the Pi does:\n"
                f"    python3 -m venv /tmp/ytdlp && /tmp/ytdlp/bin/pip install -U yt-dlp yt-dlp-ejs\n"
                f"    ./push_cookies.py --ytdlp /tmp/ytdlp/bin/yt-dlp --from-browser {spec}\n"
                f"(This run already passed --remote-components {REMOTE_COMPONENTS or 'none'}; note that\n"
                f" for the challenge solver yt-dlp downloads only from GitHub, so 'ejs:npm'\n"
                f" does NOT work — see https://github.com/yt-dlp/yt-dlp/wiki/EJS)"
            )
        stale = ytdlp_age_days()
        if stale is not None and stale > STALE_YTDLP_DAYS:
            sys.exit(
                f"extraction failed:\n{err}\n\n"
                f"`{YTDLP}` is {stale} days old, and YouTube changes faster than that\n"
                f"(a stale yt-dlp with a signed-in jar typically fails with 'The page needs\n"
                f"to be reloaded'). Use a current one, the way the add-on does:\n"
                f"    python3 -m venv ~/.local/share/ytdlp-venv\n"
                f"    ~/.local/share/ytdlp-venv/bin/pip install -U yt-dlp yt-dlp-ejs\n"
                f"    ./push_cookies.py --ytdlp ~/.local/share/ytdlp-venv/bin/yt-dlp --from-browser {spec}"
            )
        sys.exit(
            f"extraction failed:\n{err}\n\n"
            f"Check the browser/profile spec (e.g. firefox, firefox:ytm, brave, "
            f"'chromium:Profile 1'). Firefox profile NAMES come from "
            f"profiles.ini (also under ~/snap/firefox for the snap)."
        )
    if any(m in (r.stderr or "") for m in SESSION_DEAD_MARKERS):
        os.unlink(tmp.name)
        raise DeadSession(spec)
    print(f"  extracted, and cookies resolve locally: {(r.stdout or '').strip()!r}")
    with open(tmp.name) as f:
        text = f.read()
    # The intermediate file held EVERY site's cookies — do not leave it lying about.
    os.unlink(tmp.name)
    return text


def addon_sh(inner: str, *, stdin: str | None = None, capture: bool = False):
    """Run `inner` (a shell command) inside the add-on container over SSH.

    `inner` is quoted once for the remote shell; ssh joins its own argv with
    spaces, so without that the semicolons and redirects would be interpreted on
    the HA host instead of in the container.
    """
    argv = [
        "ssh", "-o", "BatchMode=yes", HA_HOST,
        "docker", "exec", "-i", ADDON_CONTAINER, "bash", "-c", shlex.quote(inner),
    ]
    print("  $", " ".join(argv[:6]), "…")
    return subprocess.run(argv, input=stdin, text=True,
                          capture_output=capture)


def addon_push(jar_text: str, *, force: bool) -> None:
    """Install the jar into the add-on's /data, atomically and 0600."""
    existing = addon_sh(f"stat -c %Y {ADDON_JAR} 2>/dev/null || true", capture=True)
    stamp = (existing.stdout or "").strip()
    if stamp.isdigit() and not force:
        when = dt.datetime.fromtimestamp(int(stamp)).astimezone()
        print(f"\n  A jar already exists in the add-on, last written {when:%Y-%m-%d %H:%M %Z}.")
        print("  yt-dlp rewrites it as cookies rotate, so it may be newer than what you are")
        print("  pushing — re-run with --force if you have just made a fresh export.")
        sys.exit(1)
    print(f"\n== Installing the jar into {ADDON_CONTAINER}:{ADDON_JAR} ==")
    r = addon_sh(
        f"cat > {ADDON_JAR}.tmp && chmod 600 {ADDON_JAR}.tmp && mv {ADDON_JAR}.tmp {ADDON_JAR}"
        f" && echo installed {ADDON_JAR}",
        stdin=jar_text)
    if r.returncode != 0:
        sys.exit(f"failed to install the jar in the add-on (is {ADDON_CONTAINER} running?)")


def addon_check() -> bool:
    """Prove the jar works inside the add-on, with the add-on's own yt-dlp."""
    print(f"\n== Liveness check in {ADDON_CONTAINER} ==")
    inner = (
        f"test -f {ADDON_JAR} || {{ echo NO_JAR; exit 4; }}; "
        f"{ADDON_YTDLP} --js-runtimes {ADDON_JS_RUNTIME} --cookies {ADDON_JAR} "
        f"--skip-download --simulate --no-warnings --print '%(title)s' '{PROBE_URL}'"
    )
    r = addon_sh(inner, capture=True)
    out = (r.stdout or "").strip()
    if "NO_JAR" in out:
        print("  the add-on has no cookie jar yet — push one")
        return False
    if r.returncode != 0:
        print(f"  FAILED:\n{(r.stderr or out).strip()}")
        return False
    print(f"  OK — resolved {out!r} inside the add-on")
    return True


def remote_jar_mtime(target: str) -> int | None:
    r = run(["ssh", "-o", "BatchMode=yes", target, f"stat -c %Y {REMOTE_JAR} 2>/dev/null || true"],
            capture_output=True)
    out = (r.stdout or "").strip()
    return int(out) if out.isdigit() else None


def push(target: str, jar_text: str, *, force: bool) -> None:
    existing = remote_jar_mtime(target)
    if existing is not None and not force:
        age = dt.datetime.fromtimestamp(existing).astimezone()
        print(f"\n  A jar already exists on {target}, last written {age:%Y-%m-%d %H:%M %Z}.")
        print(
            "  yt-dlp rewrites that file as cookies rotate, so it may be NEWER than what\n"
            "  you are pushing — overwriting it with an older export can roll the session\n"
            "  back and invalidate it. Re-run with --force if you really mean to replace it\n"
            "  (which is right when you have just made a fresh export from a fresh login)."
        )
        sys.exit(1)

    print(f"\n== Installing the jar on {target} ==")
    # Write to a temp path, then move into place, so a half-written file is never
    # what the resolver picks up.
    script = (
        f"set -e; mkdir -p $(dirname ~/{REMOTE_JAR}); "
        f"cat > ~/{REMOTE_JAR}.tmp; chmod 600 ~/{REMOTE_JAR}.tmp; "
        f"mv ~/{REMOTE_JAR}.tmp ~/{REMOTE_JAR}; "
        f"echo installed ~/{REMOTE_JAR}"
    )
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", target, script],
                       input=jar_text, text=True)
    if r.returncode != 0:
        sys.exit("failed to install the jar on the Pi")


def check_remote(target: str) -> bool:
    """Prove the jar works *on the Pi*, with the Pi's yt-dlp."""
    print(f"\n== Liveness check on {target} ==")
    script = (
        f"if [ ! -f ~/{REMOTE_YTDLP} ]; then echo 'NO_YTDLP'; exit 3; fi; "
        f"if [ ! -f ~/{REMOTE_JAR} ]; then echo 'NO_JAR'; exit 4; fi; "
        f"~/{REMOTE_YTDLP} --js-runtimes {REMOTE_JS_RUNTIME} --cookies ~/{REMOTE_JAR} "
        f"--skip-download --simulate "
        f"--no-warnings --print '%(title)s' '{PROBE_URL}'"
    )
    r = subprocess.run(["ssh", "-o", "BatchMode=yes", target, script],
                       text=True, capture_output=True)
    out = (r.stdout or "").strip()
    if r.returncode == 3:
        print("  the Pi has no venv yt-dlp — run setup_pi_ytmusic.py first")
        return False
    if r.returncode == 4:
        print("  the Pi has no cookie jar yet — push one")
        return False
    if r.returncode != 0:
        err = (r.stderr or "").strip()
        print(f"  FAILED:\n{err}")
        if any(m in err for m in PROBE_DEAD_MARKERS):
            print("\n  ...but that is the PROBE VIDEO, not the jar. Pass a different --probe-url.")
            return False
        print(
            "\n  Read the error before acting — the three causes need opposite responses:\n"
            "   - cookies invalid/expired: make a NEW export from a fresh dedicated login\n"
            "     session. Do NOT re-push the old jar; that can invalidate the session.\n"
            "   - bot check / 'confirm you are not a bot' / missing formats: the cookies are\n"
            "     probably fine and yt-dlp is stale — update it on the Pi with\n"
            "     `systemctl --user start ytmusic-ytdlp-update.service`.\n"
            "   - video unavailable: neither; the probe video died, pass --probe-url."
        )
        return False
    print(f"  OK — resolved {out!r} on the Pi")
    return True


def main() -> None:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    src = ap.add_mutually_exclusive_group()
    src.add_argument("--from-browser", metavar="SPEC",
                     help="Extract via yt-dlp, e.g. 'firefox:ytm', 'brave', 'chromium:Profile 1'. "
                          "Use a DEDICATED session — see the header.")
    src.add_argument("--file", metavar="PATH", help="Use an existing Netscape cookies.txt.")
    ap.add_argument("--target", default=DEFAULT_TARGET, help=f"Pi ssh target (default {DEFAULT_TARGET}).")
    ap.add_argument("--addon", action="store_true",
                    help="Target the Home Assistant ADD-ON instead of the Pi. The jar goes into "
                         "the add-on's persistent /data via `docker exec` on the HA host — that "
                         "directory is not reachable over the HA SSH add-on, which mounts only "
                         "/addons, /config, /share, /ssl and /backup.")
    ap.add_argument("--ha-host", default=DEFAULT_HA_HOST,
                    help=f"SSH target for the HA host, used with --addon (default {DEFAULT_HA_HOST}).")
    ap.add_argument("--inspect", action="store_true", help="Report what is in the jar and exit.")
    ap.add_argument("--check", action="store_true", help="Only run the liveness check on the Pi.")
    ap.add_argument("--ytdlp", default="yt-dlp",
                    help="yt-dlp to use for LOCAL extraction. Override when the system one "
                         "lacks the yt-dlp-ejs challenge-solver scripts (default: yt-dlp).")
    ap.add_argument("--remote-components", metavar="COMPONENT", default=DEFAULT_REMOTE_COMPONENTS,
                    help="Let yt-dlp fetch the JS challenge-solver script at runtime, needed "
                         "when the local yt-dlp has no yt-dlp-ejs package (which most distro "
                         f"builds do not). Default: {DEFAULT_REMOTE_COMPONENTS}. Pass 'none' "
                         "to disable, e.g. when using --ytdlp with a venv that has the package.")
    ap.add_argument("--probe-url", default=DEFAULT_PROBE_URL,
                    help="Public video used to prove resolution works. Override if the "
                         f"default ever gets taken down (default: {DEFAULT_PROBE_URL}).")
    ap.add_argument("--force", action="store_true",
                    help="Replace an existing jar on the Pi even though it may be newer.")
    args = ap.parse_args()

    global PROBE_URL, YTDLP, REMOTE_COMPONENTS, HA_HOST
    PROBE_URL = args.probe_url
    YTDLP = args.ytdlp
    HA_HOST = args.ha_host
    REMOTE_COMPONENTS = None if args.remote_components in ("none", "") else args.remote_components

    if args.check and not (args.from_browser or args.file):
        sys.exit(0 if (addon_check() if args.addon else check_remote(args.target)) else 1)

    if not (args.from_browser or args.file):
        ap.error("pass --from-browser or --file (or --check on its own)")

    if args.from_browser:
        print(f"== Extracting cookies from {args.from_browser} ==")
        try:
            raw = extract_from_browser(args.from_browser)
        except DeadSession:
            sys.exit(
                "the browser has login cookies, but Google no longer accepts them: the\n"
                "session was signed out or rotated. Sign in again in that profile, close\n"
                "it, and export again (./cookie_setup.py does all of this).")
    else:
        with open(args.file) as f:
            raw = f.read()
        print(f"== Read {args.file} ==")

    rows = filter_google(parse_jar(raw))
    if not rows:
        sys.exit("no Google/YouTube cookies found in that jar")
    if not inspect(rows):
        sys.exit("refusing to push: this jar cannot authenticate (see above)")

    if args.inspect:
        return

    if args.addon:
        addon_push(write_jar(rows, installed_by=INSTALLED_BY), force=args.force)
        ok = addon_check()
    else:
        push(args.target, write_jar(rows, installed_by=INSTALLED_BY), force=args.force)
        ok = check_remote(args.target)
    print(
        "\nNothing needs restarting: mpv passes --cookies to yt-dlp per track, so the new\n"
        "jar is picked up by the next song." if ok else
        "\nThe jar is installed but did not resolve — see above before casting.")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
