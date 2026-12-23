#!/usr/bin/env python3
"""Compare two paired HTTPS captures made on the same route and host build."""

import argparse
from collections import Counter, defaultdict
import json
import math
from pathlib import Path
from statistics import median

from capture import EXPECTED

REQUEST_PHASES = ("tls_handshake", "http_exchange_reused", "stale_reconnect")


def samples_by_workload(report):
    if report.get("fresh_client_process_each_run") is not True:
        raise ValueError("expected fresh CLI processes for both captures")
    samples = defaultdict(list)
    for run in report["runs"]:
        workload = run["workload"]
        if not run["ok"]:
            raise ValueError(f"{workload} iteration {run['iteration']} did not complete")
        cohort = (workload, run.get("launch_operation", ""))
        if workload == "stream" and cohort[1] not in {"launch", "resume"}:
            raise ValueError("stream capture did not identify launch or resume")
        if workload == "apps":
            total = run.get("artwork_requested")
            if not isinstance(total, int) or total < 1 or run.get("artwork_received") != total:
                raise ValueError("every app-list run must receive all requested artwork")
        samples[cohort].append(run)
    if report.get("stream_only") is True:
        if not samples or any(workload != "stream" for workload, _ in samples):
            raise ValueError("stream-only captures must contain only stream workloads")
    elif ("status", "") not in samples or ("apps", "") not in samples:
        raise ValueError("both captures must include host status and app-list workloads")
    return samples


def metrics(runs, workload):
    timings = defaultdict(list)
    requests = {phase: [] for phase in REQUEST_PHASES}
    for run in runs:
        counts = Counter()
        whole = {}
        for timing in run["timings"]:
            phase = timing.get("phase")
            if phase in REQUEST_PHASES and timing.get("transport") == "https":
                if timing["ok"] or phase == "stale_reconnect":
                    counts[phase] += 1
            if timing["ok"] and "request" not in timing and timing["op"] in EXPECTED[workload]:
                elapsed = timing["elapsed_ms"]
                if timing["op"] in whole or not math.isfinite(elapsed) or elapsed < 0:
                    raise ValueError(f"invalid timing for {timing['op']}")
                whole[timing["op"]] = elapsed
        if counts["tls_handshake"] == 0:
            raise ValueError(f"{workload} has no successful TLS handshake")
        if whole.keys() != EXPECTED[workload]:
            raise ValueError(f"{workload} is missing required timings")
        for operation, elapsed in whole.items():
            timings[operation].append(elapsed)
        for phase in REQUEST_PHASES:
            requests[phase].append(counts[phase])
    return {
        "timing_ms": {
            operation: {
                "median": median(values),
                "p95": sorted(values)[math.ceil(len(values) * 0.95) - 1],
            }
            for operation, values in sorted(timings.items())
        },
        "median_requests": {phase: median(values) for phase, values in requests.items()},
    }


def compare(before, after):
    stream_only = before.get("stream_only") is True
    if stream_only != (after.get("stream_only") is True):
        raise ValueError("captures must use the same workload mode")
    for key in ("route", "host_revision"):
        if before[key] != after[key]:
            raise ValueError(f"captures must have the same {key}")
    baseline = samples_by_workload(before)
    candidate = samples_by_workload(after)
    if baseline.keys() != candidate.keys():
        raise ValueError("captures must have matching workloads and launch/resume cohorts")

    artwork = {}
    if not stream_only:
        artwork_counts = {
            run["artwork_requested"]
            for groups in (baseline, candidate)
            for run in groups[("apps", "")]
        }
        if len(artwork_counts) != 1:
            raise ValueError("the requested artwork count changed across runs")
        artwork["artwork_per_trial"] = artwork_counts.pop()
    groups = []
    for (workload, launch), runs in sorted(baseline.items()):
        other = candidate[(workload, launch)]
        if len(runs) != len(other):
            raise ValueError(f"{workload} has different trial counts")
        groups.append({
            "workload": workload,
            "launch_operation": launch,
            "trials_per_build": len(runs),
            "before": metrics(runs, workload),
            "after": metrics(other, workload),
        })
    return {
        "route": before["route"],
        "host_revision": before["host_revision"],
        "before_client_revision": before["client_revision"],
        "after_client_revision": after["client_revision"],
        "before_rtt_ms": before["rtt_ms"],
        "after_rtt_ms": after["rtt_ms"],
        **artwork,
        "workloads": groups,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    args = parser.parse_args()
    try:
        report = compare(json.loads(args.before.read_text()), json.loads(args.after.read_text()))
    except (OSError, KeyError, ValueError) as error:
        parser.exit(1, f"Cannot compare captures: {error}\n")
    print(json.dumps(report, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
