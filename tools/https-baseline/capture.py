#!/usr/bin/env python3
"""Collect Hestia CLI startup timings from a paired host."""

import argparse
from collections import defaultdict
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys
import tempfile
import time

TIMING = re.compile(
    r"^\[[^\]]*\s(?:DEBUG|TRACE)\s+hestia_timing\]\s+"
    r"(?:request=(?P<request>\d+) )?"
    r"op=(?P<op>[a-z_]+)"
    r"(?: transport=(?P<transport>[a-z_]+) phase=(?P<phase>[a-z_]+))?"
    r" elapsed_ms=(?P<elapsed_ms>\d+(?:\.\d+)?)"
    r"(?: finished_ms=(?P<finished_ms>\d+(?:\.\d+)?))?"
    r" ok=(?P<ok>true|false)\s*$"
)
EXPECTED = {
    "status": {"host_check"},
    "apps": {"app_list", "artwork_batch"},
    "stream": {"stream_connect", "first_frame_ready"},
}


def read_timings(stderr):
    entries = []
    for line in stderr.splitlines():
        match = TIMING.search(line)
        if match is None:
            continue
        row = {key: value for key, value in match.groupdict().items() if value is not None}
        row["ok"] = row["ok"] == "true"
        row["elapsed_ms"] = float(row["elapsed_ms"])
        if "request" in row:
            if "phase" not in row or "finished_ms" not in row:
                continue
            row["request"] = int(row["request"])
            row["finished_ms"] = float(row["finished_ms"])
        if not math.isfinite(row["elapsed_ms"]) or not math.isfinite(row.get("finished_ms", 0)):
            continue
        entries.append(row)
    return entries


def capture(cli, workload, args, timeout):
    started = time.monotonic()
    try:
        result = subprocess.run(
            [*cli, *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, errors="replace", timeout=timeout,
        )
    except subprocess.TimeoutExpired as error:
        stderr = error.stderr or ""
        if isinstance(stderr, bytes):
            stderr = stderr.decode("utf-8", errors="replace")
        return {"workload": workload, "ok": False, "error": "timeout", "timings": read_timings(stderr)}
    except OSError:
        return {"workload": workload, "ok": False, "error": "cli_unavailable", "timings": []}
    measurements = read_timings(result.stderr)
    successful = {row["op"] for row in measurements if row["ok"] and "request" not in row}
    row = {
        "workload": workload,
        "ok": result.returncode == 0 and EXPECTED[workload] <= successful,
        "returncode": result.returncode,
        "process_ms": round((time.monotonic() - started) * 1000, 3),
        "timings": measurements,
    }
    if missing := EXPECTED[workload] - successful:
        row["missing_timings"] = sorted(missing)
    if workload == "status":
        fields = {}
        for line in result.stdout.splitlines():
            key, _, value = line.strip().partition(":")
            if key in {"online", "paired"}:
                fields[key] = value.strip() == "yes"
        row["online"] = fields.get("online", False)
        row["paired"] = fields.get("paired", False)
        row["ok"] = row["ok"] and row["online"] and row["paired"]
    if workload == "apps":
        artwork = re.search(r"^Artwork received: (\d+)/(\d+)$", result.stdout, re.MULTILINE)
        if artwork is not None:
            row["artwork_received"], row["artwork_requested"] = map(int, artwork.groups())
    if workload == "stream":
        requests = [
            event["op"] for event in measurements
            if event.get("phase") == "total" and event["ok"] and event["op"] in {"launch", "resume"}
        ]
        row["launch_operation"] = requests[-1] if requests else "unknown"
    return row


def summarize(runs):
    values = defaultdict(list)
    for run in runs:
        if not run["ok"]:
            continue
        for timing in run["timings"]:
            if timing["ok"]:
                group = (
                    run["workload"], run.get("launch_operation", ""), timing["op"],
                    timing.get("transport", ""), timing.get("phase", ""),
                )
                values[group].append(timing["elapsed_ms"])
    combined = []
    for (workload, launch, op, transport, phase), samples in sorted(values.items()):
        samples.sort()
        combined.append({
            "workload": workload, "launch_operation": launch, "op": op, "transport": transport, "phase": phase,
            "samples": len(samples),
            "median_ms": statistics.median(samples),
            "p95_ms": samples[math.ceil(0.95 * len(samples)) - 1],
        })
    return combined


def stage_profiles(source, destination, clients):
    files = {name: (source / name).read_bytes() for name in ("identity.json", "hosts.json")}
    for name in ("settings.json", "profiles.json"):
        try:
            files[name] = (source / name).read_bytes()
        except FileNotFoundError:
            pass
    for label, cli in clients.items():
        profile = destination / label
        profile.mkdir(mode=0o700)
        for name, data in files.items():
            path = profile / name
            path.write_bytes(data)
            path.chmod(0o600)
        cli.extend(("--data-dir", str(profile)))


def collect(clients, workloads, runs, timeout):
    captures = {label: [] for label in clients}
    labels = list(clients)
    for iteration in range(1, runs + 1):
        order = labels if iteration % 2 else labels[::-1]
        for workload, command in workloads:
            for label in order:
                suffix = f" ({label})" if len(labels) > 1 else ""
                print(f"{iteration}/{runs} {workload}{suffix}", file=sys.stderr)
                run = capture(clients[label], workload, command, timeout)
                captures[label].append({"iteration": iteration, **run})
    return captures


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", help="paired host ID from hestia list")
    parser.add_argument("--hestia", default="hestia", help="Hestia CLI executable")
    parser.add_argument("--baseline-hestia", help="alternate samples with this reference Hestia CLI")
    parser.add_argument("--baseline-client-revision", help="revision of the reference CLI")
    parser.add_argument("--data-dir", type=Path, help="Hestia data directory, if different from the default")
    parser.add_argument("--route", choices=("lan", "wan", "vpn", "impaired-lan"), required=True)
    parser.add_argument("--rtt-ms", type=float, required=True, help="observed RTT in milliseconds")
    parser.add_argument("--client-revision", required=True)
    parser.add_argument("--host-revision", required=True)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--timeout", type=float, default=45)
    parser.add_argument("--app", help="opt in to launch/resume timing for this app")
    parser.add_argument("--stream-only", action="store_true", help="capture stream timing without status or artwork")
    parser.add_argument("--quit-after", action="store_true", help="quit the named app after each stream sample")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    if not math.isfinite(args.rtt_ms) or args.rtt_ms < 0:
        parser.error("--rtt-ms must be finite and nonnegative")
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be finite and positive")
    if args.stream_only and args.app is None:
        parser.error("--stream-only requires --app")
    if args.quit_after and args.app is None:
        parser.error("--quit-after requires --app")
    if (args.baseline_hestia is None) != (args.baseline_client_revision is None):
        parser.error("--baseline-hestia and --baseline-client-revision are required together")

    paired_data_dir = args.data_dir
    if args.baseline_hestia is not None and paired_data_dir is None:
        if data_dir := os.environ.get("HESTIA_DATA_DIR"):
            paired_data_dir = Path(data_dir)
        else:
            parser.error("--data-dir or HESTIA_DATA_DIR is required to copy the paired profile for both builds")

    builds = {"candidate": (args.hestia, args.client_revision)}
    if args.baseline_hestia is not None:
        builds = {
            "baseline": (args.baseline_hestia, args.baseline_client_revision),
            **builds,
        }
    clients = {}
    versions = {}
    for label, (binary, _) in builds.items():
        try:
            versions[label] = subprocess.check_output([binary, "--version"], text=True, timeout=args.timeout).strip()
        except (OSError, subprocess.SubprocessError) as error:
            parser.exit(1, f"Hestia {label} CLI version check failed: {error}\n")
        clients[label] = [binary, "--timing"]
    workloads = []
    if not args.stream_only:
        workloads.extend([
            ("status", ["status", args.host]),
            ("apps", ["apps", args.host, "--artwork"]),
        ])
    if args.app is not None:
        stream = [
            "stream", args.host, args.app, "--width", "1920", "--height", "1080",
            "--fps", "60", "--seconds", "5", "--count",
        ]
        if args.quit_after:
            stream.append("--quit")
        workloads.append(("stream", stream))

    if args.baseline_hestia is not None:
        with tempfile.TemporaryDirectory(prefix="hestia-https-capture-") as directory:
            try:
                stage_profiles(paired_data_dir, Path(directory), clients)
            except OSError as error:
                parser.exit(1, f"Cannot stage paired profiles: {error}\n")
            captures = collect(clients, workloads, args.runs, args.timeout)
    else:
        if args.data_dir is not None:
            clients["candidate"].extend(("--data-dir", str(args.data_dir)))
        captures = collect(clients, workloads, args.runs, args.timeout)
    reports = {
        label: {
            "client_version": versions[label],
            "client_revision": revision,
            "host_revision": args.host_revision,
            "route": args.route,
            "rtt_ms": args.rtt_ms,
            "fresh_client_process_each_run": True,
            "runs": captures[label],
            "summary": summarize(captures[label]),
        }
        for label, (_, revision) in builds.items()
    }
    if args.stream_only:
        for report in reports.values():
            report["stream_only"] = True
    report = reports["candidate"]
    if "baseline" in reports:
        from compare import compare

        report["baseline"] = reports["baseline"]
        report["build_order"] = "alternating-by-iteration"
        report["isolated_paired_profiles"] = True
        try:
            report["comparison"] = compare(reports["baseline"], report)
        except ValueError as error:
            report["comparison_error"] = str(error)
            print(f"Cannot compare captures: {error}", file=sys.stderr)

    json.dump(report, sys.stdout, indent=2, allow_nan=False)
    print()
    complete = all(run["ok"] for runs in captures.values() for run in runs)
    return 0 if complete and "comparison_error" not in report else 1


if __name__ == "__main__":
    raise SystemExit(main())
