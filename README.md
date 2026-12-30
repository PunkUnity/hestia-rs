# Hestia

**Download the newest version:**

[![Download for Android (APK)](https://img.shields.io/badge/Android-APK-3DDC84?style=for-the-badge&logo=android&logoColor=white)](https://github.com/Open-Pantheon/hestia/releases/download/nightly/hestia-android-universal.apk)
[![Download for Linux PCs (x86_64 AppImage)](https://img.shields.io/badge/Linux%20PC-AppImage-1793D1?style=for-the-badge&logo=linux&logoColor=white)](https://github.com/Open-Pantheon/hestia/releases/download/nightly/Hestia-x86_64.AppImage)
[![Download for Linux on ARM64 (aarch64 AppImage)](https://img.shields.io/badge/Linux%20ARM64-AppImage-1793D1?style=for-the-badge&logo=linux&logoColor=white)](https://github.com/Open-Pantheon/hestia/releases/download/nightly/Hestia-aarch64.AppImage)

Other files, checksums and how to install: [Download](#download).

A game-streaming client for [Hermes](https://github.com/Open-Pantheon/Hermes), written
in Rust: a modular core with the whole protocol stack in pure Rust, a UI in
[Slint](https://slint.dev) that sits behind a port (so the toolkit can be
replaced), and Linux on Wayland and Android (phones, tablets, Android TV) as
the first targets.

Hestia is made for Hermes. It speaks GameStream because that is what
Hermes speaks today, and uses Hermes' **Hestia protocol v1** extensions on
top of it: capabilities, session preparation, virtual displays, diagnostics,
clipboard and server commands. A protocol of its own, sturdier and faster
over WAN, is a goal for the distant future; until then, GameStream it is.

Sunshine and Apollo speak GameStream too, so Hestia may connect to them,
but only as a side effect: they aren't a target, nothing is tested against
them, and features are designed around what Hermes offers. Likewise on the
desktop, the target is **Wayland**; X11 isn't one.

> **Status: prototype.** It streams from Hermes hosts on Linux and Android
> (nightly builds below). Noticeable lag remains and is being studied: the
> stream reports and the live diagnosis exist to pin it down. See
> [docs/ROADMAP.md](docs/ROADMAP.md).

## Download

Every push to `main` that passes CI replaces the **[`nightly`](https://github.com/Open-Pantheon/hestia/releases/tag/nightly)**
pre-release. These links always give the newest files:

| File | For |
| --- | --- |
| [`hestia-android-universal.apk`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/hestia-android-universal.apk) | any Android device: phones, tablets, Android TV, Chromebooks (all four ABIs) |
| Android only: [`arm64-v8a`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/hestia-android-arm64-v8a.apk), [`armeabi-v7a`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/hestia-android-armeabi-v7a.apk), [`x86_64`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/hestia-android-x86_64.apk), [`x86`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/hestia-android-x86.apk) | a smaller APK for one ABI (most phones: `arm64-v8a`) |
| [`Hestia-x86_64.AppImage`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/Hestia-x86_64.AppImage), [`Hestia-aarch64.AppImage`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/Hestia-aarch64.AppImage) | Linux GUI with the PyroWave runtime in one executable (same system requirements as the tarball) |
| [`hestia-linux-x86_64.tar.gz`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/hestia-linux-x86_64.tar.gz), [`hestia-linux-aarch64.tar.gz`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/hestia-linux-aarch64.tar.gz) | Linux GUI and CLI on Wayland (needs glibc 2.36 or newer, as in Debian 12, plus ALSA and fontconfig) |
| [`ui-screenshots.zip`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/ui-screenshots.zip) | the screens, rendered headless (phone and desktop) |
| [`SHA256SUMS`](https://github.com/Open-Pantheon/hestia/releases/download/nightly/SHA256SUMS) | checksums |

[Download theme packs](docs/THEME-DOWNLOADS.md)

On Linux, choose the download matching `uname -m` (`x86_64` or `aarch64` for ARM64).
To install the AppImage:

1. Put it where it can stay, such as `~/Applications`.
2. Allow it to run: in the file manager, open its Properties and turn on
   **Executable** (or run `chmod +x Hestia-*.AppImage`).
3. Open it once. From then on **Hestia** is in the app menu.

After an update or a move, open the new file once and the menu entry follows
it. To remove Hestia, delete the AppImage; its menu entry goes away with it
(after the next login at the latest). To remove only the entry, delete
`~/.local/share/applications/hestia-rs.desktop`; Hestia does not add it again.

If FUSE is unavailable, start it once from a terminal with
`--appimage-extract-and-run`; the menu entry then does the same.

Everything else is optional and only enables a feature when present: VA-API
(libva) and, on ARM boards, GStreamer for hardware decoding; EGL/OpenGL for
GPU drawing. Without a working OpenGL driver the GUI restarts itself once
with Slint's software renderer (setting `SLINT_BACKEND` picks one yourself).

With the tarball, extract the entire directory and launch `./hestia/hestia-app`.
Keep its sibling `lib/` directory with the binaries when moving them. The
`hestia` executable is the CLI.

The release notes list the commits since the previous nightly; Settings →
About in the app shows which commit a build is.

Nightly APKs are always signed with the same certificate, so each one installs
over the previous one. Its SHA-256 fingerprint, as `apksigner verify
--print-certs` shows it:

```
a76f6edbd5bfffbc6953f90673b8487c6029398db16f67ae9f6b2da84a2f6b0b
```

## Features

### Hosts and pairing

- **Discovery** on the LAN over mDNS (`_nvstream._tcp`), or add a host by IP
  or name. **Wake-on-LAN**: tapping an offline host wakes it (once its MAC
  address is known) and waits for it to come up.
- **Pairing** with the classic client PIN (typed into the Hermes web UI) or
  with Hermes' **OTP** (PIN and passphrase shown by the host).
- **One host, every address**: the pairing belongs to the host, not to an IP.
  The same PC reached over the LAN, over a VPN such as Tailscale, by name or
  at a new DHCP address stays one paired host. Each check asks all of its
  addresses at once and uses the LAN when you're on it.
- **IPv6 first**: on dual-stack networks IPv6 is preferred, unique-local
  addresses first, and an IPv6 global address of your own network counts as
  LAN. Discovery and Wake-on-LAN also work on IPv6-only networks. Connections
  race IPv6 and IPv4 (Happy Eyeballs), so a broken IPv6 path costs a quarter
  of a second, not a timeout.
- **Apps**: list with box art and the running app marked; launch, resume and
  quit; "back" while starting cancels the launch.

### Hermes

- **Session preparation** before launch: virtual display size, HDR, scale
  factor, Gamescope session.
- **Host tools**: display status and recovery, server commands (with
  confirmation where Hermes asks for one), clipboard send/fetch, this
  device's permissions, diagnostics, the readiness preflight (failures first,
  also summarised on the host card), runtime status (encoder, sessions,
  pipeline), the full diagnostic report and a shortcut to the web UI.
- **Stream provenance**: after the first frame, a banner shows what the host
  actually uses (GPU, encoder, capture path); it goes into the report too.
- **Clipboard sync** (Settings → Clipboard sync): while streaming, what's
  copied on either side can be pasted on the other; the stream menu also
  sends or fetches it once. Android reads the clipboard only when it changed;
  Linux uses wl-clipboard or xclip. GNOME gives it out to the window in front
  only, so there Hestia reads it when you come back to the stream. It does the
  same on KDE Plasma 6.5 and newer with a wl-clipboard older than 2.3.

### Streaming

- **Protocol** in pure Rust: RTSP handshake (plain and `rtspenc://`), SDP,
  AES-GCM control stream over a built-in ENet client, video RTP reassembly
  with Reed–Solomon FEC (byte-compatible with nanors), IDR recovery, a video
  watchdog, Opus audio (AES-CBC), and input packets (keyboard, text, mouse,
  scroll, touch, pen, gamepad).
- **Video** ([docs/VIDEO.md](docs/VIDEO.md) has the whole pipeline):
  - *Android*: MediaCodec (H.264, HEVC, AV1) renders into GPU buffers the UI
    draws directly, with no CPU copy (Settings → Zero-copy video). Without
    it, pictures are read back on the CPU; OpenH264 is the last fallback.
  - *Linux desktop*: VA-API (H.264, HEVC, AV1) decodes into GPU memory the
    window draws in place, shared as DMA-BUFs: no copy at all (Settings →
    GPU colour conversion). Without EGL DMA-BUF import the pictures are
    copied out, and without a usable VA-API device (or with Settings →
    Hardware decoding off) OpenH264 decodes H.264 in software, with the GPU
    converting its YUV planes to RGB while drawing them, or the CPU when
    that's off or unavailable. H.264 stays on offer when the device only
    decodes other codecs, and a hardware H.264 decoder that fails mid-stream
    hands over to OpenH264 at the next keyframe.
  - *Linux on ARM boards* (no VA-API): GStreamer's V4L2 and Rockchip MPP
    H.264 decoders when the system has them, else OpenH264 (with NEON, like
    the colour conversion).
  - Decoding runs on its own thread and never drops a compressed frame for
    being late (dropping one would cost a keyframe): bursts decode through
    and only the newest picture is shown. Keyframe requests back off when
    they don't fix a failing decoder, but not for one that only fell behind.
- **Audio**: stereo, 5.1 and 7.1 Opus. On Linux, surround uses the speaker
  layout reported by the default ALSA device. If stereo playback fails
  during a stream, Hestia retries with the default buffer size and then
  tries direct ALSA playback on Linux. On Android, AAudio uses
  positional surround on Android 12L (API 32) and newer. Playback falls
  back to 5.1 or stereo when the requested layout cannot be opened; Android
  can also mix the stream to fit the current route.
- **Microphone**: "Send this device's microphone" under Host options (off by
  default) lets programs on the host, such as a game's voice chat, hear it
  while you stream. It is mono Opus over Apollo's microphone protocol,
  always encrypted, and works with hosts that offer it: in Hermes, turn on
  "Stream the client's microphone" (up to 0.8.1 it reaches independent
  sessions only). Hestia says so when the host does not take it. It opens
  when the picture appears, and a short notice tells you that it is on. The
  stream's menu mutes it, which closes the device. On Android it is also closed
  while Hestia is off the screen, but stays on in a picture-in-picture window.
  Android asks for the microphone permission when you save the setting, needs
  Android 10 or later to encode it, and removes the device's own sound from it.
  On Linux the system's default input is used; wear headphones, or the host
  hears its own game through your speakers.

### Input

- **Keyboard** by physical key (scancodes, so the host's own layout
  applies), with text from on-screen keyboards. **Mouse** absolute (the
  host's cursor goes where you point) or, on the desktop, captured for games
  (stream menu → Mouse, or `Ctrl+Alt+Shift+Z`): the pointer is locked on
  Wayland, confined to the window on X11, and the host gets relative
  motion. If the compositor refuses, the mouse stays absolute. Buttons and
  scroll. `Ctrl+Alt+Shift+Q` disconnects, `Ctrl+Alt+Shift+S` toggles
  statistics, `Ctrl+Alt+Shift+M` opens the stream menu; Settings changes the
  shortcuts. On Linux they go by the letter printed on the key, whatever the
  layout.
- **System keys** (Wayland): in full screen, Alt+Tab, Super and the desktop's
  other shortcuts go to the host. Open the stream menu to get them back. GNOME
  asks for permission first, and Super+Esc takes them back there. **Settings →
  Keyboard shortcuts → Send system keys to the host** turns this off.
- **Streaming a PC to itself** shows the picture only. The host would hand
  input back to Hestia's own window, and record the sound Hestia plays, over
  and over. `HESTIA_SAME_PC_INPUT=1` turns both on, for a host session with
  its own desktop, input and sound.
- On **Linux touchscreens**, tap a host or app to open it. Drag to browse
  the grid or hold a host to open its options.
- In **Steam's game mode** (gamescope), Hestia fills the screen and sizes
  its interface for a handheld or a TV. Set `SLINT_SCALE_FACTOR` in the
  launch options to choose another scale.
- **Touch modes** (stream menu, remembered): *trackpad* (default; tap
  clicks, hold right-clicks, tap then drag drags), *mouse* (the cursor goes
  where you touch) and *touchscreen* (every finger reaches the host as a real
  touch). Two-finger tap right-clicks, two-finger drag scrolls, three-finger
  tap opens the keyboard.
- **On-screen controller** (stream menu, remembered): sticks (tap for
  L3/R3), d-pad, A/B/X/Y, bumpers, analog triggers, Back/Home/Start, every
  finger independent; under the picture in portrait. It takes a controller
  slot like a physical one.
- **Game controllers**: up to four, with rumble. To stop it on this device,
  turn off **Settings → Controllers → Controller rumble** and select **Save**.
  Do that if a TV restarts its apps when a controller rumbles. On desktop
  Linux, controllers are read straight from evdev (no SDL or libudev), with
  force feedback and hot plugging. Virtual keyboards that announce gamepad
  buttons (uinput tools) don't take a slot. Outside a stream on Linux and
  Android, use the D-pad to navigate menus, A to confirm and B to go back.
  Linux also supports the left stick. Hold a direction to repeat, press LB/RB
  to page through hosts or apps and jump between settings groups, or press X on
  a host to open its options.
- **Navigation sounds** play when you move, confirm or go back with a
  keyboard, controller or TV remote. To mute them on this device, turn off
  **Settings → Appearance → Navigation sounds** and select **Save**.
- **Motion sensors** (gyroscope and accelerometer) reach the game when the
  host's virtual controller has them. Hermes creates a DualSense for a
  DualShock 4 or DualSense, and a Switch Pro for a Switch Pro. Games
  then show that controller's buttons. To keep an Xbox controller without
  motion, choose one in **Settings → Controllers → Virtual controller**.
  - *Linux*: works with **Direct**, as Steam Input's virtual controllers have
    no motion sensors. Most systems only let the `input` group read the
    sensors. To allow whoever is at the screen, install the rule that comes
    with Hestia, then reconnect the controller:

    ```sh
    sudo cp 70-hestia-motion.rules /etc/udev/rules.d/   # packaging/linux in the source
    sudo udevadm control --reload
    ```

    Without access, the app log says so and the buttons keep working.
  - *Android*: controllers with their own sensors need Android 12 or newer.
    **Settings → Controllers → Use this device's motion sensors** lends the
    phone's or handheld's to the on-screen controller and to controllers
    without any. It's off by default.
- **Controller source on Linux** defaults to **Direct**. Choose a source
  in **Settings → Controllers → Controller source** and select **Save**.
  The change takes effect immediately for menus, the tester and streaming
  on this device, across all hosts.
  - **Direct** ignores Steam Input virtual controllers.
  - **Auto** prefers direct controllers and falls back to Steam Input.
  - **Steam Input** uses only Steam's virtual controllers.
  - **All** keeps both sources for mixed setups and can duplicate input.

  For a temporary override, set `HESTIA_GAMEPAD_SOURCE` to `direct`,
  `auto`, `steam` or `all`. The override lasts for that run only.
  In `direct` mode Hestia skips Steam virtual gamepads and asks Linux
  for exclusive access to the selected gamepads while the window has
  focus. Switching windows releases them. If access fails, Hestia logs
  a warning and keeps reading in shared mode. If Direct finds no usable
  controller but Steam Input has one, as in Steam's game mode on some
  handhelds, Home offers to switch to Steam Input, once per run. In the
  menus, matching controller and keyboard actions within 80 ms count as a
  single press.
  For confirmation, Hestia also filters a matching Enter or Space during
  the first frame of the new page and for 160 ms afterward. A second
  press on the same controller still works immediately.
- **Controller shortcuts** are off by default. In **Settings → Controller
  shortcuts**, select Disconnect, Toggle statistics, Toggle controller
  mouse, Open the stream menu or (on desktop) Toggle mouse capture. Hold two
  or more buttons on one controller, then release to save. Press B alone to
  cancel. Choose Edit to change or disable a combination. Keyboard shortcuts
  keep working alongside them.
- **The stream menu works with a controller.** The D-pad or left stick moves,
  A selects, and B or the combination that opened it closes it. The host sees
  every controller at rest until then.
- To use a controller as a **mouse during a stream**, assign a combination
  such as Back + R3 to **Toggle controller mouse**. Press it to switch that
  pad between gameplay and mouse control. The left stick moves the cursor,
  the right stick scrolls, and A and B act as the left and right mouse
  buttons. Hold A while moving to drag. Other pads keep working as usual.
- **Keyboard bar** in the stream menu: a text field (opens the on-screen
  keyboard) typed on the host, plus Esc, Tab, Enter, Backspace, Win,
  Alt+Tab and Alt+F4.

### Stream screen

- Picture scale (fit, fill or stretch), pinch zoom up to 4× with two-finger
  pan, full screen, orientation (Android: landscape, portrait or the
  device's), an optional menu button (without it, Back opens the menu on
  Android and `Ctrl+Alt+Shift+M` on Linux, or a controller shortcut on both).
- On supported Android phones and tablets, going Home while streaming opens
  a picture-in-picture window with video and audio. Expanding it returns to
  the same stream. Closing it disconnects and leaves the game running on the host.
- When the connection to the host is lost, Hestia resumes the same app by
  itself, once per launch, and says so. It starts new attempts for up to
  30 seconds, at the host's other saved addresses too when the network changed;
  Back cancels it. An app that is no longer running is not started again. If it
  fails in picture-in-picture, the small window closes, as when any stream ends
  there; the reason is in the saved stream report.
- The screen stays on while a stream runs, also when you only use a controller
  (Android, and Linux on Wayland).
- Statistics overlay, "Fix picture" (asks for a fresh keyframe), disconnect
  or quit the app.
- Android asks before a stream when Bluetooth is on and the Wi-Fi is on
  2.4 GHz: the two share that band, and Bluetooth headphones in particular
  make the picture stutter and the sound drop out. Streaming over the
  router's 5 GHz network, leaving 2.4 GHz to Bluetooth, avoids it. The
  session report says when Bluetooth was on and where the audio played.

### Settings

- **Appearance** offers seven built-in themes and loads shared ZIP theme packs.
  Choose Flame, Pulse, Orbit or Still for the loading screen and preview it
  in Settings. [Theme packs and builder](docs/THEME-PACKS.md)
- **Presets**: Fast (≤1080p60), Balanced (native, ≤60 fps), Quality (native
  resolution and refresh, more bitrate) and Battery saver (720p30), computed
  from this device's display (its DRM connector and the compositor's current
  refresh rate on Linux, `Display.Mode` on Android) with the bitrate table of
  [Hestia](https://github.com/MrOz59/Hestia), the Moonlight-Qt-based desktop
  client. A preset follows the screen: after plugging in another one, changing
  its mode or moving Hestia to it, the next stream fits it (on X11 only after
  plugging one in). On Wayland a running stream starts again to fit, if Hermes
  says that the app goes on meanwhile.
  Editing resolution, frame rate or bitrate by hand switches to Custom, which
  stays as it is; **custom resolution** takes any size (e.g. 2560x1080).
- Codec, bitrate, HDR, audio layout, virtual display, Gamescope session,
  audio on the host, microphone, game optimisation, clipboard sync, decoding
  options.
- **Stream profiles**: the video, audio and host options saved under a name
  ("Couch TV", "Phone 720p"). Open **Manage profiles** on a host's page to
  create or edit its profiles. Use **Active profile** on the host page to
  switch between saved profiles and **Host defaults**. Hardware decoding,
  touch and orientation apply across hosts on this device.
- **Network**: **Streaming protocol** is GameStream unless you choose
  WebTransport, which is experimental and applies to all hosts. It needs a
  Hermes with WebTransport turned on. GameStream stays ready and takes over when
  WebTransport fails or loses too many pictures. A Hermes that can pause its
  GameStream copy does so after two seconds. Others send both, about twice the
  data. After a failure, Hestia tries WebTransport again after 5, 15 and 60
  seconds if Hermes gives it a new ticket.
  HDR, AV1, PyroWave, surround sound and, on Android, metered networks stay on
  GameStream. The statistics overlay and the session report say which one plays
  and why.

### Controller tester

- On Linux, Android and Android TV, select **Controller tester** on the home
  screen (the gamepad icon on small screens) or go to **Settings → Controllers
  → Controller tester**. You can test a gamepad offline before adding a host.
  The 2D preview follows the active controller and shows the GameStream
  mapping alongside the last Linux evdev key or
  Android key and scan code. For example, pressing Cross on a DualShock
  should light up Cross and show A in the button list. Navigate with a
  mouse, keyboard, touchscreen or TV remote while testing. On Linux,
  hold B to go back. The D-pad adjusts deadzones while the sticks stay
  available for testing. **Report** shows
  raw axes, key history and device details. Before leaving the tester,
  copy the report, share it on Android or save it on Linux. Saving opens
  the reports folder.
- Open **Settings → Controllers → Controller deadzones** or choose
  **Deadzones** in the controller tester. Rest the sticks and release the
  triggers. Each row shows input → output. Raise its
  cutoff just until the output stays at zero. Each stick uses a radial
  deadzone and each trigger has its own linear cutoff (0–90%). The remaining
  travel still reaches full output. **Save** applies these settings to all
  physical controllers on this device. The on-screen controller is unaffected.
  **Back** discards edits. **Reset** restores the defaults in the preview
  (7% for Android sticks, 0% elsewhere). Choose **Save** to keep them.

### Diagnostics

- **Live diagnosis**: every second the client works out whether the network,
  the decoder, the display or the host is the bottleneck (Hestia's
  classifier). The overlay says which and how often it happened in the last
  five minutes; the report marks each bad second. A host that sends fewer
  frames than asked for is stated as a fact, since the game may be capped.
- **Stream reports**: every session, including one that fails to start,
  writes a report with the client, host and launch details, what was
  negotiated, events, decoder and video latency figures, per-second
  statistics and every log line from launch to end. It opens when the stream
  ends (Settings → Diagnostics turns that off, or reopens the last one) and
  can be shared (Android share sheet), opened in the file manager (desktop)
  or sent to the host's clipboard. Files go to
  `Android/data/com.mroz59.hestia.rs/files/reports/` on Android and
  `~/.local/share/hestia-rs/reports/` on Linux (the CLI writes there too).
- **App log** (Settings → Diagnostics): everything logged since the app
  started, with the hosts' last known state, shared the same way.
- **Addresses** are masked in reports and the app log: public and Tailscale
  IPs, and your hosts' domain names, become placeholders such as
  `[public IPv6 1]`, the same one for the same address. Local addresses stay.
  The raw logs the app keeps next to them (`app-current.log`,
  `app-previous.log`) aren't masked, nor are report files saved by older
  versions, except the latest once you open it in the app.
- **Debug options**: tap Settings → About seven times (as with Android's
  developer options) to show a Debug section at the end of Settings. It
  keeps every library's Debug lines in the app log and
  reports (verbose log), and shows this device's details, display and
  decoders, copied with a tap. It stays until hidden again.

### Platforms and UI

- **Desktop Linux on Wayland** and **Android** 8+ (NativeActivity,
  universal APK).
- **Android TV**: launcher banner and entry, nothing touch-only, and the
  whole app works with a remote. The arrows move an ember focus glow over
  every control, left/right change a settings row's value, and the focused
  control always scrolls into view.
- **UI**: Hearth defaults to a dark, warm palette with an ember-orange accent.
  Phone, TV and desktop layouts use the bundled Outfit typeface
  (SIL OFL, `apps/hestia-app/fonts`).
- **Swappable toolkit**: everything but drawing lives in `hestia-frontend`,
  behind a small port. Slint is one shell; another toolkit (egui, Qt…) would
  be another, with no change to the app
  ([docs/FRONTENDS.md](docs/FRONTENDS.md)).
- **Slint patch**: `third_party/i-slint-backend-android-activity` is Slint's
  Android backend with an input hook (controllers), a fix for mouse-wheel
  scrolling (it crashed upstream) and remote/controller keys for the UI (see
  its `PATCHES.md`).
- **cros-codecs patch**: `third_party/cros-codecs` is ChromeOS's VA-API
  decoders with a low-delay mode (each picture comes out as soon as it is
  decoded) and a build fix for libva 2.23 (see its `PATCHES.md`).
- A **`hestia` CLI** for scripting and testing hosts.

### Known limits

- **Lag**: streams from Hermes work but show noticeable latency; finding where
  it comes from is the current priority.
- **Hosts other than Hermes** (Sunshine, Apollo): not a target. They may
  work because they share GameStream, but they aren't tested and problems
  that only show up with them aren't a priority.
- **X11**: not a target. Slint's window backend can still open on X11, but
  nothing is tested or tuned there. Desktop features are built for Wayland:
  the clipboard and zero-copy video today (on X11 with GLX, hardware-decoded
  pictures are copied), and pointer capture locks the pointer (X11 only
  confines it to the window).
- **VA-API** decodes H.264, HEVC and AV1 on AMD (Mesa, measured on a Radeon
  RX 6700 XT) and NVIDIA (nvidia-vaapi-driver, whose pictures are copied
  out rather than drawn in place). Intel's driver hasn't been tried.
- **ARM Linux** builds are tested in CI on ARM64 runners and have streamed on
  a few devices, one of them through a V4L2 hardware decoder. Most boards are
  untested.
- **HDR on Linux** is a beta that hasn't been checked on an HDR screen yet. It
  shows HDR10; HDR10+ and Dolby Vision are Android only
  ([docs/VIDEO.md](docs/VIDEO.md#hdr-on-linux-beta)).
- No stylus support yet.

## Layout

```
crates/
  hestia-crypto      identity (RSA-2048 + self-signed cert), pairing crypto
  hestia-nvhttp      GameStream HTTP(S): serverinfo, pairing, applist, box art, launch/quit
  hestia-api         Hermes "Hestia protocol v1" client (/api/hestia/v1/*)
  hestia-discovery   mDNS discovery (legacy-unicast queries, no multicast lock needed)
  hestia-core        UI-agnostic facade: identity, host store, settings, pairing, apps, launch, reports
  hestia-stream      streaming data plane: RTSP, ENet control, video + FEC, audio, input
  hestia-media       decoders and players behind VideoSink/AudioSink (MediaCodec, VA-API, GStreamer, OpenH264, Opus)
  hestia-frontend    the GUI without a toolkit: controller, input, platform services, video presentation
apps/
  hestia-app         the Slint shell over hestia-frontend (desktop binary + Android cdylib)
  hestia-cli         `hestia` command-line client
third_party/         Slint's Android backend and cros-codecs (VA-API decoding), patched
tools/               ENet interop test, FEC reference vectors
scripts/             Android packaging and install checks
```

Each crate has one job and depends only on the layers below it. More in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Building

Rust 1.95+ (edition 2024; Slint 1.19, and with it the patched Android
backend in `third_party`, needs 1.95).

### Linux

```sh
# Debian/Ubuntu: Slint, audio (Opus, ALSA), a C++ compiler and nasm for OpenH264,
# libva, libgbm and libclang for VA-API
sudo apt install build-essential nasm libfontconfig1-dev libxkbcommon-dev libwayland-dev \
    libopus-dev libasound2-dev libva-dev libgbm-dev libdrm-dev libclang-dev
# Arch/CachyOS
sudo pacman -S --needed base-devel nasm fontconfig libxkbcommon wayland opus alsa-lib \
    libva mesa clang
# Fedora
sudo dnf install gcc-c++ nasm fontconfig-devel libxkbcommon-devel wayland-devel \
    opus-devel alsa-lib-devel libva-devel mesa-libgbm-devel libdrm-devel clang-devel

cargo run --release -p hestia-app      # GUI
cargo run --release -p hestia-cli -- --help
```

VA-API decoding (feature `vaapi`, on by default) generates its libva
bindings at build time, hence libclang and libva's headers; libva itself is
loaded at run time, so a system without it decodes in software. Without
the headers: `cargo build --release -p hestia-app --no-default-features
--features openh264` (software decoding only). The decoder itself is
cros-codecs, vendored with low-delay changes in `third_party/cros-codecs`.

The ARM boards' GStreamer decoders live in a small C library that the app
opens at run time from `lib/` beside the executable. Build it with
`scripts/build-gst-decoder.sh target/release/lib` (needs
`libgstreamer1.0-dev` and `libgstreamer-plugins-base1.0-dev`); the
packages include it.

`nasm` assembles OpenH264's x86 SIMD code. Without it the build still
works, but the software decoder is about a quarter slower: the build prints
a warning and the decoder calls itself "OpenH264 (software, no SIMD)" in the
stats and reports. Installed it afterwards? `cargo clean -p openh264-sys2`
and build again.

Build with `--release` to measure anything: debug builds compile OpenH264
and the colour conversion without optimisation.

### Android

Use **NDK r30** (or whichever NDK matches skia-bindings' prebuilt Skia, see
the CI workflow): Slint renders with Skia on Android, and an older NDK's libc++
lacks symbols the prebuilt library needs, so the app builds but fails to load
on the device. Point `ANDROID_NDK_HOME` / `ANDROID_NDK_ROOT` at it, and have
a JDK and an SDK platform installed: the build compiles two small Java
helpers (Slint's and `crates/hestia-frontend/java`). For the x86_64 ABI,
install `nasm` too (OpenH264's SIMD code, as on the desktop); 32-bit x86
builds without it, since that assembly is not position independent and
Android refuses text relocations.

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk cargo-apk
# native library and APK with picture-in-picture (set ANDROID_KEYSTORE and
# ANDROID_KEYSTORE_PASSWORD to sign it for installation)
cargo ndk -t arm64-v8a --platform 26 -o target/android-libs rustc --release -p hestia-app --lib --crate-type cdylib
scripts/android-package.sh target/android-libs target/android-apks 1 0.1.0-dev
# or a quick arm64 APK with the stock NativeActivity
cargo apk build --release -p hestia-app --lib
```

Release APKs come from `scripts/android-package.sh` (aapt2, zipalign,
apksigner) with `apps/hestia-app/android/` (manifest with the Android TV
entry and banner, icons): it takes `<abi>/libhestia_app.so` for any of
arm64-v8a, armeabi-v7a, x86_64 and x86 and makes one universal APK plus one
per ABI. CI builds the four ABIs (the 32-bit ones compile Skia from source,
which has no prebuilt binaries for them), checks that each library has no
unresolved C++ runtime symbols, packages them, and installs the universal
APK on an Android 16 emulator and checks that the PiP activity starts, both
fresh and after updating from the previous nightly.

## CLI

```sh
hestia identity                 # data dir, unique id, certificate fingerprint
hestia discover [--seconds 3] [--save]   # scan the LAN (and remember what's found)
hestia add 192.168.0.10         # add by address (IP or name, optionally :port)
hestia list                     # known hosts
hestia status mypc              # online/paired/codecs + Hermes capabilities
hestia pair mypc                # prints a PIN; enter it in Hermes → PIN
hestia pair mypc --otp 1234 --passphrase secret     # Hermes OTP pairing
hestia apps mypc
hestia launch mypc Desktop --width 2560 --height 1440 --fps 120
hestia stream mypc Desktop --width 1280 --height 720 --bitrate 20000 --audio    # headless stream + stats
hestia stream mypc Desktop --snapshot frame.ppm --seconds 5      # save a decoded frame
hestia stream mypc Desktop --dump capture --seconds 10           # raw capture.h264/.h265/.obu
hestia stream mypc Desktop --count --quit                        # count frames, quit the app after
hestia quit mypc
hestia forget mypc              # forget the host locally
# Hermes
hestia diagnostics mypc         # diagnostics JSON
hestia host-report mypc [-o FILE|-]    # full diagnostic report (default: data dir/reports)
hestia permissions mypc         # this device's permissions
hestia commands mypc            # server commands
hestia run mypc "Restart Steam" [--yes]
hestia clipboard mypc [--set "text"]
hestia display mypc [--recover [--force]]
hestia web mypc                 # the web UI's address
```

The CLI and the GUI share the same data directory (`~/.local/share/hestia-rs`,
overridable with `HESTIA_DATA_DIR`), so pairing in one shows up in the other.
To try native WebTransport video in the headless CLI, build with
`webtransport-video` and opt in for the session.

~~~sh
cargo run -p hestia-cli --no-default-features --features openh264,webtransport-video -- \
  stream mypc Desktop --webtransport-video --seconds 10
~~~

The stream uses your usual settings. WebTransport carries 8-bit H.264 and
HEVC video, and other formats stay on GameStream. The video decoder uses
the paired WebTransport offer when it becomes ready, and switches to
GameStream at a fresh keyframe if the mirror stalls. GameStream carries
audio and control. The report records the first picture submitted to the
video sink and the number submitted from each route. The transport time
series describes GameStream. The experimental session receives both video
paths at first. A Hermes that can pause its GameStream copy does so while
WebTransport plays, and sends it again when WebTransport goes silent.

To route stereo Opus with the mirrored video, use `--webtransport-media`.
Add `--audio` and the `audio` build feature for desktop playback.

~~~sh
cargo run -p hestia-cli --no-default-features --features openh264,audio,webtransport-media -- \
  stream mypc Desktop --webtransport-media --audio --seconds 10
~~~

Surround audio stays on GameStream. During video recovery, healthy mirror
Opus can continue while the decoder waits for a keyframe. Stale mirror
audio can switch early to GameStream. The Opus decoder resets at the
audio handoff and playback keeps the same PCM device. The video-only
option carries audio and control through GameStream.

Overrides given to `launch`/`stream` (`--width`, `--height`, `--fps`, and
`--bitrate` for `stream`) apply to that session only; the saved settings are
not changed.

A CLI build with the optional `webtransport-status` feature can check which
transport answers for an already paired host.

```sh
cargo run -p hestia-cli --no-default-features --features webtransport-status -- \
  status mypc --probe-transport
```

The probe discovers the WebTransport endpoint over paired HTTPS and reports
whether WebTransport or GameStream answered. See
[Transport research](docs/RESEARCH.md) for the measured fallback behavior.

## Tests and CI

`cargo test --workspace` runs, among others:

- an end-to-end session against a mock host (RTSP, ENet control,
  FEC-protected video with losses);
- a decode of a real H.264 clip, to RGBA and to planes for the GPU;
- the colour converters against the reference formula;
- the desktop GPU colour pass in headless Mesa contexts (OpenGL ES 3, OpenGL
  core and compatibility; skipped where there is no EGL), for planes and for
  NV12 pictures in EGL images (VA-API's path, from GL textures there).

`tools/enet-interop/run.sh` checks the ENet client against the C ENet that
hosts use.

CI (`.github/workflows/ci.yml`) runs:

- formatting, clippy, the tests, a release build and headless UI screenshots
  on Linux;
- the ENet interop test;
- the four Android ABIs, then packaging and the emulator install/update test;
- on `main`, the nightly release.

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): the crates and how they fit.
- [docs/VIDEO.md](docs/VIDEO.md): the video pipeline per platform, its costs,
  and how to read a stream report's video figures.
- [docs/FRONTENDS.md](docs/FRONTENDS.md): the UI port, and how to write a
  shell for another toolkit.
- [docs/ROADMAP.md](docs/ROADMAP.md): what's done and what's next.

### Research

- [Transport research](docs/RESEARCH.md) covers HTTPS connection reuse, the startup baseline, and the WebTransport plan.
- [QUIC validation](docs/QUIC-VALIDATION.md) records the loopback results and production test matrix.

## License

GPL-3.0, like Hermes and the Moonlight protocol code it follows.
