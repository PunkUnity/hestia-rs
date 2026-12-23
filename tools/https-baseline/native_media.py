#!/usr/bin/env python3
"""Alternate headless GameStream and opt-in WebTransport media samples."""

import argparse
from collections import defaultdict
import json
import math
from pathlib import Path
import re
from statistics import median
import subprocess
import sys

from capture import read_timings


def report_sections(text):
    sections = {}
    fields = {}
    for line in text.splitlines():
        if line.startswith("== "):
            name = line[3:]
            if name.startswith("Log"):
                break
            fields = sections.setdefault(name, {})
        elif line.startswith("  "):
            parts = re.split(r" {2,}", line.strip(), maxsplit=1)
            if len(parts) == 2:
                fields[parts[0]] = parts[1]
            elif ": " in line:
                key, value = line.strip().split(": ", 1)
                fields[key] = value
    return sections


def numeric(fields, name, pattern=r"([0-9]+)"):
    match = re.fullmatch(pattern, fields.get(name, ""))
    return int(match[1]) if match else None


def milliseconds(fields, name):
    match = re.fullmatch(r"([0-9]+(?:\.[0-9]+)?) ms", fields.get(name, ""))
    value = float(match[1]) if match else None
    return value if value is not None and math.isfinite(value) else None


def track_route(game, mirror):
    if mirror:
        return "mixed" if game else "webtransport"
    return "gamestream" if game else "none"


def read_report(text):
    sections = report_sections(text)
    summary = sections.get("Summary", {})
    settings = sections.get("Settings", {})
    launch = sections.get("Launch", {})
    media = sections.get("Media route", {})
    video = sections.get("Video transport and recovery", {})
    audio = sections.get("Audio", {})
    playback = sections.get("Audio playback", {})
    decoder = sections.get("Decoder totals", {})
    game_frames = numeric(media, "GameStream pictures submitted")
    game_packets = numeric(media, "GameStream Opus packets submitted")
    offer = media.get("mirror offer")
    if not media or offer == "GameStream":
        game_frames = numeric(video, "frames forwarded to decoder")
        game_packets = numeric(audio, "packets received")
    mirror_frames = numeric(media, "WebTransport pictures submitted")
    mirror_packets = numeric(media, "WebTransport Opus packets submitted")

    # Copy only validated settings and counters. Display names, endpoints,
    # session URLs, report paths and application logs stay in the local report.
    expected_fields = [
        (settings, "resolution", r"[0-9]+x[0-9]+ @ [0-9]+ fps"),
        (settings, "bitrate", r"[0-9]+ kbps"),
        (settings, "video range", r"SDR|HDR"),
        (settings, "audio", r"Stereo|5\.1|7\.1"),
        (settings, "hardware decoding", r"on|off"),
        (sections.get("Stream", {}), "decoder", r"Decode"),
    ]
    configuration = {}
    for fields, key, pattern in expected_fields:
        value = fields.get(key, "")
        if re.fullmatch(pattern, value):
            configuration[key] = value
    negotiated = sections.get("Negotiated", {})
    for key in ("video protection", "audio protection", "control protection"):
        if negotiated.get(key) in ("AES-GCM", "AES-CBC", "unencrypted"):
            configuration[key] = negotiated[key]
    if re.match(r"^2 ch, 1 streams, 5 ms packets(?:,|$)", negotiated.get("audio", "")):
        configuration["negotiated_audio"] = "stereo_5ms"
    configuration["h264_sdr"] = (
        negotiated.get("video") == "VideoFormat { codec: H264, ten_bit: false, yuv444: false }"
        and configuration.get("video range") == "SDR"
    )
    match = re.fullmatch(r"stopped after ([0-9]+) s", summary.get("Result", ""))
    return {
        "completed_seconds": int(match[1]) if match else None,
        "resumed": {"true": True, "false": False}.get(launch.get("resumed")),
        "configuration": configuration,
        # False when Hermes had no WebTransport listener, None for a sample that didn't ask.
        "webtransport_offered": offer != "GameStream" if offer else None,
        "video_route": track_route(game_frames, mirror_frames),
        "audio_route": track_route(game_packets, mirror_packets),
        "gamestream_pictures": game_frames,
        "webtransport_pictures": mirror_frames,
        "gamestream_opus_packets": game_packets,
        "webtransport_opus_packets": mirror_packets,
        "decoded_pictures": numeric(decoder, "decoded"),
        "decoder_drops": numeric(decoder, "dropped"),
        "decoder_errors": numeric(decoder, "errors"),
        "decoded_opus_packets": numeric(playback, "packets decoded"),
        "audio_decode_errors": numeric(playback, "decode errors"),
        "first_gamestream_opus_ms": milliseconds(media, "first GameStream Opus submitted"),
        "opus_switch_gap_ms": milliseconds(media, "Opus switch gap"),
        "audio_lead_at_video_handoff_ms": milliseconds(media, "Opus resumed before GameStream video"),
        "audio_underrun_ms": numeric(playback, "buffer underruns", r"[0-9]+ \(([0-9]+) ms of silence\)"),
        "audio_skipped_ms": numeric(playback, "buffer skips after bursts", r"[0-9]+ \(([0-9]+) ms skipped\)"),
    }


def capture_sample(command, reports, seconds, timeout):
    try:
        result = subprocess.run(
            command, stdin=subprocess.DEVNULL, capture_output=True,
            text=True, errors="replace", timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return {"error": "cli_timeout"}
    except OSError:
        return {"error": "cli_unavailable"}

    stats = {"exit_code": result.returncode}
    if result.returncode:
        stats["error"] = "cli_failed"
    report_paths = re.findall(r"^report: (.+)$", result.stderr, re.MULTILINE)
    try:
        path = Path(report_paths[-1]).resolve()
        if path.parent != reports.resolve() or not re.fullmatch(r"stream-[0-9]{8}-[0-9]{6}\.txt", path.name):
            return {**stats, "error": "unexpected_report_path"}
        stats.update(read_report(path.read_text(encoding="utf-8")))
    except (IndexError, OSError, UnicodeError):
        stats.setdefault("error", "report_unavailable")
        return stats
    for row in read_timings(result.stderr):
        if row["ok"] and "request" not in row and row["op"] in ("stream_connect", "first_frame_ready"):
            stats[row["op"] + "_ms"] = row["elapsed_ms"]
    if stats.get("error"):
        return stats
    if stats["completed_seconds"] != seconds:
        stats["error"] = "sample_ended_early"
    elif not stats["decoded_pictures"] or not {"first_frame_ready_ms", "stream_connect_ms"} <= stats.keys():
        stats["error"] = "video_decode_or_timing_missing"
    return stats


def supports_webtransport_media(hestia):
    try:
        result = subprocess.run(
            [hestia, "stream", "--help"], stdin=subprocess.DEVNULL, capture_output=True,
            text=True, errors="replace", timeout=10,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return "--webtransport-media" in result.stdout


def pair_error(samples, expect_fallback, play_audio):
    baseline = samples["gamestream"]
    candidate = samples["webtransport"]
    if any(sample.get("error") for sample in samples.values()):
        return "incomplete_sample"
    earlier = baseline["configuration"]
    later = candidate["configuration"]
    mandatory = {
        "resolution", "bitrate", "decoder", "video range", "audio",
        "video protection", "audio protection", "control protection", "negotiated_audio",
    }
    if (
        not mandatory <= earlier.keys()
        or earlier != later
        or not earlier["h264_sdr"]
        or earlier["audio"] != "Stereo"
    ):
        return "stream_settings_or_decoder_differ"
    if baseline["resumed"] is None or baseline["resumed"] != candidate["resumed"]:
        return "launch_and_resume_differ"
    if baseline["video_route"] != "gamestream" or baseline["audio_route"] != "gamestream":
        return "gamestream_baseline_unavailable"
    if play_audio and any(not sample["decoded_opus_packets"] for sample in samples.values()):
        return "audio_decode_unavailable"
    if not candidate["webtransport_offered"]:
        return "webtransport_not_offered"
    routes = [candidate[key] for key in ("video_route", "audio_route")]
    if expect_fallback:
        if "none" in routes or all(route == "webtransport" for route in routes):
            return "gamestream_fallback_unobserved"
    elif routes != ["webtransport", "webtransport"]:
        return "webtransport_media_unavailable"
    return None


def summarize(samples):
    groups = defaultdict(list)
    for pair in samples:
        candidate = pair["webtransport"]
        launch = "resume" if candidate["resumed"] else "launch"
        groups[launch, candidate["video_route"], candidate["audio_route"]].append(pair)
    summary = []
    for (launch, video, audio), pairs in sorted(groups.items()):
        metrics = {}
        for field in ("stream_connect_ms", "first_frame_ready_ms", "decoded_pictures", "audio_underrun_ms"):
            both = [
                (pair["gamestream"][field], pair["webtransport"][field]) for pair in pairs
                if all(run.get(field) is not None for run in pair.values())
            ]
            if both:
                game, mirror = zip(*both)
                metrics[field] = {
                    "pairs": len(both), "gamestream_median": median(game), "candidate_median": median(mirror),
                    "median_paired_delta": median(candidate - baseline for baseline, candidate in both),
                }
        summary.append({
            "launch_operation": launch, "video_route": video, "audio_route": audio,
            "pairs": len(pairs), "metrics": metrics,
        })
    return summary

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", help="paired host ID from hestia list")
    parser.add_argument("app", help="app ID or name")
    parser.add_argument("--data-dir", required=True, type=Path, help="existing paired Hestia data directory")
    parser.add_argument("--hestia", default="hestia", help="CLI built with the webtransport-media feature")
    parser.add_argument("--route", choices=("lan", "wan", "vpn", "impaired-lan"), required=True)
    parser.add_argument("--rtt-ms", type=float, required=True, help="observed RTT in milliseconds")
    parser.add_argument("--client-revision", required=True)
    parser.add_argument("--host-revision", required=True)
    parser.add_argument("--runs", type=int, default=3, help="number of matched pairs")
    parser.add_argument("--seconds", type=int, default=20, help="seconds per sample")
    parser.add_argument("--width", type=int, default=1920, help="requested video width")
    parser.add_argument("--height", type=int, default=1080, help="requested video height")
    parser.add_argument("--fps", type=int, default=60, help="requested frames per second")
    parser.add_argument("--bitrate", type=int, default=6000, help="requested video bitrate in kbps")
    parser.add_argument("--audio", action="store_true", help="play audio and collect decoded PCM and buffer counters")
    parser.add_argument("--quit-after", action="store_true", help="quit the app after each sample for fresh launches")
    parser.add_argument("--expect-fallback", action="store_true", help="require GameStream use in the WebTransport sample")
    args = parser.parse_args()
    if min(args.runs, args.seconds, args.width, args.height, args.fps, args.bitrate) < 1:
        parser.error("--runs, --seconds, --width, --height, --fps, and --bitrate must be positive")
    if not math.isfinite(args.rtt_ms) or args.rtt_ms < 0:
        parser.error("--rtt-ms must be finite and nonnegative")

    if not supports_webtransport_media(args.hestia):
        parser.error("--hestia must be a CLI built with the webtransport-media feature")

    data_dir = args.data_dir.resolve()
    command = [
        args.hestia, "--data-dir", str(data_dir), "--timing", "stream", args.host, args.app,
        "--width", str(args.width), "--height", str(args.height), "--fps", str(args.fps),
        "--seconds", str(args.seconds), "--bitrate", str(args.bitrate),
    ]
    if args.audio:
        command.append("--audio")
    if args.quit_after:
        command.append("--quit")
    routes = ("gamestream", "webtransport")
    trials = []
    for run in range(1, args.runs + 1):
        samples = {}
        for route in routes if run % 2 else reversed(routes):
            print(f"{run}/{args.runs} {route}", file=sys.stderr)
            options = ["--webtransport-media"] if route == "webtransport" else []
            samples[route] = capture_sample(command + options, data_dir / "reports", args.seconds, args.seconds + 60)
        trials.append({"run": run, "samples": samples, "error": pair_error(samples, args.expect_fallback, args.audio)})
    matched = [trial["samples"] for trial in trials if trial["error"] is None]
    json.dump({
        "route": args.route, "rtt_ms": args.rtt_ms,
        "client_revision": args.client_revision, "host_revision": args.host_revision,
        "expect_fallback": args.expect_fallback, "audio_playback": args.audio,
        "seconds": args.seconds, "bitrate_kbps": args.bitrate,
        "width": args.width, "height": args.height, "fps": args.fps,
        "trials": trials, "matched_pairs": len(matched), "summary": summarize(matched),
    }, sys.stdout, indent=2, allow_nan=False)
    print()
    return 0 if len(matched) == args.runs else 1


if __name__ == "__main__":
    raise SystemExit(main())
