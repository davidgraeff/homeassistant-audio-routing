"""ytdlp_daemon.SharedCookieJar — a broken jar does not stop the resolver, and a save
never leaves an empty file behind.

Needs yt-dlp (it builds the jar class); skipped where it is not installed.

Run with:  python3 -m unittest discover -s firmware/pi-ytmusic/receiver/tests
"""

import os
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

try:
    import yt_dlp  # noqa: F401
    HAVE_YTDLP = True
except ImportError:
    HAVE_YTDLP = False

if HAVE_YTDLP:
    import ytdlp_daemon as d  # noqa: E402

JAR = ('# Netscape HTTP Cookie File\n'
       '.youtube.com\tTRUE\t/\tTRUE\t2147483647\tPREF\tf6=40000000\n')


@unittest.skipUnless(HAVE_YTDLP, 'yt-dlp is not installed')
class SharedCookieJarTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.path = os.path.join(self.dir.name, 'cookies.txt')
        d.log = lambda message: None

    def tearDown(self):
        self.dir.cleanup()

    def write(self, text):
        with open(self.path, 'w', encoding='utf-8') as f:
            f.write(text)

    def test_an_empty_file_resolves_anonymously(self):
        self.write('')
        jar = d.SharedCookieJar(self.path)
        self.assertEqual(len(jar.jar), 0)

    def test_an_empty_jar_is_never_written_over_the_file(self):
        self.write('not a cookie file\n')
        jar = d.SharedCookieJar(self.path)
        jar.maybe_save(force=True)
        with open(self.path, encoding='utf-8') as f:
            self.assertEqual(f.read(), 'not a cookie file\n')

    def test_a_jar_pushed_after_a_broken_one_is_picked_up(self):
        self.write('')
        jar = d.SharedCookieJar(self.path)
        self.write(JAR)
        jar.refresh_if_pushed()
        self.assertEqual(len(jar.jar), 1)

    def test_a_save_replaces_the_file_and_leaves_no_temporary_one(self):
        self.write(JAR)
        jar = d.SharedCookieJar(self.path)
        jar.maybe_save(force=True)
        self.assertEqual(sorted(os.listdir(self.dir.name)), ['cookies.txt'])
        self.assertEqual(os.stat(self.path).st_mode & 0o777, 0o600)
        self.assertIn('PREF', open(self.path, encoding='utf-8').read())


if __name__ == '__main__':
    unittest.main()
