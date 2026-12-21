"""The add-on's stream list (ytmusic_receiver/rootfs/streams.py), built from its options."""

import importlib.util
import os
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "..", "..", "..", "ytmusic_receiver", "rootfs", "streams.py")


def load():
    spec = importlib.util.spec_from_file_location("addon_streams", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@unittest.skipUnless(os.path.exists(SCRIPT), "the add-on directory is not next to the receiver")
class AddonStreamsTest(unittest.TestCase):
    def setUp(self):
        self.m = load()

    def build(self, extra):
        return self.m.build("Musik (Home Assistant)", 46002, 8098, 8094, extra)

    def test_no_extras_is_the_one_stream_as_before(self):
        self.assertEqual(self.build([]), [{"name": "Musik (Home Assistant)", "sink": "ytm-out",
                                           "rtpPort": 46002, "dialPort": 8098, "controlPort": 8094}])

    def test_extras_get_their_own_sink_and_ports(self):
        _, kitchen, bath = self.build([{"name": "Küche"}, {"name": "Bad", "rtp_port": 46010}])
        self.assertEqual(kitchen, {"id": "kuche", "name": "Küche", "sink": "ytm-out-kuche",
                                   "rtpPort": 46003, "dialPort": 8111, "controlPort": 8131})
        self.assertEqual((bath["id"], bath["rtpPort"], bath["dialPort"]), ("bad", 46010, 8112))

    def test_clashes_are_numbered_or_skipped_so_the_receiver_still_starts(self):
        streams = self.build([{"name": "Main"}, {"name": "Bad", "rtp_port": 46002},
                              {"name": "Küche"}, {"name": "küche"}, {"name": ""}])
        self.assertEqual([(s.get("id"), s["rtpPort"]) for s in streams],
                         [(None, 46002), ("main-2", 46003), ("kuche", 46004)])

    def test_the_id_matches_the_receivers(self):
        self.assertEqual(self.m.slug("Wohnzimmer (oben)"), "wohnzimmer-oben")
        self.assertEqual(self.m.slug("!!!"), "stream")


if __name__ == "__main__":
    unittest.main()
