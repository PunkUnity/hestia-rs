import io
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from capture import capture, collect, main, read_timings, stage_profiles, summarize
from compare import compare


class CaptureTests(unittest.TestCase):
    def test_reads_only_the_timing_target(self):
        text = """
[2026-12-19T10:00:00Z INFO hestia_core] paired on a private host
[2026-12-19T10:00:00Z DEBUG hestia_timing] request=3 op=artwork transport=https phase=total elapsed_ms=4.2 finished_ms=5.0 ok=true
[2026-12-19T10:00:00Z DEBUG hestia_timing] op=artwork_batch elapsed_ms=10.2 ok=true
[2026-12-19T10:00:00Z DEBUG hestia_timing] request=4 op=artwork elapsed_ms=5.0 ok=false
"""
        entries = read_timings(text)
        self.assertEqual([entry["op"] for entry in entries], ["artwork", "artwork_batch"])
        self.assertEqual(entries[0]["request"], 3)
        self.assertEqual(entries[0]["elapsed_ms"], 4.2)
        self.assertNotIn("private host", repr(entries))

    def test_keeps_completed_rtsp_phases_when_the_stream_times_out(self):
        stderr = (
            b"[2026-12-19T10:00:00Z DEBUG hestia_timing] "
            b"op=rtsp_options transport=rtsp phase=connect elapsed_ms=65.0 ok=true\n"
            b"[2026-12-19T10:00:00Z INFO hestia_stream] connected to private host\n"
        )
        error = subprocess.TimeoutExpired(["hestia"], 10, stderr=stderr)
        with patch("capture.subprocess.run", side_effect=error):
            report = capture(["hestia"], "stream", [], 10)

        self.assertFalse(report["ok"])
        self.assertEqual(report["error"], "timeout")
        self.assertEqual(report["timings"], [{
            "op": "rtsp_options", "transport": "rtsp", "phase": "connect",
            "elapsed_ms": 65.0, "ok": True,
        }])

    def test_alternating_stream_only_captures_compare_both_builds(self):
        args = [
            "capture.py", "fixture", "--route", "lan", "--rtt-ms", "2",
            "--client-revision", "client", "--host-revision", "host",
            "--baseline-hestia", "before", "--baseline-client-revision", "reference",
            "--data-dir", "fixture-profile", "--runs", "1", "--app", "Fixture app",
            "--stream-only", "--quit-after",
        ]
        sample = {
            "workload": "stream", "ok": True, "launch_operation": "launch",
            "timings": [
                {"request": 1, "op": "launch", "transport": "https", "phase": "tls_handshake",
                 "elapsed_ms": 1.0, "ok": True},
                {"op": "stream_connect", "elapsed_ms": 5.0, "ok": True},
                {"op": "first_frame_ready", "elapsed_ms": 20.0, "ok": True},
            ],
        }
        output = io.StringIO()
        with (
            patch("sys.argv", args),
            patch("sys.stdout", output),
            patch("sys.stderr", io.StringIO()),
            patch("capture.subprocess.check_output", return_value="hestia fixture"),
            patch("capture.stage_profiles"),
            patch("capture.capture", return_value=sample) as capture_workload,
        ):
            self.assertEqual(main(), 0)

        report = json.loads(output.getvalue())
        self.assertEqual([run["workload"] for run in report["runs"]], ["stream"])
        self.assertEqual([run["workload"] for run in report["baseline"]["runs"]], ["stream"])
        self.assertEqual(report["comparison"]["workloads"][0]["launch_operation"], "launch")
        self.assertNotIn("artwork_per_trial", report["comparison"])
        self.assertEqual([call.args[1] for call in capture_workload.call_args_list], ["stream", "stream"])

    def test_stream_only_runs_the_stream_workload(self):
        args = [
            "capture.py", "fixture", "--route", "lan", "--rtt-ms", "2",
            "--client-revision", "client", "--host-revision", "host",
            "--runs", "1", "--app", "Fixture app", "--stream-only", "--quit-after",
        ]
        sample = {"workload": "stream", "ok": True, "launch_operation": "launch", "timings": []}
        output = io.StringIO()
        with (
            patch("sys.argv", args),
            patch("sys.stdout", output),
            patch("sys.stderr", io.StringIO()),
            patch("capture.subprocess.check_output", return_value="hestia fixture"),
            patch("capture.capture", return_value=sample) as capture_workload,
        ):
            self.assertEqual(main(), 0)

        self.assertEqual([run["workload"] for run in json.loads(output.getvalue())["runs"]], ["stream"])
        capture_workload.assert_called_once()
        self.assertEqual(capture_workload.call_args.args[2][:3], ["stream", "fixture", "Fixture app"])
        self.assertIn("--quit", capture_workload.call_args.args[2])

    def test_groups_launch_and_resume_without_failed_samples(self):
        def run(launch, elapsed, ok=True):
            return {
                "workload": "stream", "launch_operation": launch, "ok": ok,
                "timings": [{"op": "first_frame_ready", "elapsed_ms": elapsed, "ok": True}],
            }

        rows = summarize([run("launch", 20), run("launch", 30), run("launch", 200, False), run("resume", 10)])
        self.assertEqual([row["samples"] for row in rows], [2, 1])
        self.assertEqual([row["median_ms"] for row in rows], [25, 10])
        self.assertEqual([row["p95_ms"] for row in rows], [30, 10])

    @patch("capture.capture", return_value={"ok": True})
    @patch("builtins.print")
    def test_alternates_builds_for_each_workload(self, _progress, capture):
        clients = {"baseline": ["before"], "candidate": ["after"]}
        workloads = [("status", ["status", "host"]), ("apps", ["apps", "host"])]
        reports = collect(clients, workloads, 2, 10)
        self.assertEqual(
            [(call.args[0][0], call.args[1]) for call in capture.call_args_list],
            [
                ("before", "status"), ("after", "status"),
                ("before", "apps"), ("after", "apps"),
                ("after", "status"), ("before", "status"),
                ("after", "apps"), ("before", "apps"),
            ],
        )
        self.assertEqual([row["iteration"] for row in reports["candidate"]], [1, 1, 2, 2])

    def test_both_builds_start_from_independent_profile_copies(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            original = root / "original"
            original.mkdir()
            for name in ("identity.json", "hosts.json", "settings.json"):
                (original / name).write_text(name)
            clients = {"baseline": ["before"], "candidate": ["after"]}
            stage_profiles(original, root, clients)
            baseline = Path(clients["baseline"][-1])
            candidate = Path(clients["candidate"][-1])
            self.assertEqual((candidate / "settings.json").read_text(), "settings.json")
            (baseline / "hosts.json").write_text("updated")
            self.assertEqual((candidate / "hosts.json").read_text(), "hosts.json")
            self.assertEqual((original / "hosts.json").read_text(), "hosts.json")

    def test_comparison_reports_reuse_and_checks_artwork_coverage(self):
        def make_report(revision, elapsed, reused):
            handshake = {"request": 1, "op": "applist", "transport": "https",
                         "phase": "tls_handshake", "elapsed_ms": 1.0, "ok": True}
            reuse = [{**handshake, "phase": "http_exchange_reused"}] if reused else []
            return {
                "fresh_client_process_each_run": True, "route": "lan", "rtt_ms": 2,
                "host_revision": "host", "client_revision": revision,
                "runs": [
                    {"iteration": 1, "workload": "status", "ok": True, "timings": [
                        handshake, {"op": "host_check", "elapsed_ms": elapsed, "ok": True},
                    ]},
                    {"iteration": 1, "workload": "apps", "ok": True, "artwork_requested": 1,
                     "artwork_received": 1, "timings": [
                         handshake, *reuse,
                         {"op": "app_list", "elapsed_ms": elapsed, "ok": True},
                         {"op": "artwork_batch", "elapsed_ms": elapsed, "ok": True},
                     ]},
                ],
            }

        before = make_report("before", 20, False)
        after = make_report("after", 10, True)
        apps = compare(before, after)["workloads"][0]
        self.assertEqual(apps["before"]["timing_ms"]["artwork_batch"]["median"], 20)
        self.assertEqual(apps["after"]["timing_ms"]["artwork_batch"]["median"], 10)
        self.assertEqual(apps["after"]["median_requests"]["http_exchange_reused"], 1)
        after["runs"][1]["artwork_received"] = 0
        with self.assertRaisesRegex(ValueError, "receive all requested artwork"):
            compare(before, after)


if __name__ == "__main__":
    unittest.main()
