# Hestia WebTransport

This crate contains the status exchange, the native and browser endpoints, and
the media and gamepad streams for
[Hestia #33](https://github.com/Open-Pantheon/hestia/issues/33).
The native client uses the existing GameStream host pin and client identity
over Quinn and rustls. The status exchange also builds against the browser
WebTransport backend.

The native listener takes the host certificate and key at bind time and checks
the current pairing registry through a host-supplied callback. A certificate
lookup during TLS admission supplies the trust decision. Rustls still validates
the certificate and handshake. Once a peer is authenticated, the listener
checks the peer certificate and current socket address before dispatching each
status request. The caller supplies the runtime and shutdown signal. The
listener bounds concurrent sessions, negotiation time, and message size.

The Hestia command-line client uses this crate through its optional
`webtransport-status`, `webtransport-video` and `webtransport-media` features,
which are off by default. The media player is in `hestia-core`, behind its
`webtransport-media` feature. The Hestia app always contains that player and
uses it when **Streaming protocol** in its settings is WebTransport. The crate
stays outside the main Cargo workspace and has its own lockfile. The
[control spike](../../tools/webtransport-control-spike/README.md) is the
standalone native and browser build harness and also has its own lockfile.
When a dependency of this crate changes, update both lockfiles and the main
workspace's.

Hermes links the crate through the C ABI in builds with its optional
WebTransport feature. It runs the listeners for the life of the host and
advertises a port only after the listener binds it. Each listener is off until
its port is configured. A launch keeps its GameStream audio and video, so the
client can use them when the mirror is missing or ends.
[QUIC validation](../../docs/QUIC-VALIDATION.md) records what has been tested.

## Browser admission

`browser_auth` identifies the enrolled P-256 key and verifies a fresh
Web Crypto signature over a domain-specific challenge containing the
listener's certificate hash. The host-side admission function checks the
exact CONNECT path and requires one matching Origin header before accepting
WebTransport. It returns a browser session only after verifying the proof
and checking the supplied key approval and current peer address. Callers can
recheck approval before dispatching requests.

`BrowserListener` binds a dedicated status endpoint and reports the bound
address and certificate hash. It caps handshakes and authenticated sessions
at 16 in total, applies connection and request deadlines, and checks current
approval before each status response. The caller supplies the short-lived
TLS identity, approved origin, and live enrollment policy. Shutdown drains
and releases the socket so a caller can rebind with a replacement identity.
Hermes replaces its browser identity this way every 12 hours.
The Chromium status fixture uses this listener. Its media fixture uses the
shared admission function with a loopback TLS identity and one approved key.

With the optional `browser-websocket` feature, `BrowserWebSocketListener`
serves the same control path over WSS for networks that block UDP. It uses the
same origin, key approval and single-use tickets as the QUIC endpoint, but its
own browser-trusted certificate. Media is sent on reliable streams, and the
gamepad stream is not available. If accepting a connection fails, for example
because the host has no free file descriptors, the listener pauses and tries
again.

## Hermes C ABI

A native static library with the optional hestia-webtransport feature
hermes-abi exports the functions in [hestia_webtransport.h](include/hestia_webtransport.h).
The caller supplies PEM buffers, an IP and port, and a synchronous current
pairing lookup. Start reports the bound port after the worker binds the socket.
Stop consumes the handle and joins the worker, so the caller can release
its registry after stop returns. The listener limits the graceful UDP drain.

Run the ABI integration test from the repository root.

~~~sh
cargo test --locked --manifest-path tools/webtransport-control-spike/Cargo.toml --test abi
~~~

The test covers an occupied port, the authenticated status request, a media
offer and live origin policy, shutdown, and rebinding the UDP port. It needs
IPv6 on the test machine.

A host that knows which pictures are keyframes submits each picture as
`HESTIA_WEBTRANSPORT_VIDEO_KEYFRAME` or `HESTIA_WEBTRANSPORT_VIDEO_DELTA`. After
a loss, the QUIC sender then drops the pictures that need the lost one until
the next keyframe. `HESTIA_WEBTRANSPORT_VIDEO` still works, but the sender can
recognise only H.264 keyframes by itself.

### Browser status C ABI

`hestia_webtransport_browser_start` takes one short-lived browser TLS leaf,
its key, the approved origin, and a live browser public-key authorization
callback. It binds the dedicated `/hestia/browser/control` endpoint and returns
the UDP port and SHA-256 certificate hash after startup. `browser_stop`
consumes the handle and waits for callback completion. A host can start a
replacement listener with a new identity and publish the new port and pin
through its trusted enrollment flow.

`hestia_webtransport_browser_start_with_websocket` also starts the WSS
endpoint and reports its startup status separately. The QUIC endpoint starts
even if WSS cannot. Without the `browser-websocket` feature the status is
`HESTIA_WEBTRANSPORT_WEBSOCKET_UNAVAILABLE`.

### Browser media offers

After authorizing a launch for a specific enrolled browser key, the host can
call `hestia_webtransport_browser_prepare_media` to obtain a single-use
ticket and an encoded source. A proved browser session claims the ticket
using the existing media attach exchange. The browser offer registry keys
ownership to the approved public key. The native offer registry keys
ownership to the paired leaf certificate. Only the browser key associated
with the offer can claim it, and the listener checks current approval and
route policy during media delivery. `hestia_webtransport_browser_cancel_media`
cancels a pending offer. Producers use the existing encoded submit and release
functions.

## Gamepad stream

A host can enable one controller for an individual media offer with
`EncodedSource::enable_gamepad`. The returned consumer belongs to that
launch. Its host adapter must check the running session's controller
permission before applying an update and release the device on
`GamepadEvent::Ended`. The Hermes adapter uses `hestia_webtransport_enable_gamepad`,
`hestia_webtransport_poll_gamepad` and `hestia_webtransport_release_gamepad`
to consume the stream from its input task pool. It enables the stream
when an authorized browser launch explicitly requests controller input.

After a media claim, `open_gamepad` opens one reliable bidirectional
stream and writes `HESTIA/2 GAMEPAD`. The host replies with `READY` or
`DENIED` and finishes its send half. An admitted client writes fixed
13-byte states on its send half. The first byte is 1 for connected or
0 for disconnected. A connected record carries little-endian standard
GameStream button bits, two unsigned trigger values, and four signed
little-endian stick axes in left X/Y then right X/Y order. The remaining
bytes of a disconnected record are zero.

A launch allows one accepted stream. The listener checks the live peer
policy when opening it and for each update. The host queue holds 32 states
in order. Closing the stream, ending its media session, sending an invalid
record or exceeding queue capacity releases the controller and clears the
pending states. The regular GameStream connection can keep running when
an input stream ends or the offer allows media only.
