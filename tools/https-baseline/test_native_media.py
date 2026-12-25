import json
import os
from pathlib import Path
from subprocess import run
import sys
from tempfile import TemporaryDirectory
import unittest

from native_media import pair_error, read_report


REPORT = """Hestia stream report — Test app on 192.0.2.17
== Summary
  Result: stopped after 1 s
== Settings
  resolution             1920x1080 @ 60 fps
  bitrate                6000 kbps
  audio                  Stereo
  video range            SDR
== Launch
  resumed                true
== Stream
  decoder                Decode
  RTSP                   rtsp://192.0.2.17
== Negotiated
  video               VideoFormat { codec: H264, ten_bit: false, yuv444: false }
  audio               2 ch, 1 streams, 5 ms packets, encrypted
  video protection    AES-GCM
  audio protection    AES-CBC
  control protection  AES-GCM
== Video transport and recovery
  frames forwarded to decoder  60
== Audio
  packets received              200
== Audio playback
  packets decoded               200
  decode errors                 0
  buffer underruns              1 (5 ms of silence)
  buffer skips after bursts     2 (16 ms skipped)
== Decoder totals
  decoded        60
  dropped        0
  errors         0
== Log
192.0.2.17 example-private-value
"""

MIRROR = """== Media route
  mirror offer                         WebTransport video and audio
  WebTransport pictures submitted      59
  GameStream pictures submitted        0
  WebTransport Opus packets submitted  199
  GameStream Opus packets submitted    0
  first routed Opus submitted          40.00 ms
  GameStream Opus resumed              1000.00 ms
  Opus switch gap                      251.25 ms
  Opus resumed before GameStream video  42.50 ms
"""


class NativeMediaTests(unittest.TestCase):
    def test_routes_and_settings(self):
        baseline = read_report(REPORT)
        candidate = read_report(REPORT.replace("== Log", MIRROR + "== Log"))
        self.assertEqual(candidate["video_route"], "webtransport")
        self.assertEqual(candidate["audio_route"], "webtransport")
        self.assertEqual(candidate["audio_skipped_ms"], 16)
        self.assertEqual(candidate["first_opus_ms"], 40)
        self.assertEqual(candidate["gamestream_opus_resumed_ms"], 1000)
        self.assertEqual(candidate["opus_switch_gap_ms"], 251.25)
        self.assertEqual(candidate["audio_lead_at_video_handoff_ms"], 42.5)
        self.assertIsNone(baseline["opus_switch_gap_ms"])
        self.assertNotIn("192.0.2.17", json.dumps(candidate))
        self.assertIsNone(pair_error({"gamestream": baseline, "webtransport": candidate}, False, True))

    def test_a_gamestream_start_is_not_a_fallback(self):
        started = MIRROR.replace("submitted        0", "submitted        2").replace("submitted    0", "submitted    9")
        started += "  GameStream pictures at the start     2\n  GameStream Opus packets at the start  9\n"
        candidate = read_report(REPORT.replace("== Log", started + "== Log"))
        self.assertEqual((candidate["video_route"], candidate["audio_route"]), ("webtransport", "webtransport"))

    def test_mixed_routes_are_retained_only_in_fallback_comparison(self):
        baseline = read_report(REPORT)
        candidate = read_report(REPORT.replace("== Log", MIRROR.replace("submitted        0", "submitted        2") + "== Log"))
        pair = {"gamestream": baseline, "webtransport": candidate}
        self.assertEqual(candidate["video_route"], "mixed")
        self.assertEqual(candidate["audio_route"], "webtransport")
        self.assertEqual(pair_error(pair, False, True), "webtransport_media_unavailable")
        self.assertIsNone(pair_error(pair, True, True))
        candidate["resumed"] = False
        self.assertEqual(pair_error(pair, True, True), "launch_and_resume_differ")
        candidate["configuration"]["video protection"] = "unencrypted"
        self.assertEqual(pair_error(pair, True, True), "stream_settings_or_decoder_differ")

    def test_blocked_path_needs_an_offer(self):
        baseline = read_report(REPORT)
        fallback = MIRROR.replace("submitted      59", "submitted      0").replace("submitted  199", "submitted  0")
        fallback = fallback.replace("submitted        0", "submitted        60").replace("submitted    0", "submitted    200")
        blocked = read_report(REPORT.replace("== Log", fallback + "== Log"))
        self.assertEqual((blocked["video_route"], blocked["audio_route"]), ("gamestream", "gamestream"))
        self.assertTrue(blocked["webtransport_offered"])
        self.assertIsNone(pair_error({"gamestream": baseline, "webtransport": blocked}, True, True))
        disabled = read_report(REPORT.replace("== Log", "== Media route\n  mirror offer  GameStream\n== Log"))
        self.assertEqual((disabled["video_route"], disabled["audio_route"]), ("gamestream", "gamestream"))
        self.assertFalse(disabled["webtransport_offered"])
        for expect_fallback in (False, True):
            self.assertEqual(
                pair_error({"gamestream": baseline, "webtransport": disabled}, expect_fallback, True),
                "webtransport_not_offered",
            )
        self.assertIsNone(baseline["webtransport_offered"])

    def test_cli_without_the_feature_is_refused(self):
        result = run([
            sys.executable, str(Path(__file__).with_name("native_media.py")), "fixture", "1",
            "--data-dir", ".", "--hestia", sys.executable, "--route", "lan", "--rtt-ms", "2",
            "--client-revision", "client", "--host-revision", "host",
        ], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("webtransport-media", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_command_alternation_and_filtered_output(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "reports").mkdir()
            fixture = root / "fake-hestia"
            fixture.write_text(
                f"#!{sys.executable}\n"
                "from pathlib import Path\n"
                "import sys\n"
                "if '--help' in sys.argv:\n"
                "    raise SystemExit(print('--webtransport-media'))\n"
                f"archive = Path({str(root)!r})\n"
                "mirror = '--webtransport-media' in sys.argv\n"
                "assert sys.argv[sys.argv.index('--width') + 1] == '640'\n"
                "assert sys.argv[sys.argv.index('--height') + 1] == '360'\n"
                "assert sys.argv[sys.argv.index('--fps') + 1] == '30'\n"
                "with (archive / 'order').open('a') as log:\n"
                "    log.write(('mirror' if mirror else 'game') + '\\n')\n"
                f"report = {REPORT!r}\n"
                "if mirror:\n"
                f"    report = report.replace('== Log', {MIRROR!r} + '== Log')\n"
                "path = archive / 'reports' / 'stream-20261220-120001.txt'\n"
                "path.write_text(report)\n"
                "print('report:', path, file=sys.stderr)\n"
                "print('[2026-12-20T12:00:00Z DEBUG hestia_timing] op=stream_connect elapsed_ms=20 ok=true', file=sys.stderr)\n"
                "latency = 45 if mirror else 50\n"
                "print(f'[2026-12-20T12:00:00Z DEBUG hestia_timing] op=first_frame_ready elapsed_ms={latency} ok=true', file=sys.stderr)\n"
            )
            fixture.chmod(0o700)
            result = run([
                sys.executable, str(Path(__file__).with_name("native_media.py")), "fixture", "1",
                "--data-dir", str(root), "--hestia", str(fixture), "--audio", "--route", "lan",
                "--rtt-ms", "2", "--client-revision", "client", "--host-revision", "host",
                "--runs", "2", "--seconds", "1", "--width", "640", "--height", "360", "--fps", "30",
            ], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
            summary = json.loads(result.stdout)
            self.assertEqual((root / "order").read_text().splitlines(), ["game", "mirror", "mirror", "game"])
            self.assertEqual(summary["matched_pairs"], 2)
            self.assertEqual((summary["width"], summary["height"], summary["fps"]), (640, 360, 30))
            self.assertEqual(summary["summary"][0]["metrics"]["first_frame_ready_ms"]["median_paired_delta"], -5)
            self.assertNotIn(os.fspath(root), result.stdout)
            self.assertNotIn("192.0.2.17", result.stdout)


if __name__ == "__main__":
    unittest.main()
