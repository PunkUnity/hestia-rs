#!/usr/bin/env python3
"""Enroll a browser probe key and sample a paired browser media launch on loopback."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import queue
import re
import secrets
import subprocess
import threading
import time


PAGE = b"""<!doctype html>
<meta charset="utf-8">
<title>Hestia paired browser media probe</title>
<canvas hidden></canvas>
<output hidden></output>
<pre>Connecting to the local probe</pre>
<script type="module" src="/paired.mjs"></script>
"""
TRANSPORT_MODULES = {
    "/transport-race.mjs", "/reliable-media.mjs",
    "/webtransport-ws/index.js", "/webtransport-ws/frame.js",
    "/webtransport-ws/session.js", "/webtransport-ws/stream.js", "/webtransport-ws/varint.js",
}
PLAYOUT_MODULES = {
    "/paired-playout.mjs", "/playout.mjs", "/realtime.mjs", "/realtime-video.mjs",
    "/video-worker.mjs", "/worker-playout.mjs", "/realtime-audio-worklet.mjs",
}
KEY = re.compile(rb"04[0-9a-f]{128}")
METRIC = re.compile(r"[a-z0-9_]+")


class PairedRun:
    def __init__(self, args):
        self.args = args
        self.authorization = "Bearer " + secrets.token_urlsafe(32)
        self.report = queue.Queue(maxsize=1)
        self.lock = threading.Lock()
        self.probe = None
        self.remaining = []
        self.reader = None

    def offer(self, public_key):
        with self.lock:
            if self.probe is not None:
                raise ValueError("a launch has already been requested")
            bitrate = (
                ["--bitrate-kbps", str(self.args.bitrate_kbps)]
                if self.args.bitrate_kbps is not None else []
            )
            self.probe = subprocess.Popen([
                self.args.probe.resolve(), self.args.data_dir.resolve(), self.args.host_id,
                str(self.args.app_id), str(self.args.seconds), *bitrate,
                "--browser-gamepad" if self.args.gamepad else "--browser", public_key,
            ], stdout=subprocess.PIPE, text=True)
        first_line = self.probe.stdout.readline()
        self.reader = threading.Thread(target=self.read_metrics, daemon=True)
        self.reader.start()
        if not first_line:
            raise ValueError("paired-media exited before returning an offer")
        record = json.loads(first_line)
        if not isinstance(record, dict) or set(record) != {"browser_offer"}:
            raise ValueError("unexpected paired-media handoff output")
        return record

    def read_metrics(self):
        self.remaining.extend(self.probe.stdout.read().splitlines())

    def finish(self, report):
        if self.probe is None:
            return report, 0
        status = self.probe.wait(timeout=30 + self.args.seconds)
        if self.reader is not None:
            self.reader.join()
        metrics = {}
        for line in self.remaining:
            key, separator, value = line.partition("=")
            if separator and METRIC.fullmatch(key):
                metrics[key] = value
        return {**report, "paired_media_exit": status, "gamestream": metrics}, status

    def stop(self):
        with self.lock:
            child = self.probe
        if child is not None and child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def wait_report(state, browser, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            return state.report.get(timeout=0.25)
        except queue.Empty:
            if browser.poll() is not None:
                raise RuntimeError("Browser exited before returning a probe result")
    raise queue.Empty


def check_sample(result, expected_transport, playout, expect_audio_signal=False):
    """Return the reason a requested browser or GameStream check failed."""
    if expected_transport == "gamestream":
        if result.get("browser_media_status") != "no offer":
            return "Expected the host to omit a browser media offer"
        game = result.get("gamestream", {})
        for track in ("video", "opus"):
            units = game.get(f"gamestream_{track}_sample_units", "0")
            if not units.isdecimal() or int(units) == 0:
                return f"GameStream delivered no {track} units"
        return None

    if expected_transport is not None:
        if result.get("browser_transport") != expected_transport or result.get("attach_ms") is None:
            return f"Expected an authenticated {expected_transport} media session"
        for track in ("video", "opus"):
            if not result.get(track, {}).get("units", 0):
                return f"{expected_transport} delivered no {track} units"

    if playout and (expected_transport is not None or expect_audio_signal):
        decoded = result.get("playout", {})
        if not (decoded.get("videoDecode") or {}).get("frames") or not decoded.get("audioDecoded"):
            return "Browser playout did not decode both video and Opus"
        if not decoded.get("videoDrawn") or not decoded.get("audioScheduled"):
            return "Browser playout did not draw video and schedule audio"
        if expect_audio_signal and decoded.get("audioOnsetMs") is None:
            return "Browser playout did not observe a nonquiet audio signal"
    return None


def browser_command(args, url):
    binary = args.browser or args.browser_engine
    headless = [] if args.headed else ["--headless"]
    profile = args.profile.resolve()
    if args.browser_engine == "firefox":
        return [binary, *headless, "--no-remote", "--profile", str(profile), *args.browser_arg, url]
    return [
        binary, *headless, "--no-first-run", "--disable-background-networking",
        "--disable-extensions", f"--user-data-dir={profile}",
        *(["--autoplay-policy=no-user-gesture-required"] if args.playout else []),
        *args.browser_arg, url,
    ]


def run(args):
    state = PairedRun(args)
    browser_dir = Path(__file__).resolve().parent

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *unused):
            pass

        def reply(self, status, data, content="application/json"):
            self.send_response(status)
            self.send_header("Content-Type", content)
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            if self.headers.get("Host") != self.server.authority:
                self.send_error(400)
                return
            if self.path == "/":
                self.reply(200, PAGE, "text/html; charset=utf-8")
            elif (self.path == "/paired.mjs" or self.path in TRANSPORT_MODULES
                  or (args.playout and self.path in PLAYOUT_MODULES)):
                self.reply(200, (browser_dir / self.path[1:]).read_bytes(), "text/javascript")
            elif args.gamepad and self.path == "/gamepad.mjs":
                self.reply(200, (browser_dir / "gamepad.mjs").read_bytes(), "text/javascript")
            elif args.command == "sample" and self.path in {
                "/webtransport_control_spike.js", "/webtransport_control_spike_bg.wasm",
            }:
                content = "application/wasm" if self.path.endswith(".wasm") else "text/javascript"
                self.reply(200, (args.bindings / self.path[1:]).read_bytes(), content)
            else:
                self.send_error(404)

        def do_POST(self):
            authorization = self.headers.get("Authorization", "")
            if (self.headers.get("Origin") != self.server.origin
                or self.headers.get("Host") != self.server.authority
                or not authorization.isascii()
                or not secrets.compare_digest(authorization, state.authorization)):
                self.send_error(403)
                return
            try:
                size = int(self.headers.get("Content-Length", 0))
                if not 0 < size <= 4096:
                    self.send_error(400)
                    return
                data = self.rfile.read(size)
                if self.path == "/config":
                    record = {
                        "keyOnly": args.command == "key", "seconds": args.seconds,
                        "playout": args.playout, "videoWorker": args.video_worker,
                        "audioWorklet": args.audio_worklet, "gamepad": args.gamepad,
                        "verifyVideoRepair": args.verify_video_repair,
                        "websocketOnly": args.websocket_only,
                    }
                elif self.path == "/offer" and args.command == "sample" and KEY.fullmatch(data):
                    record = state.offer(data.decode("ascii"))
                elif self.path == "/result":
                    report = json.loads(data)
                    if not isinstance(report, dict):
                        self.send_error(400)
                        return
                    state.report.put_nowait(report)
                    record = {}
                else:
                    self.send_error(404)
                    return
                self.reply(200, json.dumps(record).encode())
            except (ValueError, OSError, queue.Full):
                self.reply(502, b'{"error":"local probe request failed"}')

    with ThreadingHTTPServer(("127.0.0.1", args.port), Handler) as server:
        server.authority = "127.0.0.1:" + str(server.server_port)
        server.origin = "http://" + server.authority
        url = server.origin + "/#" + state.authorization.removeprefix("Bearer ")
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            if args.browser_engine == "firefox":
                args.profile.mkdir(parents=True, exist_ok=True)
            with subprocess.Popen(browser_command(args, url), stdout=subprocess.DEVNULL) as browser:
                try:
                    report = wait_report(state, browser, 90 + args.seconds)
                    result, status = state.finish(report)
                    failure = check_sample(
                        result, args.expect_transport, args.playout, args.expect_audio_signal,
                    )
                    if failure:
                        result["validation_error"] = failure
                    repaired = report.get("video_repair", {}).get("recovered") is True
                    repair_failed = args.verify_video_repair and (
                        report.get("browser_transport") != "quic" or not repaired
                    )
                    if repair_failed:
                        result["validation_error"] = "QUIC did not recover the erased video fragment"
                    print(json.dumps({"origin": server.origin, **result}), flush=True)
                    return status or int(
                        "error" in report or "playout_error" in report or failure is not None or repair_failed
                    )
                finally:
                    browser.terminate()
        finally:
            state.stop()
            server.shutdown()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("key", "sample"))
    parser.add_argument("--profile", type=Path, required=True, help="browser profile that holds the enrolled key")
    parser.add_argument("--port", type=int, default=5173, help="loopback port in the Hermes origin configuration")
    parser.add_argument("--browser-engine", choices=("chromium", "firefox"), default="chromium")
    parser.add_argument("--browser", help="browser executable or test wrapper")
    parser.add_argument("--browser-arg", action="append", default=[])
    parser.add_argument("--probe", type=Path, help="built paired-media executable")
    parser.add_argument("--bindings", type=Path, help="directory containing the wasm-bindgen outputs")
    parser.add_argument("--data-dir", type=Path, help="existing paired Hestia data directory")
    parser.add_argument("--host-id")
    parser.add_argument("--app-id", type=int)
    parser.add_argument("--expect-transport", choices=("quic", "websocket", "gamestream"),
                        help="fail the sample unless this transport delivers both video and Opus")
    parser.add_argument("--websocket-only", action="store_true", help="use the advertised WSS endpoint directly")
    parser.add_argument("--playout", action="store_true", help="decode and schedule browser video and audio")
    parser.add_argument("--expect-audio-signal", action="store_true",
                        help="require a nonquiet signal in the browser playout probe")
    parser.add_argument("--video-worker", action="store_true", help="decode and draw video in a dedicated worker")
    parser.add_argument("--verify-video-repair", action="store_true",
                        help="discard one video fragment and require byte-for-byte repair")
    parser.add_argument("--gamepad", action="store_true", help="request one browser controller on this launch")
    parser.add_argument("--headed", action="store_true", help="show Chromium for a physical controller test")
    parser.add_argument("--audio-worklet", action="store_true", help="render timestamped audio on an AudioWorklet")
    parser.add_argument("--seconds", type=int, default=15)
    parser.add_argument("--bitrate-kbps", type=int, help="requested stream bitrate for a sample")
    args = parser.parse_args()
    if not 1 <= args.port <= 65535 or not 1 <= args.seconds <= 2_147_000:
        parser.error("provide a valid port and a positive capture duration")
    if args.video_worker and not args.playout:
        parser.error("--video-worker requires --playout")
    if args.audio_worklet and not args.playout:
        parser.error("--audio-worklet requires --playout")
    if args.expect_transport is not None and args.command != "sample":
        parser.error("--expect-transport requires sample")
    if args.websocket_only and args.command != "sample":
        parser.error("--websocket-only requires sample")
    if args.playout and args.command != "sample":
        parser.error("--playout requires sample")
    if args.expect_audio_signal and (not args.playout or args.expect_transport == "gamestream"):
        parser.error("--expect-audio-signal requires browser playout")
    if args.verify_video_repair and args.command != "sample":
        parser.error("--verify-video-repair requires sample")
    if args.verify_video_repair and (args.websocket_only or args.expect_transport not in (None, "quic")):
        parser.error("--verify-video-repair requires QUIC")
    if args.gamepad and args.command != "sample":
        parser.error("--gamepad requires sample")
    if args.bitrate_kbps is not None and (
        args.command != "sample" or not 1 <= args.bitrate_kbps <= 0xffff_ffff
    ):
        parser.error("--bitrate-kbps requires sample and a positive bitrate in kbps")
    if args.command == "sample" and any(
        value is None for value in (args.probe, args.bindings, args.data_dir, args.host_id, args.app_id)
    ):
        parser.error("sample requires --probe, --bindings, --data-dir, --host-id, and --app-id")
    try:
        return run(args)
    except (queue.Empty, subprocess.TimeoutExpired):
        parser.exit(1, "The local paired probe timed out.\n")
    except RuntimeError as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    raise SystemExit(main())
