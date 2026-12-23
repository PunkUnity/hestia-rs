# QUIC prototype and validation matrix

The [QUIC media spike](../tools/quic-media-spike/README.md) in
[#96](https://github.com/Open-Pantheon/hestia/pull/96) runs outside the Hestia
workspace. It runs client and server on loopback with Quinn and a pinned
certificate. The documented results cover rejection of an untrusted
certificate, a reliable control exchange alongside 1,100-byte media datagrams
in each direction, and continued exchange after the client switches UDP ports.
The rebind ran on both IPv4 and IPv6 loopback.

Run the spike from the repository root.

~~~sh
cargo run --locked --manifest-path tools/quic-media-spike/Cargo.toml
~~~

Changing the socket on loopback verifies transport behavior. A real network
change also depends on route selection, reachability through NAT and firewalls,
and policy for direct access versus relays.

## Native WebTransport status

The optional Hermes listener is disabled by default. An enabled host
advertises its bound UDP port over paired HTTPS to an approved device on
an allowed route. Hestia takes the address from the authenticated HTTPS
connection and uses the advertised port. The standalone status probe uses
the existing paired certificate and host pin.

The probe gives WebTransport a 50 ms head start and uses the first
successful status response. With a silent UDP socket, the earlier
loopback comparison measured 828.2 ms for sequential fallback and
112.5 ms for the race, each a median over five fresh CLI processes.
With an additional 50 ms server reply delay, the medians were 829.6 ms
and 136.0 ms.

The status-only review patches passed the standalone Rust tests, a
WebAssembly compile check, and authenticated native IPv4 and IPv6
fixtures. The actual Hermes C++ listener adapter linked against the
Rust archive. A paired CLI run reached status after 11.6 ms of HTTPS
discovery and 34.6 ms of WebTransport setup and status. The local
registry fixture then revoked the pairing, including the case where
the client still had an advertised UDP endpoint. The feature-enabled
NVHTTP, HTTPS capability, and configuration sources passed C++ syntax
checks. A full enabled-host build and paired LAN and internet timings
are still pending.

## Production validation

Compare encrypted GameStream and the opt-in transport with matched Hermes and
Hestia builds, hardware, codec, resolution, frame rate, bitrate, and content.
Record the transport actually selected, the network path, and whether a change
fell back to GameStream.

| Scenario | Evidence to collect |
| --- | --- |
| Paired control on IPv4 and IPv6 | One authenticated read over WebTransport, cold and warm startup timings, refusal after permission revocation |
| Older Hermes, stock GameStream host, and blocked UDP | GameStream fallback, startup delay, and the resulting media protection |
| Direct, VPN, and relayed routes | Which route carried the stream, loaded delay, recovery, and transport overhead |
| Real Wi-Fi to mobile-data transition | Session continuity, time frozen, audio gaps, and time to recover |
| Keyframe bursts, sustained motion, burst loss, and reduced MTU | First picture, p95 input-to-present, frame delivery, queue delay, packet repair, and audio continuity |
| Chromium, Firefox, and Safari | Pairing, certificate rotation, successful media playback through WebCodecs, and fallback behavior |
| Android on battery | APK size, thread count, CPU and power during matched sustained streams |

### Matched native GameStream and WebTransport receives

A paired native Hestia probe launched through a simulated host and ran the
GameStream and WebTransport receive paths concurrently. Both senders used the
same prerecorded 320×180 H.264 clip at 60 fps and the same 5 ms stereo Opus
packets. The GameStream fixture used protected video and control and plain RTP
audio. Both senders shared a capture start time and source cadence. The probe
observed a four-second window containing the two-second clip.

Each profile ran three times over a Linux TUN link with symmetric delay. RTT is
the median of each run's mean unloaded ping. First picture is measured from the
probe's pre-launch clock to receipt of an assembled access unit. The gap
columns give the median of each run's p95 inter-arrival time.

| Profile | RTT | Receiver | Video / Opus per run | First picture | p95 video gap | p95 Opus gap |
| --- | ---: | --- | ---: | ---: | ---: | ---: |
| LAN delay | 2.8 ms | GameStream | 120 / 400 | 211 ms | 28 ms | 11 ms |
| LAN delay | 2.8 ms | WebTransport | 120 / 400 | 234 ms | 30 ms | 12 ms |
| WAN delay | 101.8 ms | GameStream | 120 / 400 | 2397 ms | 25 ms | 9 ms |
| WAN delay | 101.8 ms | WebTransport | 120 / 400 | 2395 ms | 22 ms | 10 ms |
| WAN delay, endpoint unreachable | 101.4 ms | GameStream | 120 / 400 | 2361 ms | 30 ms | 10 ms |

WebTransport attached in every paired run with an available endpoint. With the
endpoint unreachable, the optional attachment timed out in all three runs and
the concurrent GameStream path received every unit. On the WAN profile,
median launch readiness was 655 ms, WebTransport attachment was 1153 ms, and
RTSP readiness was 2222 ms. These are timestamps on the same pre-launch clock.
The shared fixture starts capture after both receivers are armed, so the two
first-picture values describe delivery from a shared start. Independent
startup measurements, deployed Hermes capture, and playback on real LAN and
internet paths remain open.

#### Native software decode

A follow-up sent the same clip into Hestia's decode worker and OpenH264
decoder on each receive path. Each of the six paired runs produced 120
320×180 CPU pictures per transport with zero decoder errors or drops.
The ordered RGBA pixel digests matched across transports and runs. With
the WebTransport endpoint unreachable, GameStream produced the same
120 pictures in all three runs. It also received all 400 coded Opus
packets in every run.

| Profile | Measured RTT | GameStream submit-to-picture p95 | WebTransport submit-to-picture p95 | GameStream / WebTransport picture gap p95 |
| --- | ---: | ---: | ---: | ---: |
| LAN delay | 3.5 ms | 4.8 ms | 4.6 ms | 22 / 23 ms |
| WAN delay | 101.2 ms | 5.1 ms | 4.9 ms | 27 / 25 ms |
| WAN delay, endpoint unreachable | 105.3 ms | 2.9 ms | Unavailable | 24 ms / unavailable |

The timings are medians of three runs' p95 values. Both receivers stamp
a complete access unit just before it enters the decode queue. The
measurement ends after software decoding and RGBA conversion. The test
used compiler optimization for the decode path and built OpenH264
without x86 SIMD. An earlier unoptimized smoke run recorded queue
drops on both receivers while the host, link relay and decoders shared
the same machine. GPU presentation, sound playback and live capture
remain outside these measurements.

#### Optional paired probe decode

The paired-media tool can feed both native video paths into Hestia's OpenH264
workers with the `software-decode` feature. The verification run optimized the
decoder and colour-conversion packages. It reports codec and colour-conversion
timings separately and uses a headless presenter. Opus results still measure
packet delivery.

| Sample | Mean RTT | GameStream decoded | Native WebTransport decoded |
| --- | ---: | ---: | ---: |
| Prerecorded 320×180, LAN-like delay | 5.0 ms | 120 / 120 | 120 / 120 |
| Prerecorded 320×180, WAN-like delay | 101.0 ms | 120 / 120 | 120 / 120 |
| Prerecorded 320×180, UDP unavailable | 113.1 ms | 120 / 120 | no attachment |
| Live 1080p X11, packaged Hermes with mirror disabled | local | 131 / 131 received | no offer |

Neither decoder reported an error or a backlog drop in those samples. The
live fallback observed eight seconds of the headless app. Its GameStream
codec latency was 19.25 ms at p50 and 61.75 ms at p95. These runs verify
live decoding on the fallback and decoding over both transports on the
simulated link. Sustained gameplay, audible playback, and physical presentation require
separate measurements.
[Paired native probe](https://github.com/PunkUnity/hestia-rs/pull/7) ·
[Hermes live fixture](https://github.com/Open-Pantheon/Hermes/pull/278)

#### Verify that live Opus carries a tone

The optional paired decoder probe also checks 48 kHz stereo PCM through
libopus. It records counts and a nonquiet packet threshold of -80 dBFS.
The probe never writes or plays the decoded audio.

| Sample | GameStream nonquiet / decoded packets | Native WebTransport nonquiet / decoded packets |
| --- | ---: | ---: |
| Prerecorded tone, 101.1 ms simulated RTT | 400 / 400 | 400 / 400 |
| Packaged Hermes, quiet private PulseAudio sink | 0 / 1,262 | no offer |
| Packaged Hermes, same sink with a 997 Hz tone | 1,517 / 1,517 | no offer |

Both decoders reported zero Opus errors. The paired simulated sample
produced 96,000 PCM frames per path. The packaged Hermes runs check
live host capture over GameStream. The comparison used a disposable
host and a headless client, so audible playback on an output device
still needs its own measurement.
[Native decoder probe](https://github.com/PunkUnity/hestia-rs/pull/7)

The full Hermes Arch fixture subsequently passed live H.264 decoding and
nonquiet Opus verification on both native paths with WebTransport enabled.
With it disabled, GameStream decoded both tracks. The same host run also
passed paired Chromium decoding over QUIC and WSS after the video sender
began keeping its timestamps strictly increasing.
[Full-host acceptance run](https://github.com/Open-Pantheon/Hermes/actions/runs/50625618650/job/156212835945)

#### Interruption after both native transports attach

The paired probe decoded the same prerecorded 320×180 H.264 and five-millisecond
Opus on both paths. A two-namespace link dropped packets to and from the
fixture's WebTransport UDP port starting 500 ms after the first GameStream
media traffic. The other ports stayed available. Each row is three runs over
the shaped link, with a two-second clip and a shared four-second observation
window.

| WebTransport route | Median RTT | WebTransport decoded pictures / Opus packets | Median largest WebTransport receive gap, video / Opus |
| --- | ---: | ---: | ---: |
| No interruption | 101.4 ms | 120 / 400 | 63 / 63 ms |
| 350 ms interruption | 101.7 ms | 89–90 / 366–381 | 834 / 579 ms |
| 350 ms interruption | 3.6 ms | 67–90 / 365–378 | 529 / 375 ms |
| Interruption through the end of the clip | 100.9 ms | 30–31 / 88–101 | Terminal gap |

GameStream decoded all 120 pictures and 400 Opus packets in all 12 runs.
During the sustained interruption, WebTransport continued to report an
attached session. Its last video and audio arrived a median of 1.52 s and
1.61 s before the corresponding GameStream tracks ended. This case needs the
tail measurement because intervals between consecutive arrivals cover only
the part before the route was cut. The probe decoded each path separately
in this comparison.

[Native paired probe](https://github.com/PunkUnity/hestia-rs/pull/7)

#### Native handoff with a shared decoder

The native paired probe's `--failover` mode uses one H.264 decoder and one
stereo Opus decoder. It prefers WebTransport after the first complete
keyframe. After 250 ms without mirror video, it requests a GameStream
keyframe if the current GameStream picture is predictive. The next
complete GameStream keyframe switched both tracks in the initial replays.
WebTransport can recover in the background after GameStream takes over.

The replay repeated each profile twice using the same two-second 320×180
clip, 60 fps H.264, and five-millisecond Opus packets. The relay interrupted
only the WebTransport UDP route, beginning 500 ms after the first GameStream
media traffic. The prerecorded GameStream keyframes arrived every 500 ms.
The fixture could verify handoff at a keyframe, while a live encoder's IDR
response time still needs measurement.

| WebTransport interruption | Median ICMP RTT | Decoded pictures / Opus packets | Median switch gap, video / Opus |
| --- | ---: | ---: | ---: |
| None | 102.8 ms | 120 / 399–400 | No switch |
| 350 ms | 101.8 ms | 90 / 297–301 | 512 / 517 ms |
| Through the end of the clip | 101.4 ms | 90–91 / 296–305 | 507 / 513 ms |
| 350 ms | 2.8 ms | 89–90 / 295–302 | 538 / 531 ms |

Both uninterrupted trials used WebTransport throughout. All six outage
trials submitted video and audio from GameStream after the switch and
recorded zero decoder errors or video backlog drops. The relay continued
to pass GameStream packets during each outage and passed WebTransport
packets again after the two short-outage profiles.

The packaged Hermes fixture with its listener disabled also sent 74 video
units and 1,538 nonquiet Opus packets through GameStream. The optimized
headless decoder produced 66 pictures and decoded all 1,538 audio packets.
It recorded eight video backlog drops and zero decode errors. The
unoptimized software decoder did not keep up with that host fixture.

The replay keeps both receivers active. It measures gaps at decoder submission
and reports decoded output for the selected stream. Physical playback and
display timing, alternative codecs, and the effect of carrying both routes
need separate validation.

#### Native video switch timing

Two additional replays instrumented the same 500 ms keyframe cadence. The
first interrupted the probe's loopback relay for 1.2 seconds. The second
interrupted the WebTransport route for 350 ms over the shaped link at
101.8 ms measured RTT. Both decoded 90 pictures with zero decode errors or
video backlog drops.

| Profile | Last mirror submit to fallback decision | Fallback decision to receiver IDR request | Receiver IDR request to first keyframe packet | First packet to keyframe submission | Total switch gap |
| --- | ---: | ---: | ---: | ---: | ---: |
| Loopback | 251.802 ms | 0.006 ms | 248.992 ms | 1.299 ms | 502.098 ms |
| Shaped link | 261.562 ms | 0.005 ms | 250.012 ms | 5.895 ms | 517.475 ms |

The selected GameStream keyframes in these replays came from the fixed clip.
The receiver scheduled a request immediately when fallback began, and the
replay reached its next scheduled keyframe roughly 250 ms later. This
breakdown gives the live-encoder fixture separate measurements for the
fallback decision and the subsequent keyframe wait.

The full Hermes fixture passed its live H.264 and Opus handoff check with
audio gated on the video keyframe. The test confirmed that the relay
interrupted and restored QUIC traffic, with both tracks decoding through
GameStream after the switch.
[Live Hermes host job](https://github.com/Open-Pantheon/Hermes/actions/runs/50631116020/job/156230027598)

#### Native audio during video recovery

After video fallback begins, the probe can switch audio on the next
GameStream Opus packet if the mirror has been silent for at least 120 ms.
Healthy mirror audio can continue during the video recovery. An early audio
switch resets Opus state once and keeps that track on GameStream.

Two alternating runs per variant on each profile used the same prerecorded
clip. The loopback relay cut QUIC for 1.2 seconds. The shaped link cut QUIC
for 350 ms at 102.7 ms median measured RTT.

| Profile | Median Opus submission gap when audio waited for video | Median Opus submission gap with early audio fallback | Median lead of GameStream audio over its next video keyframe submission |
| --- | ---: | ---: | ---: |
| Loopback | 521 ms | 218 ms | 315 ms |
| Shaped link | 652 ms | 256 ms | 275 ms |

All eight runs recorded zero decode errors or video backlog drops. The
loopback video gaps were 509–530 ms in the first variant and 537–612 ms
with early audio fallback. One early-audio run received 18 WebTransport
pictures before the switch, compared with 30–31 in the other loopback
runs. The clip's fixed keyframe cadence and the observed receive variation
limit comparisons of video timing. These measurements describe headless
decoder input. Audible gap and A/V sync still need device playback tests.

#### Live WebTransport Opus queue deadline

The native and browser QUIC senders give live Opus packets 60 ms from
host enqueue to transport admission. If a packet waits past that
deadline, the sender drops it and continues with the next packet. The
limit covers the host application queue and transport admission.
The receiver handles gaps through its existing Opus playout path.

The paired attachment test queued an Opus packet before the media claim,
aged it for 100 ms, then submitted a new packet. The receiver got the
fresh packet and the host counted one expiry. A blocked-send test
also verified that admission waiting ends at the deadline. A paced
Chromium replay decoded all 120 pictures and 400 Opus packets with
zero host Opus expiries. Its playout reported 242 audio scheduling
misses. Audible continuity and end-to-end timing remain open.

#### Video submission bursts and Opus scheduling

The live QUIC sender yields after eight video datagrams when a frame
has more fragments to send. Video and Opus still share the same
connection. The yield lets the Opus task run while QUIC continues to
accept video datagrams immediately.

A sender test submitted a 24-datagram frame to a ready transport
and observed the Opus task run after the first eight datagrams.
In a paced Chromium replay the receiver repaired the erased opening
fragment and decoded all 120 pictures and 400 Opus packets.
The host counted zero Opus expiries, and Chromium reported 231
audio scheduling misses. Hardware playback and latency under load
remain open.

#### Opt-in video in the native CLI

The regular `hestia stream` command can request a paired H.264 SDR
WebTransport video offer with `--webtransport-video`. It routes one configured
video sink across WebTransport and GameStream. Audio and control stay on
GameStream.

In the isolated paired replay, the feature submitted and decoded all 120
pictures through WebTransport on the intact link. In a second launch at
102.8 ms mean measured RTT, the link dropped 33 QUIC packets during a
700 ms interruption while GameStream traffic continued. The same decoder
produced all 83 submitted pictures, with 23 inputs from WebTransport and
60 from GameStream. Both runs recorded zero decoder errors or backlog
drops. The final build repeated the interrupted run at 108.2 ms mean RTT
with the same 23 and 60 inputs and decoded all 83 pictures. These were
software H.264 runs with a two-second prerecorded clip.

Two repeats without relay-injected loss switched to GameStream after intervals
without usable mirror video. They submitted 42 and 59 WebTransport
pictures, then 40 and 30 GameStream pictures. The first repeat recorded
23 video backlog drops. The relay reported zero dropped UDP packets in both
runs. Stable-route behavior needs longer runs on physical hosts.

A packaged Hermes host with its listener disabled also completed the
ordinary CLI launch. The paired session reported no WebTransport offer and
counted 39 GameStream video frames.

#### Opt-in stereo audio in the native CLI

The `--webtransport-media` option requests H.264 SDR video and 5 ms stereo
Opus. The existing audio output receives packets from one route at a time.
When audio switches to the active GameStream session, the decoder resets
Opus history with the same PCM output and queued samples.

In the software replay through a paced PulseAudio sink, a 700 ms QUIC cut
at 101.1 ms mean RTT yielded 30 WebTransport and 60 GameStream picture
inputs. The CLI also submitted 95 WebTransport and 258 GameStream Opus
packets. It decoded all 90 pictures and 353 Opus packets, with zero
decode errors and zero output reopens. The Opus submission gap was 264 ms.
GameStream Opus began reaching its decoder 653 ms before the first
GameStream video keyframe submission.

The direct loopback replay with no injected loss also switched routes.
It decoded 109 pictures and 382 Opus packets with zero decode errors and
zero output reopens. The paced output reported 440 ms of buffer skips in
that run and 1,705 ms in the cut run. Those playback counters and the
early Opus lead leave audible continuity and A/V sync for physical
playback validation. The original video-only option also completed a
direct loopback run, with 94 WebTransport pictures decoded and all 400
Opus packets decoded through the direct GameStream audio path.

#### Native keyframe feedback after a short outage

The CLI and native probe schedule keyframe feedback when the frame
assembler detects a gap or the decoder asks for a keyframe. Attachment
still gives the initial request 500 ms, and subsequent requests respect
the host's 250 ms floor and the receiver's 500 ms retry interval.

An isolated 60 fps H.264 replay alternated four original CLI runs with
four updated CLI runs. The relay blocked QUIC for 70 ms beginning 500 ms
after GameStream media started. Unloaded mean ICMP RTT across runs ranged
from 3.1 to 9.9 ms. The synthetic encoder restarted its prerecorded GOP
when it received a keyframe request. In the three trials per build that
reached that feedback path, it received the first request at frame 57
with the polling code and at frames 34 to 37 with gap-driven feedback.
Each build also had one short-outage trial without feedback reaching the
encoder. The updated CLI stayed on WebTransport in three of four trials,
and the polling build switched to GameStream in all four.

In a separate 700 ms cut, the updated CLI submitted 30 WebTransport
pictures and 60 GameStream pictures. The relay dropped 27 QUIC packets
while 59 GameStream packets crossed during the cut. All nine runs
recorded zero decode errors. The synthetic encoder and short replay
leave recovery timing with a live hardware encoder open.

#### Native media through a rebinding

Three paired loopback launches used the same H.264 and Opus replay as the
fallback fixture. After both tracks started, the relay changed its
host-facing UDP port while the client kept the same WebTransport session.
The host sent 334 to 381 packets to the new port. The receiver assembled
84 to 93 further pictures and 296 to 316 further Opus units per run. Video
playback stayed on WebTransport in all three runs. Opus playback switched
to GameStream in one run after the switch to the new port. The decoder
recorded zero errors on both tracks. This exercises a port change while
media is flowing on localhost. Changes between physical networks remain
to be tested.

#### Negotiated video fragment repair

The opt-in native media paths and the browser WebTransport receiver ask the
host to add one best-effort repair shard per group of two to eight video
fragments. The receiver can rebuild one missing fragment per group. When
an older listener reports the request is unsupported, the receiver
retries the original media claim with the same ticket. The native probe
and the CLI stream report count repaired fragments.

In the paired QUIC integration test, the host submitted a 5,000-byte
video unit through its encoder ABI. The test discarded one received
data fragment and verified byte-for-byte reconstruction at the receiver.
Library tests cover reordering, a short final fragment and two erasures
in one group. A separate legacy fixture accepted the fallback claim.
The opt-in CLI replay decoded 115 pictures from WebTransport with zero
decode errors and no injected packet loss.

A paired Chromium replay dropped the first fragment of the opening H.264
keyframe before the WASM assembler. The browser recovered the missing
bytes, delivered the opening keyframe and decoded all 120 pictures and
400 Opus packets. In a second run the fixture also withheld the repair
shards. The assertion failed and WebCodecs started at the next keyframe,
decoding 90 pictures. The capture used prerecorded media on loopback.
The repair run drew 98 of 120 pictures and missed 298 audio scheduling
deadlines. Presentation, audio continuity and the cost of repair on
shaped and physical networks remain to be measured.

#### Video repair on a shaped link

A paired replay sent two-second, 60 fps H.264 clips and 5 ms stereo Opus
through both routes. The isolated relay used 100 ms configured RTT, a
40 Mbps host downlink and a 40 ms queue. A seeded loss profile applied a
2% probability of erasing host-to-client QUIC UDP packets after media
started. GameStream shared the shaped link. Each setting used two fresh
launches. Actual mean RTT ranged from 100.7 to 119.3 ms and the downlink
queue dropped zero packets.

| Clip | QUIC loss | Complete WebTransport video units, original claim | Complete units, repair requested | Reconstructed fragments, repair requested |
| --- | ---: | ---: | ---: | ---: |
| 640×360 | 0% | 120, 120 | 120, 120 | 0, 0 |
| 640×360 | 2% | 9, 0 | 38, 38 | 12, 6 |
| 1280×720 | 0% | 73, 94 | 0, 53 | 0, 0 |
| 1280×720 | 2% | 0, 10 | 14, 40 | 8, 12 |

The 640×360 intact runs sent a mean of 1.13 MB of host QUIC IP traffic
with the original claim and 1.27 MB with repair, a 12.2% increase.
Packetizing the full source clip with every repair shard would add
13.6% to video datagram bytes at 640×360 and 15.7% at 1280×720.
Those percentages include Hestia media headers and parity padding.

One 1280×720 intact run with repair timed out before attaching.
The 640×360 lossy runs with repair had p95 complete-picture arrival
gaps of 202 and 206 ms. The original-claim lossy runs delivered one
short sample with a 1,000 ms histogram ceiling and one sample with
no complete picture. The software decoder recorded backlog drops in
every run. A repeat with the probe's `--no-video-repair` flag assembled
7 pictures with the original claim and 43 with repair requested. Both
runs decoded 20 pictures after including GameStream fallback.
End-to-end playback latency and cadence remain open on physical hosts.

### Controller arrival during live WebTransport media

An approved-key loopback test sent 120 controller states every 8.33 ms.
The host polled every 4 ms, matching the Hermes controller task cadence.
Each of three trials used a fresh idle session and a fresh session with
synthetic fragmented video and Opus on the same transport. Timing starts
before the controller write and ends when the host polls the state.
All states arrived in order.

| Session | Median per-run p50 | Median per-run p95 | Largest observed delay |
| --- | ---: | ---: | ---: |
| Idle | 4.04 ms | 8.35 ms | 67.78 ms |
| Video and Opus | 4.42 ms | 14.65 ms | 193.39 ms |

The loaded case used 48,000-byte video units at 60 fps and 320-byte
audio packets every 5 ms. It received 3,000 to 3,122 video data
datagrams and 189 to 215 audio datagrams per run. The fixture uses
the Rust WebTransport client and measures through the controller
queue. Platform injection and input-to-presentation latency still
need device measurements.

The follow-up ran fresh direct and delayed sessions with the same workload.
A loopback UDP relay held packets for 50 ms in each direction, giving a
configured 100 ms round trip. The relay applied a fixed delay to intact
packets. Each row is three runs of 120 inputs, all received in order.

| One-way delay | Media | Median per-run p50 | Median per-run p95 | Largest observed delay |
| ---: | --- | ---: | ---: | ---: |
| 0 ms | Idle | 3.48 ms | 6.57 ms | 161.16 ms |
| 0 ms | Video and Opus | 3.64 ms | 9.61 ms | 126.56 ms |
| 50 ms | Idle | 54.85 ms | 60.81 ms | 181.15 ms |
| 50 ms | Video and Opus | 56.44 ms | 141.17 ms | 191.00 ms |

The delayed per-run p95 ranged from 57.49 to 134.77 ms idle and from
59.09 to 144.27 ms with media. These ranges include scheduler variation
in the single-process fixture. The measurements end at the host
controller queue and leave hardware and internet path timing open.

#### Controller timing on an overloaded downlink

A further three paired comparisons used 50 ms of delay each way, a
12 Mbps host downlink, and a 40 ms relay queue limit. Both controllers
received the same synthetic load of about 23 Mbps of video plus Opus,
while the host polled controller states every 4 ms.

| Quinn controller | Complete video units | Opus datagrams | Relay drops | Median per-run p50 input | Median per-run p95 input |
| --- | ---: | ---: | ---: | ---: | ---: |
| CUBIC | 11, 10, 9 | 115, 100, 95 | 270, 283, 288 | 55.15 ms | 106.53 ms |
| BBR | 7, 7, 9 | 107, 123, 118 | 911, 1,045, 1,322 | 57.23 ms | 71.91 ms |

All 720 controller states in the capped runs arrived in order. The
per-run p95 ranged from 57.29 to 122.40 ms for CUBIC and 60.20 to
378.57 ms for BBR. Both controllers delivered few complete video units
under this offered load. The fixture uses synthetic media and an
isolated relay. The available measurements leave the production
congestion controller selection open.

### Browser delivery on a shaped 1080p60 link

A paired Chromium fixture compared Quinn's default CUBIC controller and
BBR with WebSocket fallback. The same 120 H.264 access units and 100 Opus
packets went through the Hermes C++ submission path to each sender. The
two-second H.264 clip averaged 17.61 Mbps and opened with a 615,178-byte
IDR. One direction of the isolated link was shaped to the listed capacity
with a 40 ms queue and roughly 100 ms unloaded round-trip time. UDP was
filtered for the WebSocket trials.

| Downlink | Transport | H.264 units delivered | Opus packets delivered | Median trial p95 video / audio arrival gap |
| ---: | --- | --- | --- | --- |
| 24 Mbps | QUIC CUBIC | 54, 52 | 87, 94 | 43 / 62 ms |
| 24 Mbps | QUIC BBR | 87, 34 | 82, 94 | 76 / 110 ms |
| 24 Mbps | WebSocket | 91, 91 | 95, 97 | 63 / 83 ms |
| 10 Mbps | QUIC CUBIC | 0, 0 | 63, 54 | unavailable / 54 ms |
| 10 Mbps | QUIC BBR | 0, 0 | 56, 80 | unavailable / 96 ms |
| 10 Mbps | WebSocket | 50, 64 | 96, 93 | 137 / 140 ms |

The table counts units delivered by the browser receiver before decode.
At 10 Mbps, CUBIC expired 31 and 38 video units at the sender. BBR expired
none, while the constrained relay dropped 1,950 and 1,888 packets during
its two runs. Neither controller delivered a complete video frame through
the browser receiver on that profile. WebSocket kept delivering video and
most Opus packets, with longer gaps between arrivals. These two repeats
per profile leave the congestion controller choice open.

Separate runs used headless software decode. One unshaped LAN trial delivered
119 video units but decoded 41 pictures on the test machine. The live
GameStream comparison still needs matched encodes and physical presentation
timing.

#### A lower encoder rate and smaller keyframe bursts

A second receive-only comparison used the same motion source and a video
buffering verifier (VBV) to vary the encoded rate and the first IDR's size.
The simulated link again used roughly 100 ms RTT and a 40 ms downlink queue.
The columns count video units delivered by the browser receiver in each
two-second trial.

| Downlink | Encoder buffer | Measured video rate | First IDR | QUIC CUBIC | QUIC BBR | WebSocket |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 10 Mbps | wide | 6.07 Mbps | 104,686 B | 82, 85 | 33, 120, 90 | 120, 120 |
| 10 Mbps | tight | 5.90 Mbps | 20,543 B | 90, 87 | 109, 120, 120 | 120, 120 |
| 24 Mbps | tight | 15.75 Mbps | 50,277 B | 91, 87 | 119, 89 | 100, 104 |

The 6 Mbps encodes restored delivery on the 10 Mbps profile. WebSocket
delivered all video and Opus in both repeats for each encoder buffer. The
tighter buffer reduced the first IDR from 104,686 to 20,543 bytes. Opus
delivery with the tight buffer was 98 and 99 packets for CUBIC and 99,
100, and 99 for BBR. Pre-run RTT averaged 101–106 ms in 19 trials and
156 ms in one tight-buffer BBR trial. The wide- and tight-buffer BBR
groups each include a third run at roughly 101 ms. The 24 Mbps comparison
reduced both the opening IDR and the measured average rate compared with
the earlier encode.

The paired probe can request a bitrate for a matched live run and records
both the requested value and the client's GameStream configuration.
These tests still use prerecorded media and headless reception. Live
capture, input-to-present latency, and a congestion-controller choice
remain open.

### Paired browser status over WSS

The fallback fixture reused Hestia's QUIC browser challenge and status
encoding. Chromium enrolled a non-extractable WebCrypto key and checked the
host certificate hash in the challenge before signing. The WSS endpoint used
a browser-trusted certificate and checked enrollment again at the status
request. QUIC used the existing browser authorization and status handler.

The enrolled browser reached status over both routes. With UDP filtered, the
trusted WSS connection decoded 120 H.264 pictures and 100 Opus packets.
An unenrolled key, a signature from a different key, and revocation before
the request each received DENIED and no media. A certificate-hash mismatch
stopped before signing or sending status. The Rust test also rejected a
proof replayed against a later challenge.

This fixture used a test enrollment registry and prerecorded media.
Production testing still needs the Hermes browser enrollment flow, media
tickets, and a live encoder source on WSS.

These production scenarios remain pending. Use the
[transport research plan](RESEARCH.md) for the implementation order and
GameStream baseline procedure.

## Active media IP migration prototype

The native media fixture moved an established, paired WebTransport session
to a new IPv4 address on an isolated Linux link. One session carried
120 H.264 access units, 400 Opus packets, and ordered controller states.
Address changes used Quinn's existing socket-rebind API. In the cut-path
profiles, the relay stopped carrying the previous address as soon as it
saw UDP traffic from the replacement address. It verified traffic in both
directions at the new address.

Each row summarizes three trials. The low-delay and 100 ms labels describe
the configured packet-delay profiles. ICMP measurements vary with test-host
scheduling and are retained with the raw reports. The gap is the median
of each trial's largest interval between assembled video frames. Opus
counts measure packet delivery.

| Profile | Median assembled frames / 120 | Median Opus packets / 400 | Median longest assembly gap |
| --- | ---: | ---: | ---: |
| Low-delay stationary | 120 | 400 | 52 ms |
| Low-delay address change | 120 | 395 | 90 ms |
| Low-delay denied address | 39 | 128 | session closed |
| 100 ms stationary | 120 | 400 | 27 ms |
| 100 ms address change | 120 | 400 | 106 ms |
| 100 ms denied address | 51 | 168 | session closed |
| Low delay → 100 ms | 120 | 400 | 111 ms |
| Low delay → 100 ms, old path cut | 98 | 389 | 430 ms |
| 100 ms → low delay, old path cut | 104 | 389 | 233 ms |
| Low delay → 100 ms, cut + keyframe response | 104 | 390 | 327 ms |
| 100 ms → low delay, cut + keyframe response | 115 | 389 | 54 ms |
| Low delay → 100 ms, cut + rebind-time request | 116 | 389 | 221 ms |

On every approved migration the same session carried all 16 controller
updates in order, including eight updates after the socket changed. When
the route policy denied the new address, the server closed the media
session and applied none of the post-change controller updates.

The keyframe-response profiles restarted a valid prerecorded group of
pictures when the receiver requested a keyframe. This models immediate
encoder response. Cutting the low-delay path on the way to 100 ms still
left a roughly 327 ms assembly gap with that response. Requesting a
keyframe at rebind shortened the median of longest assembly gaps to 221 ms in the same
cut-path scenario. The test client triggered that request explicitly.
Live encoder reaction time, playout continuity, and physical Wi-Fi or
mobile-data migration remain to be measured.

## Browser media over a simulated network

Chromium 156 on Linux paired with a fixture using a non-extractable
WebCrypto key. The fixture sent 120 H.264 access units paced at 60 fps
and 100 mono Opus packets through WebTransport datagrams. A TUN relay
between two network namespaces added symmetric IP delay. Each renderer
and delay profile ran three times with a fresh browser process on a Cloud
instance with a two-CPU quota. The worker trials ran before the main-thread
trials.

The first decoder output is measured from player initialization to the first
decoded frame handed to the realtime renderer. The player buffers 250 ms at
startup. Canvas lateness compares draw calls with presentation timestamps
on the silent Web Audio clock. The first-output, draw-count and lateness columns
are trial medians. All open-path trials assembled all 120 access units and
received all 100 Opus packets. One worker trial hit the decoder queue limit
and discarded eight frames there. The renderer also discarded late or queued
frames before drawing them.

| Configured RTT | Renderer | Measured RTT range | First decoder output | Canvas draws / 120 | Canvas lateness p95 | Audio scheduling misses across 3 runs | Checks passed |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 2 ms | worker | 2.9–5.3 ms | 561 ms | 82 | 26.8 ms | 0 | 1/3 |
| 2 ms | main | 2.9–24.8 ms | 544 ms | 56 | 24.0 ms | 0 | 3/3 |
| 100 ms | worker | 101.2–102.5 ms | 1000 ms | 76 | 20.2 ms | 0 | 2/3 |
| 100 ms | main | 101.9–105.0 ms | 795 ms | 87 | 18.0 ms | 0 | 3/3 |
| 200 ms | worker | 202.3–207.3 ms | 1553 ms | 102 | 23.2 ms | 0 | 3/3 |
| 200 ms | main | 201.5–203.1 ms | 1472 ms | 91 | 24.0 ms | 8 | 2/3 |

The timing checks flagged audio-to-video startup skew in two low-delay
worker trials, canvas lateness in one 100 ms worker trial, and missed audio
scheduling in one 200 ms main-thread trial. They accepted one main-thread
run that drew only 25 of 120 frames. Renderer order, shared CPU limits, and
the small sample leave the main-thread versus worker comparison inconclusive.

A separate run at approximately 102 ms RTT blocked all six UDP packets.
Chromium rejected the WebTransport session. Browser playback fallback over
WebSocket remains unimplemented in this fixture. These results use
prerecorded 320×180 video, silent audio output, and headless canvas draws.
The production matrix still requires physical display measurements and a
matched GameStream run.

## Encoder recovery after a skipped video sequence
The QUIC sender now requests a keyframe when the encoder's video sequence
skips a number. This uses the same 250 ms request limit as stale video and
the reliable WebSocket sender. The browser's existing feedback still
handles losses that happen after a datagram leaves the sender.

At roughly 100 ms simulated RTT, the paired Chromium fixture omitted one
encoded video unit before the transport. It polled the same keyframe flag
used by Hermes and supplied a prepared IDR when that flag was raised.
Times below run from the omitted unit to the fixture encoder observing
the flag. They are not display or input-to-photon timings.

| QUIC sender | Trials | Gap to encoder request | Pictures decoded |
| --- | ---: | ---: | ---: |
| Before | 5 | 446–467 ms, median 466 ms | 90–100 |
| With sequence detection | 3 | 32–33 ms, median 33 ms | 118, 118, 84 |

In the 84-picture run, the producer queue rejected two additional video
units. The fixture injected an IDR only for the first gap. All eight QUIC
gap trials decoded 100 Opus packets. The WebSocket controls observed
the first request at about 33 ms both before and after the change.
All six ordinary baseline runs and the ordinary candidate QUIC run decoded
120 pictures and 100 Opus packets without a queue rejection or video expiry.
The ordinary candidate WebSocket run decoded 76 pictures and 90 Opus packets.
Its producer queue rejected 17 video units and 10 Opus packets, and four more
video units expired. Physical LAN and WAN game-capture validation remains open.

### Consecutive sender-side video losses

A second loss during the 250 ms sender cooldown remains pending. The next
video unit after the interval allows one deferred keyframe request. This
applies to skipped sequences and expired video units on both transports.

The paired Chromium fixture omitted two units, at sequences 10 and 18,
and returned a prepared IDR each time it observed a request. The same
two-endpoint link measured about 101–104 ms RTT. Each row covers three runs.
The times measure from the second omission to the producer observing the
request.

| Transport | Requests observed after the second gap before the change | With a deferred request |
| --- | --- | --- |
| QUIC | 320, 333, 400 ms | 160, 167, 173 ms |
| WebSocket | 252 ms, 317 ms, one run without a second request | 150, 150, 167 ms |

Some runs also had producer queue rejections. One QUIC candidate run
observed a request only after the second omission and decoded 76 pictures
and 80 Opus packets. The producer reported 19 video and 20 Opus queue
rejections in that run. These measurements describe the sender's recovery
signal under a controlled loss. Decoder and presentation performance with
live capture remains to be measured.

## Browser playback over WebSocket

The released `@moq/web-transport-ws` 0.3.0 polyfill implements reliable
streams and leaves browser datagrams unimplemented. The prototype uses
QMux 0.0.6 for the legacy WebSocket subprotocol supported by that release.
It carried a synthetic control exchange and two length-delimited media
tracks over reliable streams. Video and audio kept their source cadence.

In three Chromium 156 trials at 102–104 ms simulated RTT, the packet relay
filtered every UDP packet. Each run opened WSS after the WebTransport
probe's 1.5 s timeout and decoded all 120 H.264 pictures and 100 Opus
packets. Median WSS open time was 648 ms, measured after the timeout.
The longest gaps between headless canvas draws ranged from 69 to 92 ms.
These measurements use prerecorded 320×180 video and offline audio decode.

Chromium rejected an untrusted certificate. The TLS endpoint also rejected
a different origin with HTTP 403 and a different path with HTTP 404. A
browser fallback needs a browser-trusted TLS identity, the same revocable
pairing and media-ticket checks, and separate measurements under TCP loss.
A pairing rejection ends transport selection. The fixture used a temporary
test CA confined to the test browser.

## Browser transport readiness race

A Chromium fixture opened QUIC first and started the approved WSS route
after a configurable delay. The first ready transport received one
synthetic control request. The other attempt closed. Each timing row is
the median of three fresh browser processes. Times start at the QUIC
attempt and include the configured wait before WSS.

| Network profile | WSS start delay | Transport selected | Median readiness | Median control reply | Video outputs in WSS trials |
| --- | ---: | --- | ---: | ---: | --- |
| healthy, 2 ms configured RTT | 150 ms | quic | 106 ms | 134 ms | control only |
| healthy, 100 ms configured RTT | 150 ms | quic | 517 ms | 723 ms | control only |
| blocked, 100 ms configured RTT | 1500 ms | websocket | 2088 ms | 2195 ms | 120, 120, 120 |
| blocked, 100 ms configured RTT | 150 ms | websocket | 788 ms | 950 ms | 120, 65, 120 |

Healthy QUIC won all six LAN and WAN trials. Opening WSS after 150 ms
instead of 1,500 ms lowered median control reply by 1,245 ms on the simulated
WAN with UDP blocked. Every WSS trial received all video and Opus packets.
One 150 ms trial hit the browser decode queue limit and discarded 55 video
frames. Both explicit denial trials sent one control request and received
no media, including when the alternative transport was allowed to start.

The fixture used a pinned certificate for QUIC and a browser-trusted test
certificate for WSS. Its head-start values are test parameters. Hermes
pairing, live encoding, WSS behavior under TCP loss, and physical browser
playback still need production validation.

## Browser media ticket over WSS

The browser fallback fixture now requires the host-issued Hestia media
ticket before sending either media track. The QUIC browser listener and
the WSS fixture use the same offer registry code, following a fresh proof
and a check of current approval. The registry checks owner and expiry when
it removes the offer. QUIC status continued to work in the same fixture.

At roughly 100 ms simulated RTT with UDP filtered, Chromium claimed its
own ticket and played the prerecorded H.264 and Opus tracks. A second
claim received DENIED after a single media start. A different approved
key, revocation after status, and a truncated ticket each received DENIED
with no media. A repair request over WSS returned UNSUPPORTED and left the
ticket available for a plain claim.

All four accepted WSS claims delivered 120 video access units and 100
Opus packets. One repair trial hit the headless browser's decoder queue
limit and discarded 39 video frames. The repair repeat decoded all 120.
Production WSS still needs a real Hermes launch, its encoder and audio
handoff, and playback measurements on physical browsers.

## WSS encoder queue handoff

The fixture now uses the same bounded video and Opus producer queues as
the QUIC sender. Its WSS sender writes ordered records carrying length,
sequence, and source timestamp. It checks approval during playback and
ends both tracks on a stalled write. Expired video records are discarded
before writing. A discarded record or a sequence gap requests a keyframe.

With UDP filtered and approximately 100 ms RTT, initial runs rejected 1
and 15 video inputs and up to 8 Opus inputs at the producer queue. After
the fixture began yielding between overdue producer ticks and enabled
TCP no-delay, three repeat owner runs and a replay run sent and decoded
all 120 video access units and 100 Opus packets, with zero producer
queue rejections. Chromium preserved the 12,345 μs video origin, 5,000 μs
Opus origin, and the variable video timestamps. The changes were tested
together in a headless fixture. A physical host comparison remains pending.

Revocation after the browser received eight video records ended the
server send. The browser received 12 video records and 10 Opus records
before closure in both revocation runs. A repeated ticket was denied
after one media start, and a different approved key received no media.
The fixture uses prerecorded input through the encoder API. The deployed
Hermes WSS listener and live capture still need validation.

## WSS TCP loss and outage

The two-namespace fixture filtered UDP and delayed packets toward the
configured RTT. Once Chromium had received 12 video records, the relay
either forwarded all TCP traffic, dropped one or three host-to-client
TCP data segments and allowed retransmission, or dropped TCP payload
in that direction for 350 ms. ACK-only packets still crossed the link.

Each row summarizes three Chromium runs. The reported gaps are medians
of each trial's largest elapsed gap. Full decodes require 120 video
pictures and 100 Opus packets.

| Configured RTT | TCP profile | Measured RTT range | Longest video record gap | Longest audio record gap | Longest canvas draw gap | Full decodes |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 2 ms | 0 lost data segments | 3.2–4.9 ms | 76 ms | 57 ms | 60 ms | 3/3 |
| 2 ms | 1 lost data segment | 2.9–6.8 ms | 124 ms | 102 ms | 84 ms | 3/3 |
| 2 ms | 3 lost data segments | 2.7–4.6 ms | 108 ms | 106 ms | 94 ms | 3/3 |
| 100 ms | 0 lost data segments | 102.0–119.0 ms | 131 ms | 103 ms | 96 ms | 3/3 |
| 100 ms | 1 lost data segment | 101.6–102.7 ms | 120 ms | 129 ms | 129 ms | 3/3 |
| 100 ms | 3 lost data segments | 101.7–124.5 ms | 466 ms | 471 ms | 484 ms | 1/3 |
| 100 ms | 350 ms payload outage | 101.7–108.0 ms | 642 ms | 642 ms | 640 ms | 2/3 |

On the simulated WAN, the three-segment burst increased the median longest
video record gap from 131 ms to 466 ms. The audio record gap reached a
471 ms median despite all 100 Opus packets arriving in each burst trial.
The 350 ms outage produced approximately 640 ms median record and canvas
gaps. Two outage trials decoded both clips in full. The third delivered
83 video records and 78 Opus packets, and the browser decoded 66 pictures.
The server logged producer queue rejections in that run.

Both tracks share one ordered TCP connection on WSS. The fixture collects
headless browser draw calls and offline audio decode. Matched physical
GameStream and QUIC runs and live audio playout remain open.

## Hermes C++ buffer ownership on WSS

The WSS fixture links the staged Hermes C++ submit method and release
callback against Hestia's media C ABI. Two producer threads hand
prerecorded H.264 and Opus buffers to the same bounded queues used by
the host. Rust drains the queues over the ticketed WSS session.

In four UDP-filtered WAN trials, Chromium decoded all 120 H.264 frames
and received all 100 Opus packets. Each trial created 220 C++ buffer
owners and released all 220 on another thread. During revocation and
browser disconnect, the fixture released all 34 and 46 owners,
respectively, before teardown. The wrong-owner ticket claim opened no
media stream and created no media buffers. A preflight check also
verified release on queue-full and invalid-buffer rejection, along
with release of accepted buffers when their queue was dropped.

The Hestia library passed 17 tests with the Hermes ABI enabled. This
fixture exercises the existing submit code and ownership contract.
The full Hermes launch and live capture path remain to be verified.

## Shared Rust browser fallback listener

The experimental `browser-websocket` feature moves the WebSocket endpoint
from the fixture into the shared transport crate. It uses a separate
browser-trusted TLS identity and the same key policy, browser challenge PIN,
and single-use launch registry as the QUIC listener. It requires the exact
approved origin, control path, and versioned WebSocket subprotocol. Admission
and client traffic are bounded. The legacy QMux profile carries control
requests and two reliable media streams. Gamepad input over this profile
and a full Hermes startup and capture run remain to be implemented or tested.

Chromium selected QUIC on the healthy simulated WAN. With UDP blocked it
authenticated through WebSocket and decoded the prerecorded H.264 and Opus.
It denied a ticket presented by a different approved browser and a ticket
replayed over either transport. Revocation before a claim denied it.
Revocation during playback and browser disconnect both ended delivery and
released every queued C++ buffer. Requesting datagram repair over WebSocket
returned `UNSUPPORTED` and left the original ticket available.

The repaired claim path also exposed variation. One blocked-UDP run sent 119
of 120 video units, resulting in 104 decoded pictures. All 100 audio packets
arrived and all 220 C++ buffers were released. The raw run is included with
the passing repeats. These results use a TUN link, a fixture C++ producer,
and headless Chromium. They do not establish performance on a deployed host.

The WebSocket dependencies are excluded when the optional feature is
disabled. The current wire adapter is pinned to the version interoperable
with the browser polyfill used in these tests.

## Hermes browser fallback startup

Hermes can start the shared browser listener with a configured WSS URL
and a separate browser-trusted PEM chain and key. The authenticated
browser endpoint includes the WSS URL only after the TCP listener binds.
The original QUIC-only Rust ABI and configuration remain available.

The startup fixture links the actual Hermes C++ browser listener and
media offer to both variants of the Rust static library. It uses real
UDP and TCP sockets, OpenSSL-generated fixture identities and trusted
TLS handshakes. It exercises the legacy startup path, a feature-off
adapter, separate TLS trust, an occupied TCP port, missing and mismatched
PEM files, an invalid WSS URL, and the IPv4 route through a dual-stack
bind. The QUIC endpoint binds even when WSS setup fails. An occupied
TCP port is retried at the next certificate refresh. The fixture also
refreshes the QUIC certificate with a WSS client connected and closes both
listeners on shutdown.

This covers listener binding, publication through the C++ endpoint
snapshot, and the browser fallback handshake. Full Hermes startup from
the service and a live game launch and capture still require validation.

### Launch-scoped fallback metadata

The experimental paired launch response can supply
`hestiaBrowserWebSocketUrl` with the browser's QUIC port, certificate pin,
and single-use ticket. Hestia validates the URL and includes it in the
paired probe's local handoff when available. Missing or malformed optional
WSS metadata leaves the QUIC offer available. The normal GameStream launch
still supplies the RTSP URL.

The launch and resume parsing tests cover optional WSS alongside pinned
HTTPS and the existing HTTP/1.1 reuse checks. The existing Chromium
fallback fixture and the linked Hermes startup fixture exercise the
transport separately. Motions and audio from a live paired game over the
two advertised endpoints still require end-to-end validation.

### Paired browser probe over separate endpoints

The browser probe now reads the WSS address from the paired launch offer.
It begins QUIC first and opens WSS after 150 ms if needed. Only the
session that becomes ready first receives the key proof and ticket.
The QUIC path reuses the selected browser connection in Rust. The WSS
path feeds its reliable H.264 and Opus tracks into the same playout.

Eight Chromium trials exercised the actual paired browser page and WASM
bindings across an isolated TUN link with about 100 ms RTT. A mock paired
launch supplied a ticket from the real Rust host and C++ media fixture.
The fixture played 120 prerecorded pictures and 100 Opus packets over
separate UDP and TCP ports.

| Case | Trials | Transport | Decoded pictures | Decoded Opus packets |
| --- | ---: | --- | --- | --- |
| Both endpoints, UDP available | 2 | QUIC | 102–120 | 94–100 |
| QUIC-only offer | 1 | QUIC | 102 | 94 |
| Both endpoints, UDP blocked | 3 | WebSocket | 92–120 | 100 |
| UDP blocked, untrusted WSS certificate | 1 | none | 0 | 0 |
| UDP blocked, wrong QUIC certificate pin in the offer | 1 | WebSocket, proof denied | 0 | 0 |

The three WSS trials attached in 850–926 ms from the start of browser
transport selection. Two decoded every picture. All six media trials
released all 220 C++ buffers. The browser saw the same QUIC shortfall
with and without the fallback race. The fixture is still short of an
end-to-end comparison against a live paired GameStream launch and capture.

### Browser fallback and fragment repair in one build

The same Chromium sampler and WASM build ran four paired loopback
fixture cases with 120 prerecorded H.264 access units and 400 Opus
packets. The fallback case left the offered UDP endpoint unresponsive.
The repair case removed one fragment of video sequence 0 and checked
the reconstructed bytes before decoding. This case selects QUIC
directly so a successful WSS session cannot satisfy the repair check.

| Case | Selected transport | Decoded pictures | Decoded Opus packets |
| --- | --- | ---: | ---: |
| Both endpoints ready | QUIC | 120 | 366 |
| Explicit WebSocket | WebSocket | 120 | 400 |
| UDP endpoint unresponsive | WebSocket | 120 | 400 |
| One QUIC video fragment removed | QUIC | 120 | 382 |

The integrated sender tests also passed with deferred keyframe requests
after a queue gap, live Opus send deadlines, and yields between live
video datagram bursts enabled together. The table reports decode
counts. The fixture does not measure physical display or audio output.

#### Replay timing and browser playout

Decode counts in the preceding loopback cases cannot establish continuous
playout. The disposable host replay used a relative sleep after each audio
and video unit. An A/B check kept the same media, WSS receiver, and browser
playout and scheduled the second variant against the clip's original source
timestamps. The 400 Opus packets span 2 seconds at their encoded rate.

| Opus replay clock | Host submission span | Opus received | Decoded | Scheduled | Missed scheduling |
| --- | ---: | ---: | ---: | ---: | ---: |
| Relative sleeps | 3,828 ms | 400 | 400 | 52 | 348 |
| Relative sleeps | 4,377 ms | 400 | 400 | 7 | 393 |
| Relative sleeps | 2,751 ms | 400 | 400 | 155 | 245 |
| Source timestamps | 1,996 ms | 389 | 389 | 389 | 0 |
| Source timestamps | 1,996 ms | 360 | 274 | 235 | 39 |
| Source timestamps | 2,002 ms | 390 | 377 | 377 | 0 |

Relative sleeps accumulated timer and scheduling delay. The source-clock
replay kept the clip's duration and exposed capacity limits under load.
The host producer rejected 11, 40, and 10 Opus packets in the three
source-clock trials. The worst trial also saw 86 browser decoder-queue
drops. These are headless loopback results with a silent output sink.

#### One write per reliable Opus record

The WSS sender writes the 16-byte record header with its Opus payload in
one bounded buffer. QMux fits the completed record in one stream frame and
one WebSocket message. The previous two writes created two stream frames
and messages per packet. Video still submits its header and borrowed
payload separately. The sender test checks the write boundaries and the
sequence numbers, timestamps, and bytes delivered to both streams.

The two sender variants ran the same source-paced 120-picture and
400-packet loopback fixture. Chromium and the host each had their own
CPU affinity. The browser used the same build and silent Web Audio sink
for each run.

| Opus writes per record | Opus received | Scheduled | Video received | Video drawn |
| --- | --- | --- | --- | --- |
| Two | 371, 400, 400 | 215, 2, 25 | 97, 120, 120 | 44, 45, 98 |
| One | 388, 399, 384 | 69, 2, 232 | 98, 120, 113 | 38, 81, 79 |

Every run drew video and scheduled decoded audio. One baseline run
failed the nonquiet signal assertion. Chromium decoder drops and host
producer drops varied across the trials. The results verify compatibility
and the smaller write count. They leave the latency comparison open.

#### Keep expired packets out of the browser decoder queue

Web Audio buffer sources discard a decoded block when its scheduled
start has already passed. The paired browser now checks the same deadline
before submitting encoded Opus to WebCodecs. AudioWorklet can play a
partially late block and retains its existing 120 ms expiry test.

A test-only 550 ms pause on Chromium's main thread began at the 60th
received Opus packet during the same source-paced WSS fixture. Six
audio-only playout trials kept network video traffic and disabled video
decoding to isolate the audio queue. The browser received 387–400 Opus
packets per run.

| Buffer-source behavior | Expired before decode | Decoder-queue drops | Decoded | Scheduled |
| --- | --- | --- | --- | --- |
| Previous | 0, 0, 0 | 129, 99, 154 | 271, 301, 233 | 53, 55, 39 |
| Skip expired at admission | 115, 74, 70 | 167, 82, 120 | 118, 244, 209 | 56, 15, 51 |

Skipping packets with elapsed deadlines reduced decoder work. In these
trials neither variant scheduled audio after the injected pause. The
video-decoding trials also varied and only one of three runs in each arm
passed the combined tone and canvas check. The overload recovery and
physical audio timing remain open.

#### Preserve source time across missing browser Opus packets

A WSS loopback trace omitted the twenty 5 ms Opus packets from 500 ms
through 595 ms. The input timestamps jumped from 495 ms to 600 ms.
Chromium's decoded timestamps continued from 495 ms to 500 ms. Scheduling
those timestamps would move every subsequent block 100 ms earlier on the
shared audio and video timeline.

The paired browser keeps each submitted Opus timestamp until its PCM
block is returned. The queue is bounded at 32 pending packets and the
sample checks that the decoder returned one block per submission.
A regression test supplies contiguous decoder timestamps for packets
with a source gap and verifies scheduling at the original sample positions.

The worklet now counts uncovered audio frames between rendered blocks, and
both canvas renderers report the longest monotonic interval between draws.
A repeat with 160×90 video received all 400 Opus packets and omitted the
same twenty packets before decode. Chromium reported a longest audio gap
of exactly 4,800 frames, or 100 ms at 48 kHz. The worker canvas reported
a 163.3 ms longest draw interval after a deliberate 150 ms pause.
In a second run, ten of the twenty packets were already missing on
arrival. Suppressing the other ten produced a single 4,800-frame audio gap.
The Chromium QUIC repeat with the same twenty-packet omission also
reported a 4,800-frame longest audio gap. The larger intervals between
canvas draws in that headless run include rendering and scheduling delay.

#### Firefox browser playback

A local headless Firefox 162.0.1 profile enrolled a browser key and used the
same paired offer, WASM receiver, H.264 and stereo Opus as Chromium. Firefox
used an internal Web Audio MediaStream destination and a private PulseAudio
null sink for the audio clock. The fixture used source-timestamp pacing, a
trusted loopback WSS certificate, and 5 ms Opus packets. Each sample used a
120-picture H.264 clip and 400 source Opus packets. Firefox used a 160×90 clip.
The Chromium regression sample used a 320×180 clip.

| Browser and path | H.264 units received | Canvas draws | Opus packets received | Audio blocks scheduled |
| --- | ---: | ---: | ---: | ---: |
| Firefox QUIC | 120 | 83 | 400 | 364 |
| Firefox WSS | 62 | 14 | 332 | 40 |
| Firefox QUIC with a fragment erased | 92 | 31 | 376 | 48 |
| Chromium 156 WSS | 120 | 97 | 400 | 154 |

Every sample observed nonquiet PCM in the worklet. The repair sample restored
the erased fragment's exact bytes. These first checks used different video
clips to verify the individual paths.

The same 160×90 clip then ran three times in each browser over each
transport. All 12 sessions authenticated, drew video and rendered nonquiet
audio. The table gives the median of three runs per row. Replay rejections
count source units the fixture discarded before sending because the sender
queue was full.

| Browser and path | Video / Opus received | Replay rejections, video / Opus | Canvas draws / audio blocks scheduled | Longest draw interval |
| --- | ---: | ---: | ---: | ---: |
| Firefox QUIC | 93 / 374 | 2 / 26 | 36 / 9 | 402 ms |
| Firefox WSS | 58 / 305 | 17 / 95 | 26 / 53 | 594 ms |
| Chromium QUIC | 85 / 306 | 24 / 92 | 53 / 270 | 616 ms |
| Chromium WSS | 76 / 301 | 23 / 99 | 62 / 292 | 615 ms |

The replay sender and headless browser shared the runner's two-CPU quota.
Sender rejections varied substantially, and the Firefox QUIC receiver
scheduled a median of 9 audio blocks despite receiving a median of 374
encoded packets. A matched performance comparison needs separately
provisioned sender and client machines with sustained motion. Safari and
physical display and audio timing remain unmeasured.

With the private null sink unavailable, Firefox's AudioContext stayed
suspended. The bounded startup returned an actionable playout error and
the same WSS run still reported 120 H.264 units and 399 Opus packets.

Two further Firefox QUIC pairs compared the main-thread canvas and the
dedicated video worker with the same replay. The worker drew 26 and 56
frames across its runs. The main thread drew 46 and 17. The shared runner
was throttled in 107–123 cgroup periods per sample, and sender rejections
varied across runs. The worker samples establish compatibility with
Firefox's OffscreenCanvas path.

#### Browser setup and media offer lifetime

Hermes gives a browser 10 seconds to claim a one-use media offer. A
headless Firefox run with the audio backend unavailable spent 5,315 ms
between receiving the offer and attaching over WSS. Preparing Web Audio and
the decoder before launch reduced that window to 123 ms. The same initial
audio setup still took 5,231 ms and returned a playout error before
launch. Both runs received all 120 video units. The patched run received
397 of 400 Opus packets.

`playout_init_ms` and `offer_response_to_attach_ms` report those two
intervals on the browser clock. This loopback test measured how much of
the offer lifetime the waiting browser consumed.
