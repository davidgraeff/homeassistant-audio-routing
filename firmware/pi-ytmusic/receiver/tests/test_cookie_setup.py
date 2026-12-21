"""The workstation side of the cookie setup: finding Firefox profiles (the snap
one included), reading a running Firefox's cookies, and the guide's checks.

No Firefox, network or add-on needed.

Run with:  python3 -m unittest discover -s firmware/pi-ytmusic/receiver/tests
"""

import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(os.path.dirname(HERE)))  # firmware/pi-ytmusic

import cookie_setup as cs  # noqa: E402
import push_cookies as pc  # noqa: E402

SCHEMA = "CREATE TABLE moz_cookies (id INTEGER PRIMARY KEY, host TEXT, name TEXT, value TEXT)"


def names(db: str) -> set:
    con = sqlite3.connect(db)
    try:
        return {n for (n,) in con.execute("SELECT name FROM moz_cookies")}
    finally:
        con.close()


class FirefoxProfiles(unittest.TestCase):
    def setUp(self):
        self.home = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.home)
        root = os.path.join(self.home, "snap/firefox/common/.mozilla/firefox")
        os.makedirs(os.path.join(root, "abc.default"))
        os.makedirs(os.path.join(root, "xyz.ytm"))
        with open(os.path.join(root, "profiles.ini"), "w") as f:
            f.write("[Profile0]\nName=default\nIsRelative=1\nPath=abc.default\nDefault=1\n\n"
                    "[Profile1]\nName=ytm\nIsRelative=1\nPath=xyz.ytm\n\n"
                    "[General]\nStartWithLastProfile=1\n")
        self.root = root
        patcher = mock.patch.dict(os.environ, {"HOME": self.home})
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_the_snap_profiles_are_found(self):
        self.assertEqual(
            [(n, d) for n, _, d in pc.firefox_profiles()], [("default", True), ("ytm", False)])
        self.assertEqual(pc.list_firefox_profiles(), ["default (default)", "ytm"])

    def test_a_spec_names_a_profile_or_falls_back_to_the_default(self):
        self.assertEqual(pc.firefox_profile_dir("ytm"), os.path.join(self.root, "xyz.ytm"))
        self.assertEqual(pc.firefox_profile_dir(None), os.path.join(self.root, "abc.default"))
        with self.assertRaises(SystemExit):
            pc.firefox_profile_dir("nope")

    def test_the_guide_finds_its_profile(self):
        self.assertEqual(cs.profile_dir(), os.path.join(self.root, "xyz.ytm"))


class RunningFirefoxCookies(unittest.TestCase):
    """A fresh login that is still only in cookies.sqlite-wal is read too."""

    def test_the_log_is_merged_into_the_copy(self):
        profile = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, profile)
        db = os.path.join(profile, "cookies.sqlite")
        firefox = sqlite3.connect(db)  # stays open, like a running Firefox
        self.addCleanup(firefox.close)
        firefox.execute("PRAGMA journal_mode=WAL")
        firefox.execute("PRAGMA wal_autocheckpoint=0")
        firefox.execute(SCHEMA)
        firefox.execute("INSERT INTO moz_cookies (host, name, value) VALUES ('.youtube.com', 'PREF', 'x')")
        firefox.commit()
        firefox.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        firefox.execute("INSERT INTO moz_cookies (host, name, value) VALUES ('.youtube.com', 'SID', 's')")
        firefox.execute("INSERT INTO moz_cookies (host, name, value) VALUES ('.youtube.com', 'SAPISID', 'a')")
        firefox.commit()
        self.assertGreater(os.path.getsize(db + "-wal"), 0)

        # What yt-dlp sees when it copies cookies.sqlite alone: signed out.
        alone = os.path.join(tempfile.mkdtemp(), "cookies.sqlite")
        self.addCleanup(shutil.rmtree, os.path.dirname(alone))
        shutil.copyfile(db, alone)
        self.assertEqual(names(alone), {"PREF"})

        spec, tmp = pc.firefox_snapshot(f"firefox:{profile}")
        self.addCleanup(shutil.rmtree, tmp, True)
        self.assertEqual(spec, f"firefox:{tmp}")
        self.assertEqual(os.listdir(tmp), ["cookies.sqlite"])  # log folded in
        self.assertEqual(names(os.path.join(tmp, "cookies.sqlite")), {"PREF", "SID", "SAPISID"})
        self.assertEqual(os.stat(os.path.join(tmp, "cookies.sqlite")).st_mode & 0o777, 0o600)

        self.assertTrue(cs.profile_has_login(profile))

    def test_a_profile_firefox_never_opened_is_not_signed_in(self):
        profile = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, profile)
        self.assertFalse(cs.profile_has_login(profile))

    def test_other_browsers_are_left_to_yt_dlp(self):
        self.assertIsNone(pc.firefox_snapshot("brave"))
        self.assertIsNone(pc.firefox_snapshot("chromium:Profile 1"))


class Guide(unittest.TestCase):
    def test_versions_compare_as_numbers(self):
        self.assertEqual(cs.version_key("2026.01.05"), cs.version_key("2026.1.5"))
        self.assertLess(cs.version_key("2026.03.17"), cs.version_key("2026.12.12"))
        self.assertIsNone(cs.version_key("2026.12.12.dev0"))

    def test_a_profile_is_running_while_its_lock_names_a_live_process(self):
        profile = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, profile)
        lock = os.path.join(profile, "lock")
        self.assertFalse(cs.profile_running(profile))
        os.symlink(f"127.0.1.1:+{os.getpid()}", lock)
        self.assertTrue(cs.profile_running(profile))
        os.unlink(lock)
        os.symlink("127.0.1.1:+999999999", lock)  # left behind by a crash
        self.assertFalse(cs.profile_running(profile))

    def test_a_closed_firefox_not_yet_reaped_does_not_count_as_running(self):
        profile = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, profile)
        child = subprocess.Popen(["true"])
        self.addCleanup(child.wait)
        os.symlink(f"127.0.1.1:+{child.pid}", os.path.join(profile, "lock"))
        deadline = time.monotonic() + 10
        while cs.process_alive(child.pid) and time.monotonic() < deadline:
            time.sleep(0.05)  # exits, stays a zombie until reaped
        self.assertTrue(os.path.exists(f"/proc/{child.pid}"))
        self.assertFalse(cs.profile_running(profile))


if __name__ == "__main__":
    unittest.main()
