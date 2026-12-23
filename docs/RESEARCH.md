# Transport research

[Issue #33](https://github.com/Open-Pantheon/hestia/issues/33) tracks two improvements.
HTTPS connection reuse can make the existing GameStream flows faster. QUIC and
WebTransport can support browser clients and keep a session alive when the
client changes networks. GameStream remains the compatibility path.

## GameStream startup

A fresh HTTPS request needs a TCP handshake, a TLS handshake, and an HTTP
request/response. Reusing a connection removes the handshakes on later requests
to that endpoint. Concurrent requests can hide some of the same latency.
These are round-trip estimates. Host processing, packet loss, and the time to
produce a first video frame also affect the result.

Hestia already [fetches artwork in parallel](https://github.com/Open-Pantheon/hestia/pull/126)
and [runs independent launch checks concurrently](https://github.com/Open-Pantheon/hestia/pull/128).
The [startup timing](https://github.com/Open-Pantheon/hestia/pull/138) and
[response framing](https://github.com/Open-Pantheon/hestia/pull/139) changes
provide measurement and parsing support for the next step.

1. Reuse a bounded number of idle HTTPS connections for explicitly selected
   read-only requests. Keep connections scoped to the paired host, port,
   authentication, and network route. Start with the Hermes API and measure
   what it saves before enabling reuse on GameStream endpoints.
2. Have Hermes opt in for successful paired reads such as server status,
   the app list, and artwork. Keep the current behavior for existing clients.
   On a stale pooled connection, a read can retry once on a fresh connection.
   Launch, resume, cancel, and other host mutations keep their single-attempt
   path. Their HTTP method alone is insufficient to identify a safe retry.
3. Verify older hosts, certificate and permission changes, and network route
   changes. Report new connections, reuses, stale retries, and latency from
   the same workloads used for the baseline.

### Packaged Hermes HTTPS comparison

The signed baseline from [#142](https://github.com/Open-Pantheon/hestia/pull/142)
and the signed reuse client from [#144](https://github.com/Open-Pantheon/hestia/pull/144)
were tested against Hermes `0.8.1+e36d94d` from the
[Ubuntu 24.04 package build](https://github.com/Open-Pantheon/Hermes/actions/runs/50608841446).
Each four-worker batch on the original reuse client received 18 of 20 covers.
The two failed handshakes attempted TLS session resumption. The corrected
client performed full TLS authentication on new sockets and kept negotiated
HTTP/1.1 connections open for eligible reads.

The candidate was rebuilt from `9c8700a` with the same NVHTTP fix as
`6f3f945`. A TUN relay delayed both directions between separate Linux
network namespaces. The table uses the mean RTT from ICMP probes and five
fresh CLI trials per build at each delay. Each workload entry gives median
and p95 in milliseconds. With five trials, p95 is the largest sample.

| Observed RTT (ms) | Host check baseline | Host check with reuse | Artwork batch baseline | Artwork batch with reuse |
| ---: | ---: | ---: | ---: | ---: |
| 5.3 | 136 / 213 | 156 / 189 | 785 / 1,062 | 169 / 242 |
| 54.6 | 644 / 728 | 526 / 634 | 1,729 / 1,921 | 526 / 661 |
| 108.5 | 1,161 / 1,475 | 953 / 1,023 | 2,564 / 3,066 | 860 / 1,027 |

Both builds received all 20 covers in all 15 trials. For the app-list and
artwork workload, median TLS handshakes fell from 21 to 5 and reused reads
rose from 0 to 16. A host check used two handshakes instead of three. The
5.3 ms profile had a slower candidate median host check. These measurements
cover a packaged host on simulated routes. Physical LAN and internet runs,
launch and resume timing, and sustained media measurements are still pending.

### Measure the baseline

Use a paired client and the same Hermes build, app, artwork library, codec,
resolution, and frame rate on each build under comparison. Use a library of
about 20 apps for the artwork test. Use a build with release timing output.
The first nightly after #139 accepted the timing flag but compiled out the
trace-level messages through the Linux VA-API dependency. A release timing
fix uses a level that remains compiled in. With the fix present, run these
from the same client.

~~~sh
hestia --timing status HOST
hestia --timing apps HOST --artwork
hestia --timing stream HOST APP --width 1920 --height 1080 --fps 60 --seconds 5 --count
~~~

For the stream command, run once with the app stopped and separately with the
app already running. The count-only first-frame timing measures when a frame
can be sent to the decoder. Use the graphical client or external measurement
for the time to display and for input-to-present latency.

Record the exact client and host revisions, path, and RTT. Begin on the LAN,
then repeat at roughly 50, 100, and 200 ms measured RTT. Compare fresh CLI
processes for cold runs. Measure warm requests within one process and label
them separately. Report sample counts, failures, median, and p95. Compare the
duration of the whole operation as well as DNS, TCP, TLS, and HTTP timing.
Record artwork counts and distinguish fresh launch from resume. These
paired-host measurements are still pending.

The [paired capture command](../tools/https-baseline/README.md#compare-two-cli-builds)
alternates builds for each workload and compares the status, app list,
artwork batch, and optional launch or resume timings. It also reports
TLS handshakes, reused HTTP exchanges, and stale reconnects on the same
route and host build.

The alternating command ran both builds three times with the same local
Hermes package (`e36d94d`) and 20 artwork files. It compared `c2d9c92`
with `9c8700a` plus the full-TLS change `6f3f945`. Every trial fetched
all 20 files, and the source pairing files remained byte-identical.

| Fixture path | Artwork batch median, before → after | Artwork batch p95, before → after | Median TLS handshakes, before → after |
| --- | ---: | ---: | ---: |
| Direct loopback | 107.48 → 20.92 ms | 115.54 → 44.62 ms | 21 → 5 |
| Loopback forwarding with 50 ms added in each direction | 1,821.75 → 732.70 ms | 1,983.25 → 867.50 ms | 21 → 5 |

Direct TCP connection setup took about 0.06 ms. The forwarding fixture's
HTTP request took about 104 ms from send to first response byte on an
open TCP socket. These measurements cover loopback and application-layer
delay. The physical LAN and Internet captures remain open.

### Paired client and Hermes response fixture

The Hestia candidate used the pinned Simple-Web-Server revision from Hermes
`733a73f`. Its HTTPS fixture served the Hermes paired-read response helper
with test certificates. The Hestia GameStream client used one connection to
discover the keep-alive advertisement. Warm status, the app list, and five
artwork reads used one additional TLS connection. The helper also preserved
framed responses for a legacy client, an omitted or closing Connection
header, and HTTP/1.0. The fixture exercised a closing mutation response and
an artwork error. Hermes checks the current paired-device record on each
GameStream request.

### Packaged Hermes RTSP launch and resume

The release CLI at `6a1d086` connected to Hermes `0.8.1+e36d94d` from the
[Ubuntu 24.04 package build](https://github.com/Open-Pantheon/Hermes/actions/runs/50608841446).
The host captured a 1920×1080 X11 display under Xvfb and encoded H.264 with
libx264. The client counted received frames. A TUN relay delayed IP packets in
both directions between two Linux network namespaces. Three fresh CLI runs
per cohort produced these medians and p95s in milliseconds. With three
trials, p95 is the largest sample.

| Operation | Observed RTT (ms) | RTSP through stream connect | First frame ready |
| --- | ---: | ---: | ---: |
| Launch | 4.4 | 51 / 68 | 782 / 995 |
| Launch | 73.9 | 777 / 887 | 2,414 / 2,724 |
| Launch | 100.8 | 1,773 / 1,778 | 4,362 / 5,011 |
| Resume | 10.7 | 56 / 83 | 517 / 1,615 |
| Resume | 51.4 | 788 / 791 | 1,903 / 2,651 |
| Resume | 100.7 | 1,640 / 1,649 | 3,544 / 4,136 |

At about 100 ms RTT, each of the seven RTSP exchanges spent roughly one RTT
opening TCP and another on the request and response. A separate five-second
stream sent a tone to the PulseAudio sink selected by Hermes. With libx264
video and Opus audio enabled, the client received 876 audio packets with zero
missing audio packets. The client counted packets and the first received video
frame. Playback quality, display presentation, sustained motion, and physical
LAN and internet measurements remain open.

### Negotiated RTSP socket preconnection

Hermes advertises support in its OPTIONS reply. The Hestia draft starts
opening the next socket during an exchange when the initial OPTIONS
transaction takes at least 40 ms. Requests still go out in order. A missing
capability or an unusable speculative socket leaves the rest of the handshake
on the serial connection path.

The comparison used the Ubuntu 24.04 package built for Hermes #282 and one
Hestia test binary with a benchmark switch for the optimization. Each row
alternated three cold launches per variant. The host captured a 1080p60 X11
fixture and the client counted frames. The RTT column is the median of four
ICMP probes on each shaped link.

| ICMP median RTT | Median stream connect, serial → preconnect | Median launch to first frame ready |
| ---: | ---: | ---: |
| 3.5 ms | 61 → 54 ms | 568 → 510 ms |
| 60.1 ms | 945 → 553 ms | 2,569 → 2,377 ms |
| 101.7 ms | 1,534 → 1,031 ms | 3,728 → 3,206 ms |

All 18 launches succeeded. The connection phase stayed serial in both
variants at 3.5 ms because OPTIONS was below the threshold. That RTT profile
had one 184 ms ICMP outlier. At 101.7 ms the total wait in the seven TCP
connect phases fell from 708 ms to 203 ms. The rest of first-frame ready
includes host app startup and capture. These samples use simulated delay
and a headless fixture. Physical network and presentation measurements
remain open.

[Hestia client draft](https://github.com/PunkUnity/hestia-rs/pull/10) ·
[Hermes CI package](https://github.com/Open-Pantheon/Hermes/actions/runs/50621173091)

### HTTPS artwork fixture

Five runs per delay used a paired HTTPS fixture, one app list and 20 covers
with four artwork workers. The fixture injected delay into the payload
exchange. The medians cover the app list and cover fetches.

| Injected RTT | Fresh HTTPS | Negotiated reuse | TLS connections |
| --- | ---: | ---: | ---: |
| 50 ms | 906 ms | 608 ms | 21 to 5 |
| 100 ms | 1,721 ms | 1,183 ms | 21 to 5 |

### Release CLI compatibility matrix

The baseline release CLI combined Hestia `d52ca7a` with the release timing
fix. The candidate added the API and GameStream artwork reuse patches. Both
ran the existing startup collector in fresh processes against a paired TLS
fixture. The proxy delayed payload bytes in both directions. TCP handshakes
stayed on loopback. The fixture enabled `TCP_NODELAY` on accepted sockets to
match Hermes. The fixture served a 20-app library with synthetic artwork.

Each cell gives the app list plus artwork median and p95 in milliseconds over
five samples. With five samples, the reported p95 is the largest sample.

| Configured payload round trip (ms) | Baseline | Candidate, no host offer | Candidate, host offer |
| ---: | ---: | ---: | ---: |
| 0 | 112 / 164 | 67 / 162 | 31 / 36 |
| 50 | 1,071 / 1,114 | 742 / 767 | 517 / 543 |
| 100 | 2,105 / 2,226 | 1,618 / 2,036 | 1,054 / 1,159 |
| 200 | 3,727 / 3,845 | 2,738 / 2,804 | 1,879 / 1,913 |

Every app-list run fetched all 20 covers. The candidate used 21 TLS
connections without the offer and five with it, reusing connections for 16 artwork
reads per sample. When the fixture closed each artwork connection after
advertising keep-alive, the candidate fetched all 20 covers with 16 successful
stale retries per sample. The status check in each candidate mode used two
TLS connections and one reused API request. The baseline used three TLS
connections.

At 200 ms of configured payload delay, the same candidate completed the app
list and artwork in a median of 2.74 s without the offer and 1.88 s with it.
The matrix covers the release client, negotiation, and stale-connection
fallback against the fixture. Physical LAN and internet measurements remain pending.

### Packet-level LAN and internet simulation

A userspace TUN relay joined separate Linux network namespaces. It delayed
IP packets in each direction, including TCP and TLS handshakes. ICMP probes
measured the resulting RTT. The fixtures used signed release CLI builds from
[#142](https://github.com/Open-Pantheon/hestia/pull/142) and
[#144](https://github.com/Open-Pantheon/hestia/pull/144).

Each workload used five fresh-process trials per build and four artwork
workers. The table gives median wall time per operation. All app-list runs
returned 20 covers. App list plus artwork used 21 TLS handshakes in the
baseline and five with reuse across all four RTT profiles. Host check used
three and two handshakes, respectively.

| Measured RTT | Host check before / after | 20-cover batch before / after |
| ---: | ---: | ---: |
| 2.8 ms | 105 / 82 ms | 299 / 49 ms |
| 50.7 ms | 548 / 457 ms | 1158 / 416 ms |
| 102.4 ms | 1037 / 826 ms | 2109 / 727 ms |
| 201.1 ms | 2044 / 1622 ms | 4158 / 1431 ms |

The launch fixture served a prerecorded frame through Hestia's GameStream
test host. The table gives median first frame ready for decoding over three
trials per build. The launch and resume workloads used five TLS handshakes
with either build.

| Operation | Measured RTT | First frame ready before / after |
| --- | ---: | ---: |
| launch | 4.5 ms | 149 / 136 ms |
| launch | 51.0 ms | 1641 / 1594 ms |
| launch | 101.1 ms | 3208 / 3113 ms |
| resume | 101.5 ms | 3107 / 3199 ms |

The native status probe from [#145](https://github.com/Open-Pantheon/hestia/pull/145)
used the linked [Hermes adapter](https://github.com/Open-Pantheon/Hermes/pull/277)
and a fixture for paired capability discovery. The status clock starts
after discovery. Each row contains five runs.

| Measured RTT | UDP | WebTransport selected | Median status time |
| ---: | --- | ---: | ---: |
| 3.8 ms | available | 5/5 | 70 ms |
| 102.8 ms | available | 3/5 | 483 ms |
| 102.5 ms | blocked | 0/5 | 507 ms |

The probe used GameStream when the capability advertisement was absent and
refused status after pairing was revoked in each profile. Physical-network
timing, production capture, decoding and presentation require a deployed
host and a client.

### LAN and internet measurements

Record the path for every run. Use the same app, scene, resolution, frame
rate, hardware decode mode, and display mode across builds. Include LAN,
a real internet path, and a VPN path when available. Keep emulated delay,
loss, jitter, and reduced MTU results grouped by profile.

Measure each stage that the client and host can timestamp in their own clocks.

| Stage | Measurements |
| --- | --- |
| Startup | Host check, launch and resume, app list and artwork, first frame ready |
| Host media | Capture-to-encode and encode-to-send time, frame cadence, encoder queue |
| Transport | RTT and variation, receive-to-assembly time, loss, recovery, connection fallback |
| Client video | Decoder queue, decode time, frame-to-present time, drop count and visible frame gaps |
| Client audio | Decode and queue time, underruns, rendered gaps, output route |
| End to end | Input-to-visible-response time and audio/video sync with a common clock or external measurement |

Report median, p95, sample count, and failures per path and stage. Include p99
or worst case for visible stalls where there are enough samples. Run a second
pass with sustained motion to expose queue growth. Measure first-frame-ready
and first-frame-present separately. Keep timing traces from different clocks
out of an end-to-end sum unless the clocks were synchronized and their
measurement error was recorded.

### RTSP connection overlap experiment

The current handshake opens seven sequential TCP sockets. A local experiment
started connecting the next socket while receiving the current response. Each
RTSP request still waited for the preceding request to finish. The comparison
alternated three cold launches per variant at each delay, using one Hestia
binary and the same packaged Hermes host under Xvfb. Delay was shaped in an
isolated network fixture.

| Measured RTT | Median stream connect, serial → overlap | Median TCP wait per handshake | Median first frame ready |
| ---: | ---: | ---: | ---: |
| 3.5 ms | 65 → 64 ms | 20 → 6 ms | 745 → 1,143 ms |
| 72.5 ms | 801 → 476 ms | 369 → 51 ms | 2,294 → 2,055 ms |
| 103.2 ms | 1,574 → 943 ms | 721 → 104 ms | 3,967 → 3,897 ms |

All 18 launches succeeded. Total first-frame time includes variable app
startup and capture time. The prototype ran from the first OPTIONS exchange.
A negotiated implementation would need to learn host support before opening
an extra socket, so this experiment represents an upper bound on the number
of exchanges it could overlap. The later negotiated implementation ships in
[Hestia #153](https://github.com/Open-Pantheon/hestia/pull/153) and
[Hermes #282](https://github.com/Open-Pantheon/Hermes/pull/282).

## WebTransport and protocol v2

The [transport design](https://github.com/Open-Pantheon/hestia/issues/33) uses
Quinn with rustls and the ring provider on native platforms. Use the native and
browser backends of [web-transport](https://github.com/moq-dev/web-transport)
behind a common protocol API. The native transport owns its Tokio runtime.
The shared protocol can also run with the browser's event loop. The proposal
links a Rust static library into Hermes through its C ABI and CMake, so the
encoder can hand frames to it in-process.

1. Start with an opt-in WebTransport control endpoint on one UDP port. Advertise
   it via authenticated capabilities and prove a read-only request with a paired
   native client. Keep GameStream available when UDP is blocked or the host
   lacks the feature. Require a completed handshake for state-changing
   operations. Any later early-data experiment is limited to explicitly
   allowlisted read-only operations.
2. Test browser pairing and certificate rotation. Browser WebTransport cannot
   use the native GameStream client certificate. Evaluate application
   credentials and distribution of the WebTransport certificate hash via the
   trusted pairing flow. Verify Chromium, Firefox, and Safari separately.
3. Carry control and input on reliable streams and deadline-sensitive media in
   datagrams. Bound queues, pace datagrams, and keep packet repair within the
   playback deadline. Measure congestion control and migration under load
   before selecting defaults. Compare Android APK size, runtime thread count,
   CPU use, and power consumption before enabling the new transport by default.

The [QUIC prototype and validation matrix](QUIC-VALIDATION.md) records the
existing evidence and what still needs a host, a client, or a browser.
