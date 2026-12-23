# Capture HTTPS startup baselines

Use a paired Hestia CLI build with release timing enabled. The capture runs
host status and an app list with artwork in fresh client processes. Use the
same host revision, client, and app library across LAN and WAN samples.
Supply the measured RTT for each run.

~~~bash
python3 tools/https-baseline/capture.py YOUR_HOST_ID \
  --route lan --rtt-ms 2 --runs 5 \
  --client-revision CLIENT_REVISION --host-revision HOST_REVISION > lan.json
~~~

Run again on the WAN path with the matching route label and RTT. Use
`--hestia` for an unpacked CLI and `--data-dir` for a separate pairing
directory.

Supply `--app APP` to also stream that app for five seconds at 1080p60
and count frames. Add `--stream-only` to collect just that workload when
you need RTSP and first-frame timings separately from status and artwork.
Compare two stream-only captures, or two captures with the default status
and artwork workloads. The report records whether the paired request launched
or resumed the app. To collect repeated fresh launches, start with the
test app stopped and add `--quit-after`. First-frame timing measures when
video is ready for decoding. Stream samples include address resolution,
TCP connection time including any refusal backoff, RTSP request and reply
time, and decoder preparation. A timed-out run keeps the measurements
recorded before the timeout.

The JSON keeps request phases and counts, individual run status, and
median and p95 timings. It omits console output, host addresses, and app
names. The command returns a failure status when a run produces missing
or unsuccessful timing data, while keeping the collected samples.

~~~bash
cd tools/https-baseline
python3 -m unittest -v
~~~

## Compare two CLI builds

Supply both CLI paths and their revisions to alternate builds within each
workload on the same paired host and route.

~~~bash
python3 tools/https-baseline/capture.py YOUR_HOST_ID \
  --hestia ./hestia-after --client-revision AFTER_REVISION \
  --baseline-hestia ./hestia-before --baseline-client-revision BEFORE_REVISION \
  --data-dir "PROFILE_DIR" --host-revision HOST_REVISION \
  --route lan --rtt-ms 2 --runs 6 > lan-matched.json
~~~

Use the paired data directory from the CLI's identity command or set
`HESTIA_DATA_DIR`. Each build uses its own temporary copy of the pairing
and stream settings.

The first iteration runs the baseline before the candidate for each
workload. The second reverses that order. The report includes each
build's raw samples, workload median and p95, and per-workload median TLS
handshakes, reused HTTP exchanges, and stale reconnects. Use a fresh app
launch on every trial with `--quit-after`, or leave the app running for a
resume comparison.

Both captures remain in the report if a workload fails or the artwork
coverage or launch/resume cohorts differ. The command exits with a
comparison error in that case. To compare two separate single-build
reports from the same route and host revision, run
`python3 tools/https-baseline/compare.py before.json after.json`.

## Compare native media on the same route

Build the CLI with `--features webtransport-media` and pair it with a
[WebTransport-enabled Hermes build](https://github.com/Open-Pantheon/Hermes/blob/main/docs/building.md#experimental-hestia-webtransport).
Set `hestia_webtransport_port` on the host to a free UDP port, open that
port in its firewall, and restart Hermes. The default of 0 leaves the
listener off.

The CLI uses the device settings in the data directory's `settings.json`
and ignores per-host profiles. With Hestia closed, create the file with the
object below, or set these four keys in the existing object. Requiring
encryption is part of the release comparison in #33. Confirm that both
samples report AES-GCM video protection.

~~~json
{
  "codec": "h264",
  "video_range": "sdr",
  "audio": "stereo",
  "media_encryption": "require"
}
~~~

Use the same client, host, app, bitrate, and continuous motion on each
path. The capture defaults to 1920×1080 at 60 fps. Set `--width`,
`--height`, and `--fps` for a different test profile.

~~~bash
python3 tools/https-baseline/native_media.py HOST_ID APP_ID \
  --hestia /path/to/hestia --data-dir /path/to/paired-profile \
  --route lan --rtt-ms 2 --client-revision CLIENT_REV --host-revision HOST_REV \
  --runs 3 --seconds 20 --bitrate 6000 > native-lan.json
~~~

Repeat over the internet with `--route wan` and that route's measured RTT.
Hermes does not map the WebTransport port with UPnP, so forward it by hand
and allow direct Internet connections for the paired device. `--route` only
labels the results.

The tool starts a fresh CLI process for each sample and alternates which
transport runs first. Use a test app that is already running for resume
samples. To collect fresh launches, begin with the app stopped and pass
`--quit-after`. Add `--audio` to play audio on the client and include
decoder and buffer counters.

The report retains every attempt, including early exits and mixed routes.
It calculates paired deltas only when the baseline and candidate use the
same settings and launch mode and the candidate delivers video and audio
over WebTransport. Use `--expect-fallback` for a blocked UDP run and block
only the `hestia_webtransport_port` UDP port, since GameStream media also
uses UDP. That comparison requires a WebTransport offer from the host and
GameStream delivery in the candidate, and groups partial and full fallback
by the observed video and audio routes. The sample includes the first
GameStream Opus submission from launch, the gap from the last WebTransport
Opus packet to that first GameStream packet, and audio's lead over the
GameStream video handoff when the CLI measures those timings. The command
exits with status 1 when any pair fails its checks.

These measurements cover CLI first-frame readiness, frame decode, and
optional audio playback buffers. Physical presentation and input-to-display
measurements require a separate playback run. The JSON contains selected
counters and settings. The CLI keeps its 20 newest reports in the data
directory, two for each pair.
