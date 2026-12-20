# Paired WebTransport control spike

This standalone tool exercises the first read-only control exchange proposed in
[Hestia #33](https://github.com/Open-Pantheon/hestia/issues/33). It uses HTTP/3
WebTransport over Quinn and rustls with the ring provider. The fixture uses the
reusable listener and status client in [hestia-webtransport](../../crates/hestia-webtransport/README.md).
It binds only to IPv4 or IPv6 loopback. The production applications do not
depend on this tool.

Run from the repository root:

~~~sh
cargo run --locked --manifest-path tools/webtransport-control-spike/Cargo.toml
RUSTFLAGS="--cfg=web_sys_unstable_apis" cargo check --locked --lib --target wasm32-unknown-unknown \
  --manifest-path tools/webtransport-control-spike/Cargo.toml
~~~

The first command creates temporary identities using Hestia's existing
certificate format. The native client uses the same pinned-host verifier as
GameStream. Quinn negotiates the connection using mutual TLS. The server checks
the authenticated peer against a fixture pairing registry on every status
request. The tool checks that the paired client receives a status response,
the wrong host pin and an unpaired certificate are rejected, the wrong
WebTransport path returns 404, and pairing changes take effect without a listener
restart. Changing route permissions and revoking the client also affect requests
on an existing session.

The second command checks that the bounded status exchange also compiles against
the browser WebTransport backend. It requires the Rust WASM standard library.
The wire bytes in the spike are a fixture and may change before the protocol
is published.

## Verify the WASM status exchange in Chromium

From this tool's directory, use a Rust toolchain with the WASM standard library
and the version of `wasm-bindgen-cli` recorded for `wasm-bindgen` in `Cargo.lock`.

~~~sh
cargo build --locked --bin browser-status-fixture
RUSTFLAGS="--cfg=web_sys_unstable_apis" cargo build --locked --lib --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir target/browser \
  target/wasm32-unknown-unknown/debug/webtransport_control_spike.wasm
python3 browser/check.py target/debug/browser-status-fixture target/browser
~~~

The fixture creates a one-hour P-256 certificate and binds to a dynamic IPv4
loopback port. The browser uses the advertised SHA-256 certificate hash and
runs the same status exchange as the native client. It must reject a wrong
hash and wrong path, then receive the ready response. The fixture uses a
random per-run endpoint.

The browser generates a non-extractable P-256 key with Web Crypto. The
loopback runner supplies its origin and approved public key to the shared
browser admission code. Each session signs a fresh challenge that includes
the pinned host certificate hash. The runner checks private-key export,
wrong signatures, unregistered keys, replay, and a later fresh signature.

Exercise the origin check with the same browser and a different approved
origin in the fixture configuration.

~~~sh
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --reject-browser-origin
~~~

The Chromium status fixture runs the dedicated browser listener. Use
`cargo test --locked --test browser_listener` to verify capacity, revocation,
and rebind with a new certificate. Hermes must start the listener, approve
and persist enrolled public keys, enforce current access policy, and deliver
and rotate the browser TLS identity. The native paired listener authenticates
its own sessions with the GameStream client certificate.

To sample controller arrival with and without media, run the opt-in
loopback benchmark from the repository root. It exercises the same
load on a direct socket and through a relay that holds each packet for
50 ms in each direction. It also compares CUBIC and BBR with a 12 Mbps
host downlink and a 40 ms queue limit. The report measures from each
client write to the host's controller queue poll.

```sh
cargo test --locked --manifest-path tools/webtransport-control-spike/Cargo.toml \
  --features software-decode --test browser_listener \
  gamepad_timing_with_and_without_media -- --ignored --nocapture
```

## Verify browser video over datagrams

After building the Chromium fixture and WASM bindings, generate a small
synthetic 1080p VP8 clip and run the same check with video enabled.

~~~sh
ffmpeg -hide_banner -loglevel error -f lavfi -i 'testsrc=size=1920x1080:rate=60' -t 2 \
  -c:v libvpx -pix_fmt yuv420p -deadline realtime -lag-in-frames 0 \
  -crf 40 -b:v 1500k -g 30 -f ivf target/browser-motion.ivf
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-motion.ivf
~~~

An authenticated browser session requests media over a reliable stream. The
fixture paces encoded frames at 60 fps. Frames that exceed the 1,100-byte
datagram budget are split into fragments and reassembled in WASM before
WebCodecs receives them. The assembler tolerates reordering and duplicate
fragments within its four-frame receive window. Each frame is limited to 2 MiB.
The normal fixture run expects all 120 frames. After a frame gap moves past
the receive window, the browser waits for the next complete VP8 keyframe before
passing frames to the decoder again.

The runner reports completed frame arrival and canvas draw rates, p95 from
completed assembly to decoder output and the canvas draw call, p95 duration of
the draw call, and peak WebCodecs decode queue size. The first-draw timing
starts when the browser begins the authenticated media probe. The metrics
cover loopback and browser processing.

Run the same check with an intentionally incomplete keyframe.

~~~sh
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-motion.ivf --drop-keyframe
~~~

The fixture omits one fragment of the keyframe at index 30. With the documented
30-frame keyframe spacing, Chromium resumes at index 60 and draws 90 frames.
The reported recovery gap is measured between the last completed frame before
the loss and the first completed keyframe after it. The receiver uses the
frame window for this test. Production time-based deadlines, keyframe feedback,
audio, and real-network testing remain separate work.

To test keyframe feedback, add the request flag to the loss run.

~~~sh
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-motion.ivf --drop-keyframe --request-keyframe
~~~

The receiver sends one reliable request when a gap crosses the receive window.
The prerecorded sender advances to its next complete keyframe and resumes
pacing. A live sender would ask its encoder for a new keyframe. This fixture
measures the feedback and recovery exchange with a keyframe already available.

## Check the audio and video source timeline

The media datagrams carry session-relative source timestamps in microseconds.
All fragments of a video frame must have the same source timestamp. The
browser sends the received video timestamps to WebCodecs and places Opus
samples at their source offset, with explicit silence for leading audio
and lost packets.

To verify a nonuniform video cadence, generate a clip with an extra four
frame periods before frame 60, then give audio a 120 ms source offset.

~~~sh
ffmpeg -hide_banner -loglevel error -f lavfi -i 'testsrc=size=1920x1080:rate=60' \
  -frames:v 120 -vf 'setpts=PTS+4*gte(N\,60)' -fps_mode passthrough \
  -c:v libvpx -pix_fmt yuv420p -deadline realtime -lag-in-frames 0 \
  -crf 40 -b:v 1500k -g 30 -f ivf target/browser-variable.ivf
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-variable.ivf --audio target/browser-tone.opus \
  --audio-offset-ms 120 --audio-faults --drop-audio-tail
~~~

The probe checks an 83.333 ms video timestamp step and 5,760 leading silent
audio samples at 48 kHz while preserving the injected loss intervals. This
checks the source timeline. Physical audio and display synchronization
require a separate realtime measurement.

## Verify Annex B H.264 in WebCodecs

Use a 60 fps low-delay fixture with an access-unit delimiter on each picture
and repeated parameter sets on IDR pictures. The harness reads the WebCodecs
profile and level from the SPS. The WASM receiver identifies IDR access units
for both recovery and decoder submission.

~~~sh
ffmpeg -hide_banner -loglevel error -f lavfi -i 'testsrc=size=1920x1080:rate=60' \
  -frames:v 120 -c:v libx264 -threads 2 -preset ultrafast -tune zerolatency \
  -x264-params 'aud=1:repeat-headers=1:keyint=30:min-keyint=30:scenecut=0' \
  -pix_fmt yuv420p -f h264 target/browser-motion.h264
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-motion.h264 --h264
~~~

Append `--drop-keyframe` to omit a fragment at frame 30. To measure keyframe
feedback separately, generate the clip at 320×180 with `testsrc2` and add
`--request-keyframe`. Pass `--audio` to run the video alongside Opus. The
H.264 fixture uses the same encoded video format as the paired Hermes probe.

## Schedule both browser tracks on a realtime audio clock

Use a small clip to exercise the browser scheduler independently of full-size
software decode pressure. The command uses a 120 ms audio source offset
and covers interior and trailing audio loss.

~~~sh
ffmpeg -hide_banner -loglevel error -f lavfi -i 'testsrc=size=48x32:rate=60' \
  -frames:v 120 -vf 'setpts=PTS+4*gte(N\,60)' -fps_mode passthrough \
  -c:v libvpx -pix_fmt yuv420p -deadline realtime -lag-in-frames 0 \
  -crf 42 -b:v 32k -g 30 -f ivf target/browser-realtime.ivf
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-realtime.ivf --audio target/browser-tone.opus \
  --audio-offset-ms 120 --audio-faults --drop-audio-tail --realtime
~~~

The realtime mode uses a silent Web Audio sink and a 250 ms startup buffer.
Audio buffers start at their source positions on that clock. Browser animation
callbacks present the latest due video frame and discard older due frames.
The runner reports observed tone onset in the audio graph relative to the
first canvas draw, scheduled and late audio blocks, and discarded video
frames. In realtime mode, `media.frames` counts decoder handoffs and
`realtime.videoDrawn` counts canvas draws. The realtime draw delay starts at
the frame's scheduled time and ends at the canvas draw call. Physical speaker
and display timing remains a separate test.

Append `--video-worker` to run WebCodecs and the canvas on a dedicated
worker using `OffscreenCanvas`. The main thread receives WebTransport data
and schedules Web Audio in both modes. The worker receives a correlated
sample of the audio and monotonic clocks with each encoded video frame.
Compare the two modes using identical input, packet duration, and browser
flags. Failed realtime checks print the measurements and exit nonzero.

## Compare bounded browser playout

Use the same source clip and Chromium configuration for the uncapped run
and the optional pending-frame cap.

~~~sh
node --test browser/playout.test.mjs
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-motion.ivf --max-pending 4
~~~

Pending frames include submitted frames that have yet to be drawn. At the
limit, the browser skips dependent frames until it receives a keyframe. A
keyframe can replace stale pending work if the queue is still full. The
runner reports playout drops separately from frames skipped during transport
recovery, along with peak pending frames and the longest gap between draws.
The default retains every complete frame for comparison.

## Verify Opus alongside browser video

Use FFmpeg to generate a two-second 440 Hz tone. The runner uses FFprobe to
pass the Opus configuration and the first 100 complete 5 ms or 20 ms packets
to the fixture. Use `-frame_duration 5` in the FFmpeg command to exercise
the packet duration used by Hermes stereo streams.

~~~sh
ffmpeg -hide_banner -loglevel error -f lavfi \
  -i 'sine=frequency=440:sample_rate=48000' -t 2 \
  -c:a libopus -frame_duration 20 -application lowdelay -b:a 48k target/browser-tone.opus
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-motion.ivf --audio target/browser-tone.opus
~~~

The sender uses separate packet kinds for video fragments and Opus on the same
WebTransport session. Chromium decodes Opus with WebCodecs and renders it via
an offline Web Audio context. The runner checks packet count, decoded sample
count, RMS amplitude, and tone frequency. It also runs the existing video
checks. Live speaker output, audio loss concealment and jitter buffering, and
audio/video synchronization still need separate tests.

Run the same audio/video probe with packet reordering and loss.

~~~sh
python3 browser/check.py target/debug/browser-status-fixture target/browser \
  --video target/browser-motion.ivf --audio target/browser-tone.opus --audio-faults
~~~

The sender transmits audio packet 25 before packet 24 and omits packets 51 and
52. The eight-slot receiver reorders packets and releases a missing interval
once media is three packet intervals ahead. The browser renders explicit
silence at the lost packet positions, using the wire sequence to place
decoded audio. The runner checks that both gaps stay silent for the packet duration and that
the rendered track maintains its original sample count.

A reliable end marker carries the audio stream's exclusive final sequence.
The browser allows 60 ms for trailing datagrams before filling missing
intervals. To test the tail, add `--drop-audio-tail` to omit packets 98 and 99.
It can be combined with `--audio-faults` to test interior and trailing loss in
one session. Live audio jitter buffering and concealment remain separate work.

## Verify native Opus concealment

Run the following native test with libopus available through the system
development package or the bundled build's CMake toolchain.

~~~sh
cargo test --locked --test native_opus
~~~

The loopback test sends stereo Opus over WebTransport with deliberate
reordering, interior loss, and tail loss. The shared reorder buffer delivers
ordered packets and identifies missing intervals. The same libopus
multistream decoder interface used by the Linux client conceals missing
packets and emits the expected number of samples.

## Compare the native video decode with the source

Use the same 120-frame 1080p IVF sample generated for Chromium. The native
test receives it over a pinned loopback WebTransport session and reassembles
the frames with the shared receiver. It compares FFmpeg's decoded frame hashes
against a direct decode of the original sample.

~~~sh
HESTIA_WT_VIDEO_FIXTURE="$PWD/target/browser-motion.ivf" \
  cargo test --locked --test native_video -- --ignored --nocapture
~~~

The test reports time from the native receive loop to the first completed
frame, total reception time, and duration of the offline FFmpeg comparison.
These timings cover the fixture and exclude live capture and display.

## Probe a paired Hermes host

Run the opt-in status probe with the Hestia data directory and the host ID from
`hestia list`. Use a Hermes build with the WebTransport adapter and set
`hestia_webtransport_port` to enable the UDP listener.

~~~sh
cargo run --locked --manifest-path tools/webtransport-control-spike/Cargo.toml \
  --bin paired-status -- "$HESTIA_DATA_DIR" HOST_ID
~~~

The probe uses the existing paired identity and host certificate. It times
paired HTTPS discovery, then gives the WebTransport exchange 750 ms. If the
endpoint is missing or does not return ready, it checks the host through the
ordinary GameStream status path. This command does not launch an app.

Use the lockfile. WebTransport Quinn 0.14.0 expects the rind-rustls 0.23.3
provider API used in its own lockfile. Resolving to 0.23.5 caused a compile
failure. This tool passes Quinn's rustls configuration to WebTransport.

The [QUIC media spike](../quic-media-spike/README.md) covers datagrams and
migration. The opt-in Hermes endpoint checks live pairing and advertises itself over
paired HTTPS. Playback, WAN performance, browser access, and Android resource
use still need validation.

## Observe the media mirror during a GameStream launch

Use a paired Hestia data directory, a host ID from `hestia list`, and an app ID
from `hestia apps HOST_ID`. Enable the optional media mirror on the Hermes
build and set `hestia_webtransport_port`. The probe launches or resumes the
selected app at 1920×1080, 60 fps, H.264 SDR, and stereo. The optional number
after the app ID sets the observation length after GameStream connects. It
defaults to five seconds. Append `--bitrate-kbps 6000` to request 6 Mbps for a constrained
link. With no override, the probe uses the saved Hestia bitrate. The probe
reports `requested_bitrate_kbps` and `stream_bitrate_kbps`. The latter is the
GameStream configuration selected by the client. Use the sender and receiver
reports to measure the actual rate.

~~~sh
cargo run --locked --manifest-path tools/webtransport-control-spike/Cargo.toml \
  --bin paired-media -- "$HESTIA_DATA_DIR" HOST_ID APP_ID 5
~~~

Both connections start from the same launch response. The WebTransport attach
uses the authenticated HTTPS peer and has a 750 ms budget. GameStream starts
independently and can carry the stream when the host omits an offer, denies
the claim, or UDP is blocked. The probe stops the stream at the end of the
observation and leaves the app running.

The output gives each path's first encoded frame and Opus packet from the
same pre-launch clock, payload counts and bytes, and the first observed
WebTransport source timestamps. It also reports whether either path closed
before the end of the sample. These are receive timings before decoding or
presentation. The mirror adds a second sender to this run, so its result
describes parallel delivery.

The `steady_window_ms` sample begins when GameStream connects. The four
media tracks report units, payload bytes, and receive gaps over that same
interval. The native mirror counts video from a complete keyframe and
retries a keyframe request while recovery is pending. It reorders Opus
with the shared live buffer and counts missing intervals reported by
that buffer.
`sample_start_to_first_ms` and `sample_last_to_end_ms` show the edges of
the sample. Gap percentiles round up to 1 ms and use a final bucket for
1,000 ms and longer. The maximum and counts of gaps at least 50 and 100 ms
come from the measured intervals. A track with no received units has no
edge or gap times. These metrics describe delivery cadence before decode.

### Verify native H.264 and Opus decode

Use the optional software-decode feature to decode the same live sample from
both native transports. Hestia's OpenH264 worker handles video and libopus
decodes audio. Build in release mode for timing measurements.

~~~sh
cargo run --release --locked --manifest-path tools/webtransport-control-spike/Cargo.toml \
  --features software-decode --bin paired-media -- "$HESTIA_DATA_DIR" HOST_ID APP_ID 5
~~~

The report includes decoded pictures, video decoder drops, decoded Opus
packets, PCM frames and errors for each path. It counts an Opus packet as
nonquiet when at least one decoded sample reaches -80 dBFS. The sample includes
startup and uses a headless presenter. It never saves or plays the decoded
audio. Run a separate count-only sample to measure transport cadence with the
decoder work disabled.

### Exercise one decoder pair with GameStream fallback

Add `--failover` to the native software-decode invocation. Once WebTransport
delivers a keyframe, the probe feeds its H.264 and stereo Opus into one decoder
pair. During an unavailable offer or a 250 ms video stall, it takes the next
GameStream keyframe. Once mirrored video has played and fallback begins,
healthy WebTransport Opus can continue while video waits. If mirror Opus has
been silent for at least 120 ms, the next GameStream Opus packet switches
audio early and resets the decoder. Each track keeps GameStream once it
switches.

Both receivers stay active, so the fixture consumes bandwidth on both routes.
The report counts units submitted from each route, decoded H.264 pictures and
Opus packets, and the gap between the last WebTransport and first GameStream
submission for each track. The gap measures decoder input timing. The probe
also reports how early the first GameStream Opus submission was relative to
the video keyframe. The mode uses a headless presenter. An unavailable gap
means the probe submitted units on only one route or received no usable units.

Video switch timing reports the interval from the last mirror submission to
the fallback decision, followed by the wait for the first GameStream
keyframe submission. When the selected keyframe carries an IDR request
timestamp from that fallback, the report also includes the wait to schedule
the request and the time until the first packet of the keyframe. The
timestamp comes from the receiver before the control thread sends the request. The
first-packet-to-submission measure is available even when a keyframe was
already in flight.

For paired native A/B runs, add `--no-video-repair` to send the original
media claim. Use the same host, video settings and link profile for both
runs. The report includes the configured repair request and the receiver's
count of reconstructed fragments.

For a paired loopback fixture, add `--interrupt-webtransport-ms 1200` to
`--failover`. An unprivileged UDP relay starts dropping packets in both
directions 500 ms after the probe starts decoding both mirror tracks. The
existing GameStream session continues directly to the host. The report
includes relayed packets dropped during the interruption and packets
forwarded after the interval. The option requires a loopback media offer.

With a loopback offer, use `--failover --rebind-webtransport` to change the
relay's host-facing UDP port 500 ms after both tracks start. The client
keeps its original session and the GameStream route remains direct. The
report includes both port numbers, packets the host sent to the new port,
and the amount of video and Opus received before and after the change.
The rebinding and interruption options are mutually exclusive.

## Receive a browser-owned media offer

The WASM export `browser_receive_media` accepts the browser endpoint, certificate
hash, enrolled public key, signing callback and one-time ticket from the paired
launch response. Its ready callback runs after the browser proves possession of
its key and Hermes accepts the claim. The video callback receives H.264 Annex B
access units and the audio callback receives Opus packets or gap notifications.
Packets retain their original sequence numbers and source timestamps. Audio
gaps carry the missing sequence number. Resolve the stop promise to end
reception and close an established session.

The sender asks its encoder for an IDR when the receiver claims the offer.
The browser waits for a complete IDR at startup and after a frame gap.
While media arrives and the browser is waiting for an IDR, it can retry
once every 500 ms over a reliable WebTransport stream. The host rechecks
permission and accepts at most one request per 250 ms for the claimed source.
The audio receiver starts at the first packet it receives and reorders
within its usual window. A jump beyond that window starts a new run at the received sequence and
timestamp. Callers can use that jump to rebase their audio schedule. Decoder
configuration and audio and video playout belong to the caller.

## Sample a paired launch from a browser

Pass `--bitrate-kbps` to the browser runner to forward the same bitrate
override to the paired probe.

From this tool's directory, build the paired media probe and generate the WASM
bindings as in the Chromium status check.

~~~sh
cargo build --locked --bin paired-media
python3 browser/paired.py key --profile target/paired-browser --port 5173
~~~

Enroll the returned public key and origin in Hermes using
`hestia_browser_webtransport_keys` and `hestia_browser_webtransport_origin`.
The browser profile retains the private key in IndexedDB. Use the same
profile and loopback port when launching the sample.

~~~sh
python3 browser/paired.py sample --profile target/paired-browser --port 5173 \
  --probe target/debug/paired-media --bindings target/browser \
  --data-dir "$HESTIA_DATA_DIR" --host-id HOST_ID --app-id APP_ID --seconds 15
~~~

The runner defaults to Chromium. For Firefox, add `--browser-engine firefox`
to both commands and choose a dedicated profile and port. Enroll the public key
that Firefox generates. Use `--browser` to supply an executable path or a test
wrapper. The browser profile must trust the WSS endpoint's certificate when
testing that transport.

For headless Firefox playout, the dedicated test profile must allow autoplay.
For example, set `user_pref("media.autoplay.default", 0);` in the test profile's
`user.js`. Firefox also needs a running audio backend for the Web Audio clock.
The loopback check used a private PulseAudio null sink. The probe reports its
audio route as `"MediaStream"` on Firefox or `"silent sink"` on Chromium.
The MediaStream destination keeps the probe's PCM in the browser.
If Web Audio stays suspended, the sample reports a playout error and
still collects encoded transport metrics. The browser prepares playout before
requesting the launch so the host's media offer begins after this setup.
`playout_init_ms` measures local preparation. `offer_response_to_attach_ms`
measures the time from the browser receiving the offer to media attachment.

The driver asks the paired Hestia client to launch or resume a 1080p60
H.264 SDR stereo session. It reads the first JSON record from the local
child pipe and passes the one-use offer to the browser that supplied the
key. The native probe observes GameStream for the requested duration.
Hermes can omit the browser offer and still start GameStream.

The browser reports media arrivals and timing at the WASM receiver callbacks.
Those timings use the browser clock from the start of its WebTransport
connection. The GameStream report uses the native probe's launch clock and
sampling window.

Add `--playout` to the sample command to decode the arriving H.264 and
stereo Opus with WebCodecs. The probe draws video to a canvas and schedules
audio on a silent Web Audio sink. Both tracks use the source timestamps
and the same Web Audio clock. Each Opus output uses the corresponding
submitted packet's timestamp so gaps remain on the source timeline.
The raw stereo Opus probe expects one decoded PCM block per submitted packet.
The report includes decoder output counts
and timing, canvas draws and drops, audio blocks scheduled or missed, and
audio onset relative to the first canvas draw. The timing ends at the
canvas and silent Web Audio sink. The report's `videoDrawGapMaxMs` measures
the longest interval between completed canvas draws on a monotonic clock.
The measurement spans the first through the last completed draw. Encoded-arrival
counters remain available alongside the playback report.

Add `--verify-video-repair` to a QUIC sample against a repair-capable
host with fragmented video. The fixture drops the first data fragment of
one video unit after the browser receives it. It succeeds when the shared WASM
receiver emits that same video unit with the missing bytes restored.
Combine this with `--playout` to exercise WebCodecs in the same sample.

Add `--video-worker` with `--playout` to decode video and draw to an
OffscreenCanvas in a dedicated worker. The main thread receives
WebTransport media, submits Opus to WebCodecs and samples the Web Audio
clock for the worker. The report identifies the selected mode and
retains the same receive, decode and playback counters.

Add `--audio-worklet` with `--playout` to send decoded PCM to an
AudioWorklet on the browser's audio rendering thread. The worklet keeps
source timestamps, preserves gaps, drops blocks whose deadlines have
passed, and renders the usable tail of partially late blocks. The
transfer and worklet queue share a 128-block limit. This mode skips
encoded packets that are at least 120 ms past their source time on the
playout clock. Even the longest Opus packet would have ended by then.
The report distinguishes those skips from decoder queue drops and
render misses. It also records trimmed sample frames and signal onset
measured in the worklet. Without the flag the probe uses Web Audio
buffer sources and skips encoded packets whose scheduled start has passed.
A packet that was on time when queued can still miss its start during decode.
The worklet also reports `audioGapCount`, `audioGapFrames`, and `audioGapMaxFrames`.
They count uncovered sample frames from the first rendered PCM block
through the last. Quiet PCM still counts as coverage.
Divide frame counts by 48 for milliseconds at the probe's 48 kHz sample rate.

Use `--expect-transport quic` or `--expect-transport websocket` to require
an authenticated browser media session on that transport and both encoded
tracks. With the playout check enabled, it requires video to reach the canvas
and decoded audio to reach the Web Audio scheduler. Add the
`--expect-audio-signal` flag when the host intentionally plays a tone or
other nonquiet audio. The silent test sink observes digital samples above the
probe threshold. The audio-signal check also works without a transport
assertion.
Use `--expect-transport gamestream` to require a host with no browser offer
and a GameStream session that receives both tracks. On failure the JSON keeps
the observed metrics and includes a `validation_error`. Add `--websocket-only`
to exercise the advertised WSS endpoint directly. The normal sample still
races the approved endpoints.

## Sample a browser controller

Add `--gamepad --headed` to the paired Chromium sample command to request
controller input and open the browser window. Focus that window, press a
button on a standard-mapped controller, and use a sample duration long
enough to exercise it. `--playout` can run in the same sample. Hermes
requires the paired device's controller permission and an enrolled browser
key.

The probe sends changed button, trigger and stick states in order on the
claimed media session. It sends a disconnect when the selected controller
goes away or the browser loses focus. Hermes releases the device when the
input stream closes. If the host denies the controller request, video and
audio continue on the browser session and on the ordinary GameStream
receiver. The report shows input admission, states supplied by the browser
and disconnects. Host device timing requires a separate measurement.

## Inspect the media sender at session end

Hermes logs separate WebTransport sender totals for video and Opus using the
launch session ID. `queued` counts accepted encoder units, `full` counts offers
rejected by the track's queue, and `submitted` counts complete units handed to
Quinn. `waited_datagrams` counts datagrams that waited for Quinn capacity,
including datagrams still waiting at the time of the snapshot.

The queue average and maximum cover admission to the start of submission. The
submission average and maximum cover packetization through the final datagram's
admission to Quinn. Both sets of timings use microseconds and cover complete
units. Compare these with the receiver and playout timings from the same run.

### Browser fallback during a paired probe

When the paired launch returns a `websocket_url`, the browser starts QUIC
first and starts the separate, browser-trusted WSS endpoint 150 ms later
if needed. Only the session that becomes ready first receives the key
proof and launch ticket. A denied proof or claim ends that attempt. The
report records the selected transport in `browser_transport`.

The WSS path delivers ordered H.264 and Opus streams to the same playout
callbacks. Controller input uses the QUIC path. Neither endpoint requires
a change to the browser's certificate trust settings beyond trusting the
configured WSS TLS identity. The probe only uses the WSS URL supplied in
its paired launch offer.
