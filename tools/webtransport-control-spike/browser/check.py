#!/usr/bin/env python3
"""Run the shared WASM status exchange in Chromium against a loopback fixture."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
from pathlib import Path
import queue
import re
import subprocess
import tempfile
import threading

PAGE = """<!doctype html>
<meta charset="utf-8">
<title>Hestia WebTransport fixture</title>
<canvas width="48" height="32"></canvas>
<script type="module">
import init, { browser_status } from "/webtransport_control_spike.js";
import { createVideoPlayout, decoderConfig } from "/playout.mjs";
import { createAudioProbe } from "/audio.mjs";
import { createRealtimeProbe } from "/realtime.mjs";
import { createWorkerPlayout } from "/worker-playout.mjs";
const [endpoint, pin, video, requestKeyframe, maxPending, opusDescription, opusPacketMs, runRealtime, videoWorker] = CONFIG;
const hash = Uint8Array.from(pin.match(/../g), value => Number.parseInt(value, 16));
async function attempt(label, url, fingerprint, sign, key, frame, feedback = false, audio) {
    let timer;
    try {
        return await Promise.race([
            browser_status(url, fingerprint, sign, key, frame, audio, feedback, video?.[2].startsWith("avc1.") ?? false).then(ready => ready ? "ready" : "denied", () => "rejected"),
            new Promise(resolve => { timer = setTimeout(() => resolve(`timeout waiting for ${label}`), frame ? 12000 : 4000); })
        ]);
    } finally {
        clearTimeout(timer);
    }
}
const algorithm = { name: "ECDSA", namedCurve: "P-256" };
const signatureAlgorithm = { name: "ECDSA", hash: "SHA-256" };
async function signature(key, challenge) {
    return new Uint8Array(await crypto.subtle.sign(signatureAlgorithm, key, challenge));
}
function mediaProbe(canvas, realtime) {
    const [width, height, codec] = video;
    const surface = realtime ? null : canvas.getContext("2d");
    const playout = createVideoPlayout({
        width, height, codec, maxPending,
        draw: frame => surface?.drawImage(frame, 0, 0),
        onFrame: realtime?.video
    });
    return {
        frame(index, timestampUs, bytes, keyframe) {
            realtime?.startClock();
            playout.frame(index, timestampUs, bytes, keyframe);
        },
        async finish() { return { media: await playout.finish() }; }
    };
}
async function check() {
    await init();
    const registered = await crypto.subtle.generateKey(algorithm, false, ["sign", "verify"]);
    let privateExport = "allowed";
    try {
        await crypto.subtle.exportKey("pkcs8", registered.privateKey);
    } catch {
        privateExport = "rejected";
    }
    const raw = new Uint8Array(await crypto.subtle.exportKey("raw", registered.publicKey));
    const publicKey = Array.from(raw, byte => byte.toString(16).padStart(2, "0")).join("");
    const paired = await fetch("/register", { method: "POST", body: publicKey });
    if (!paired.ok) throw new Error("fixture rejected the browser public key");

    const sign = challenge => signature(registered.privateKey, challenge);
    if (video) {
        const canvas = document.querySelector("canvas");
        [canvas.width, canvas.height] = video;
        const supported = await VideoDecoder.isConfigSupported(decoderConfig(...video));
        if (!supported.supported) throw new Error(`WebCodecs does not support ${video[2]}`);
        const visible = runRealtime && !videoWorker ? canvas.getContext("2d") : null;
        const realtime = runRealtime ? await createRealtimeProbe(visible && (frame => visible.drawImage(frame, 0, 0))) : null;
        let media;
        try {
            media = videoWorker ? await createWorkerPlayout(canvas, video[2], maxPending, realtime.anchor) : mediaProbe(canvas, realtime);
            const audio = opusDescription ? await createAudioProbe(opusDescription, opusPacketMs, realtime?.audio) : null;
            const authenticatedMedia = await attempt("authenticated media", endpoint, hash, sign, raw, media.frame, requestKeyframe, audio?.packet);
            if (authenticatedMedia !== "ready") return { privateExport, authenticatedMedia };
            const completed = await media.finish();
            const result = { privateExport, authenticatedMedia, media: completed.media };
            if (audio) result.audio = await audio.finish();
            if (realtime) result.realtime = await realtime.finish(completed.video);
            return result;
        } finally {
            media?.close?.();
            if (realtime) await realtime.close();
        }
    }

    const foreign = await crypto.subtle.generateKey(algorithm, false, ["sign", "verify"]);
    const foreignKey = new Uint8Array(await crypto.subtle.exportKey("raw", foreign.publicKey));
    const signForeign = challenge => signature(foreign.privateKey, challenge);
    const wrong = hash.slice();
    wrong[0] ^= 1;
    let priorSignature;
    const result = {
        privateExport,
        wrongPin: await attempt("wrong pin", endpoint, wrong, sign, raw),
        wrongPath: await attempt("wrong path", new URL("/invalid", endpoint).href, hash, sign, raw),
        wrongKey: await attempt("wrong key", endpoint, hash, signForeign, raw),
        unregisteredKey: await attempt("unregistered key", endpoint, hash, signForeign, foreignKey),
        registeredKey: await attempt("registered key", endpoint, hash, async challenge => {
            priorSignature = await sign(challenge);
            return priorSignature;
        }, raw),
        replay: await attempt("replay", endpoint, hash, async () => priorSignature, raw)
    };
    result.freshChallenge = await attempt("fresh challenge", endpoint, hash, sign, raw);
    return result;
}
const report = await check().catch(error => ({ error: String(error) }));
document.body.textContent = JSON.stringify(report);
await fetch("/result", { method: "POST", body: JSON.stringify(report) });
</script>
"""
ASSETS = {
    "/webtransport_control_spike.js": "text/javascript",
    "/webtransport_control_spike_bg.wasm": "application/wasm",
}


def read_video(path, h264):
    if h264:
        info = json.loads(subprocess.check_output([
            "ffprobe", "-v", "error", "-f", "h264", "-show_streams", "-show_data", "-of", "json", str(path),
        ]))
        stream, = info["streams"]
        sps = re.search(rb"\x00\x00\x01[\x27\x47\x67](.{3})", ffprobe_bytes(stream["extradata"]), re.DOTALL)
        if sps is None:
            raise SystemExit("Expected H.264 SPS for the WebCodecs profile and level")
        video = [stream["width"], stream["height"], "avc1." + sps[1].hex()]
        timestamps = [index * 1_000_000 // 60 for index in range(120)]
    else:
        with path.open("rb") as stream:
            header = stream.read(32)
            timestamps = []
            while frame := stream.read(12):
                if len(frame) != 12:
                    raise SystemExit("Truncated IVF frame header")
                timestamps.append(int.from_bytes(frame[4:12], "little") * 1_000_000 // 60)
                stream.seek(int.from_bytes(frame[:4], "little"), 1)
        if len(header) != 32 or header[:4] != b"DKIF" or len(timestamps) != 120:
            raise SystemExit("Expected an IVF video header")
        video = [int.from_bytes(header[offset:offset + 2], "little") for offset in (12, 14)] + ["vp8"]
    if not (0 < video[0] <= 1920 and 0 < video[1] <= 1080):
        raise SystemExit("Fixture dimensions must be within 1920x1080")
    return video, timestamps


def run(args, fixture, opus_description, opus_packet_ms):
    endpoint, pin = fixture.stdout.readline().split()
    video, timestamps = read_video(args.video, args.h264) if args.video is not None else (None, None)
    report = queue.Queue(maxsize=1)
    registration_lock = threading.Lock()
    registered = False

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format, *details):
            pass

        def do_GET(self):
            if self.path == "/":
                body = PAGE.replace("CONFIG", json.dumps([endpoint, pin, video, args.request_keyframe, args.max_pending, opus_description, opus_packet_ms, args.realtime, args.video_worker])).encode()
                mime = "text/html; charset=utf-8"
            elif self.path in ("/playout.mjs", "/audio.mjs", "/realtime.mjs", "/realtime-video.mjs",
                               "/video-worker.mjs", "/worker-playout.mjs"):
                body = Path(__file__).with_name(self.path[1:]).read_bytes()
                mime = "text/javascript"
            elif self.path in ASSETS:
                body = (args.bindings / self.path[1:]).read_bytes()
                mime = ASSETS[self.path]
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", mime)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            nonlocal registered
            size = int(self.headers.get("Content-Length", 0))
            max_size = 4096 if self.path == "/result" else 130
            if self.headers.get("Origin") != page.removesuffix("/") or not 0 < size <= max_size:
                self.send_error(400)
                return
            data = self.rfile.read(size)
            if self.path == "/register":
                with registration_lock:
                    if registered or len(data) != 130 or any(byte not in b"0123456789abcdef" for byte in data):
                        self.send_error(400)
                        return
                    advertised_port = self.server.server_port
                    if args.reject_browser_origin:
                        advertised_port = 1 if advertised_port != 1 else 2
                    fixture.stdin.write(f"http://127.0.0.1:{advertised_port} {data.decode()}\n")
                    fixture.stdin.flush()
                    registered = True
            elif self.path == "/result":
                report.put_nowait(json.loads(data))
            else:
                self.send_error(404)
                return
            self.send_response(204)
            self.end_headers()

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server, tempfile.TemporaryDirectory() as profile:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        page = f"http://127.0.0.1:{server.server_address[1]}/"
        browser = subprocess.Popen([
            args.browser,
            "--headless",
            "--disable-background-networking",
            "--no-first-run",
            "--disable-extensions",
            f"--user-data-dir={profile}",
            *(["--autoplay-policy=no-user-gesture-required"] if args.realtime else []),
            *args.browser_arg,
            page,
        ], stdout=subprocess.DEVNULL)
        try:
            result = report.get(timeout=20)
            expected = {
                "privateExport": "rejected",
                "wrongPin": "rejected",
                "wrongPath": "rejected",
                "wrongKey": "denied",
                "unregisteredKey": "denied",
                "registeredKey": "ready",
                "replay": "denied",
                "freshChallenge": "ready",
            }
            if args.reject_browser_origin:
                expected = {key: "rejected" for key in expected}
            if args.video is not None:
                expected = {"privateExport": "rejected", "authenticatedMedia": "ready"}
            media = result.pop("media", None)
            audio = result.pop("audio", None)
            realtime = result.pop("realtime", None)
            if result != expected:
                raise SystemExit(f"Unexpected browser result: {result}")
            if args.video is not None:
                skipped = 30 if args.drop_keyframe else 0
                if media is None or media.get("receivedFrames") != 120 - skipped or media.get("skippedFrames") != skipped:
                    raise SystemExit(f"Unexpected browser framing or recovery result: {media}")
                if media["frames"] + media["playoutDrops"] != media["receivedFrames"]:
                    raise SystemExit(f"Invalid browser playout accounting: {media}")
                if args.max_pending is None and media["playoutDrops"] != 0:
                    raise SystemExit(f"Uncapped browser playout dropped frames: {media}")
                if args.max_pending is not None and media["peakPending"] > args.max_pending:
                    raise SystemExit(f"Browser playout exceeded its pending frame limit: {media}")
                for metric in (
                    "firstDrawFromProbeMs", "frameReadyToDecoderOutputP95Ms",
                    "frameReadyToDrawP95Ms", "drawCallP95Ms", "receiveFps", "drawFps", "maxDecodeQueue",
                    "peakPending", "longestDrawGapMs",
                ):
                    value = media.get(metric)
                    if not isinstance(value, (int, float)) or not math.isfinite(value) or value < 0:
                        raise SystemExit(f"Invalid browser media measurement: {media}")
                if args.request_keyframe and media["longestRecoveryGapMs"] >= 350:
                    raise SystemExit(f"Keyframe feedback did not shorten the recovery gap: {media}")
                if media["skippedFrames"] == 0:
                    longest_step = max(second - first for first, second in zip(timestamps, timestamps[1:]))
                    if (
                        media["firstSourceUs"] != timestamps[0]
                        or media["latestSourceUs"] != timestamps[-1]
                        or media["longestSourceGapUs"] != longest_step
                    ):
                        raise SystemExit(f"Video source timing changed in transport: {media}")
                result["media"] = media
            if opus_description is not None:
                gaps = [51, 52] if args.audio_faults else []
                if args.drop_audio_tail:
                    gaps.extend((98, 99))
                packet_frames = opus_packet_ms * 48
                decoded_frames = 100 * packet_frames - int.from_bytes(bytes(opus_description[10:12]), "little")
                leading_frames = args.audio_offset_ms * 48
                rendered_frames = decoded_frames + leading_frames
                if (
                    audio is None
                    or audio["packetCount"] != 100 - len(gaps)
                    or audio["gaps"] != gaps
                    or audio["renderedFrames"] != rendered_frames
                    or audio["decodedFrames"] != decoded_frames - len(gaps) * packet_frames
                    or audio["firstSourceUs"] != args.audio_offset_ms * 1000
                    or audio["leadingFrames"] != leading_frames
                    or audio["largestLeadingSample"] != 0
                    or audio["largestGapSample"] != 0
                    or (args.audio_faults and audio["reorderedPackets"] < 1)
                    or not 0.04 <= audio["rms"] <= 0.14
                    or not 425 <= audio["toneHz"] <= 455
                ):
                    raise SystemExit(f"Unexpected browser Opus render: {audio}")
                result["audio"] = audio
            if args.realtime:
                result["realtime"] = realtime
                source_delta_ms = (audio["firstSourceUs"] - media["firstSourceUs"]) / 1000
                if (
                    realtime is None
                    or realtime["audioMissed"] != 0
                    or realtime["audioScheduled"] != audio["packetCount"]
                    or realtime["videoDrawn"] + realtime["videoDropped"] != media["frames"]
                    or realtime["videoDrawn"] < 1
                    or realtime["peakVideoPending"] > 32
                    or realtime["audioAfterVideoMs"] is None
                    or abs(realtime["audioAfterVideoMs"] - source_delta_ms) > 60
                    or realtime["videoDrawDelayP95Ms"] > 60
                ):
                    print(json.dumps(result))
                    raise SystemExit(f"Unexpected realtime audio/video scheduling: {realtime}")
            print(json.dumps(result))
        finally:
            browser.terminate()
            try:
                browser.wait(timeout=5)
            except subprocess.TimeoutExpired:
                browser.kill()
                browser.wait()
            server.shutdown()


def ffprobe_bytes(dump):
    rows = [line.partition(": ")[2].split("  ", 1)[0] for line in dump.splitlines() if line]
    return bytes.fromhex(" ".join(rows))


def prepare_audio(source, packet_path):
    info = json.loads(subprocess.check_output([
        "ffprobe", "-v", "error", "-select_streams", "a:0", "-show_data",
        "-show_entries", "stream=codec_name,sample_rate,channels,extradata:packet=duration,data",
        "-of", "json", source.resolve(),
    ]))
    stream, = info["streams"]
    if (stream["codec_name"], stream["sample_rate"], stream["channels"]) != ("opus", "48000", 1):
        raise SystemExit("Audio fixture requires 48 kHz mono Opus")
    description = ffprobe_bytes(stream["extradata"])
    samples = info["packets"][:100]
    durations = {sample.get("duration") for sample in samples}
    if len(samples) != 100 or durations not in ({240}, {960}):
        raise SystemExit("Audio fixture requires 100 Opus packets with the same duration of 5 or 20 ms")
    packet_frames, = durations
    with packet_path.open("wb") as packet_file:
        for sample in samples:
            packet = ffprobe_bytes(sample["data"])
            if not 0 < len(packet) <= 1087:
                raise SystemExit("Opus packet exceeds the media datagram budget")
            packet_file.write(len(packet).to_bytes(2, "little"))
            packet_file.write(packet)
    return list(description), packet_frames // 48


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("bindings", type=Path)
    parser.add_argument("--video", type=Path, help="120-frame VP8 IVF or H.264 Annex B sample at 60 fps")
    parser.add_argument("--h264", action="store_true", help="read an Annex B H.264 fixture with AUDs")
    parser.add_argument("--audio", type=Path, help="48 kHz mono Opus tone fixture")
    parser.add_argument("--audio-offset-ms", type=int, default=0, help="audio start offset in source milliseconds")
    parser.add_argument("--audio-faults", action="store_true", help="swap two Opus packets and omit two later packets")
    parser.add_argument("--drop-audio-tail", action="store_true", help="omit the final two Opus packets")
    parser.add_argument("--realtime", action="store_true", help="schedule both tracks using a silent realtime Web Audio clock")
    parser.add_argument("--video-worker", action="store_true", help="decode and draw video on a dedicated worker")
    parser.add_argument("--drop-keyframe", action="store_true", help="omit one fragment from keyframe 30")
    parser.add_argument("--request-keyframe", action="store_true", help="ask for early keyframe recovery")
    parser.add_argument("--max-pending", type=int, choices=range(1, 65), metavar="FRAMES")
    parser.add_argument("--reject-browser-origin", action="store_true", help="test that an unapproved origin is denied")
    parser.add_argument("--browser", default="chromium")
    parser.add_argument("--browser-arg", action="append", default=[])
    args = parser.parse_args()
    if args.reject_browser_origin and args.video is not None:
        parser.error("--reject-browser-origin runs only the status exchange")
    if args.h264 and args.video is None:
        parser.error("--h264 requires --video")
    if args.max_pending is not None and args.video is None:
        parser.error("--max-pending requires --video")
    if args.request_keyframe and not args.drop_keyframe:
        parser.error("--request-keyframe requires --drop-keyframe")
    if args.drop_keyframe and args.video is None:
        parser.error("--drop-keyframe requires --video")
    if not 0 <= args.audio_offset_ms <= 1000:
        parser.error("--audio-offset-ms must be between 0 and 1000")
    if (args.audio_faults or args.drop_audio_tail or args.audio_offset_ms) and args.audio is None:
        parser.error("audio fault injection requires --audio")
    if args.video_worker and not args.realtime:
        parser.error("--video-worker requires --realtime")
    if args.realtime and args.audio is None:
        parser.error("--realtime requires --audio")
    if args.audio is not None and args.video is None:
        parser.error("--audio requires --video")
    command = [args.fixture.resolve()]
    if args.video is not None:
        command.append(args.video.resolve())
        if args.h264:
            command.append("--h264")
        if args.drop_keyframe:
            command.append("--drop-keyframe")
    with tempfile.TemporaryDirectory() as directory:
        opus_description = None
        opus_packet_ms = None
        if args.audio is not None:
            packets = Path(directory) / "opus-packets.bin"
            opus_description, opus_packet_ms = prepare_audio(args.audio, packets)
            command.extend((
                "--audio-packets", packets, "--audio-offset-ms", str(args.audio_offset_ms),
                "--audio-packet-ms", str(opus_packet_ms),
            ))
            if args.audio_faults:
                command.append("--audio-faults")
            if args.drop_audio_tail:
                command.append("--drop-audio-tail")
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as fixture:
            try:
                run(args, fixture, opus_description, opus_packet_ms)
                fixture.stdin.close()
                if fixture.wait(timeout=5) != 0:
                    raise SystemExit("WebTransport fixture exited with an error")
            finally:
                if fixture.poll() is None:
                    fixture.terminate()
                    fixture.wait(timeout=5)

if __name__ == "__main__":
    main()
