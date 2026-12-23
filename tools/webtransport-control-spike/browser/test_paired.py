from argparse import Namespace
from pathlib import Path
import unittest

from paired import browser_command, check_sample


class BrowserAcceptanceTests(unittest.TestCase):
    def test_browser_arguments_use_the_selected_engine_profile(self):
        args = Namespace(browser=None, browser_engine="firefox", headed=False,
                         profile=Path("/tmp/test-profile"), browser_arg=[], playout=True)
        self.assertEqual(
            browser_command(args, "http://127.0.0.1/"),
            ["firefox", "--headless", "--no-remote", "--profile", str(args.profile.resolve()),
             "http://127.0.0.1/"],
        )
        args.browser_engine = "chromium"
        command = browser_command(args, "http://127.0.0.1/")
        self.assertEqual(command[0], "chromium")
        self.assertIn(f"--user-data-dir={args.profile.resolve()}", command)
        self.assertIn("--autoplay-policy=no-user-gesture-required", command)

    def test_browser_requires_selected_transport_and_both_tracks(self):
        sample = {
            "browser_transport": "websocket",
            "attach_ms": 50,
            "video": {"units": 100},
            "opus": {"units": 0},
        }
        self.assertIsNone(check_sample(sample, None, False))
        self.assertIn("authenticated quic", check_sample(sample, "quic", False))
        self.assertIn("no opus", check_sample(sample, "websocket", False))
        sample["opus"]["units"] = 100
        self.assertIsNone(check_sample(sample, "websocket", False))

    def test_playout_requires_both_decoders_and_both_outputs(self):
        sample = {
            "browser_transport": "quic", "attach_ms": 30,
            "video": {"units": 10}, "opus": {"units": 20},
            "playout": {"videoDecode": {"frames": 9}, "audioDecoded": 0},
        }
        self.assertIn("did not decode", check_sample(sample, "quic", True))
        sample["playout"]["audioDecoded"] = 19
        self.assertIn("draw video", check_sample(sample, "quic", True))
        sample["playout"]["videoDrawn"] = 8
        self.assertIn("schedule audio", check_sample(sample, "quic", True))
        sample["playout"]["audioScheduled"] = 17
        self.assertIsNone(check_sample(sample, "quic", True))

    def test_audio_signal_requires_an_onset_even_without_a_transport_assertion(self):
        sample = {
            "playout": {"videoDecode": {"frames": 9}, "audioDecoded": 19,
                        "videoDrawn": 8, "audioScheduled": 17, "audioOnsetMs": None},
        }
        self.assertIn("nonquiet audio signal", check_sample(sample, None, True, True))
        sample["playout"]["audioOnsetMs"] = 0
        self.assertIsNone(check_sample(sample, None, True, True))

    def test_gamestream_requires_an_absent_offer_and_both_tracks(self):
        sample = {
            "browser_media_status": "no offer",
            "gamestream": {
                "gamestream_video_sample_units": "10",
                "gamestream_opus_sample_units": "20",
            },
        }
        self.assertIsNone(check_sample(sample, "gamestream", False))
        sample["gamestream"]["gamestream_video_sample_units"] = "0"
        self.assertIn("no video", check_sample(sample, "gamestream", False))
        sample["browser_media_status"] = "unavailable"
        self.assertIn("omit", check_sample(sample, "gamestream", False))


if __name__ == "__main__":
    unittest.main()
