# Video pipeline

How a frame travels from the host to the screen in Hestia RS, what each
platform does differently, which settings change it, and how to tell from a
stream report where time goes.

```
 host ──UDP──▶ hestia-stream ──EncodedFrame──▶ DecodingSink ──DecodedFrame──▶ presenter ──▶ screen
              (RTP, FEC,                       (queue, decoder   (RGBA or        (Slint image,
               reassembly)                      thread)           native)         or GPU pass)
```

## 1. Network to access unit (`hestia-stream`)

`video.rs` receives the RTP shards on their own thread, decrypts them when
the session is encrypted, recovers lost shards with Reed–Solomon FEC
(byte-compatible with nanors, as Hermes uses it), and
reassembles one access unit per frame. A frame that cannot be recovered is
dropped and everything after it is skipped until the next IDR, which is
requested over the control stream (no reference frame invalidation yet).

* **When a frame counts as lost.** An incomplete frame waits 6 ms once a
  newer frame has started (or until three newer frames are in). Packets that
  still arrive shortly after their frame was given up on widen that window,
  up to 25 ms; it narrows again after two seconds without them. Waiting
  longer would delay every real loss by as much.
* **Keyframe request timing.** One request is in flight at a time. Until the
  control stream has measured the round trip, an unanswered request is
  repeated after 1 s and a fresh loss right after a recovery waits 250 ms
  from the last request. Once it has, those follow the link: the retry after
  RTT + 4 × its variance + two frames (200 ms to 1 s), the spacing after
  RTT + two frames (100 to 250 ms). On a 50 ms home link that turns a lost
  keyframe into a ~0.2 s freeze instead of a full second.
* **Keep video moving after a loss** (Settings → Decoding, experimental).
  Instead of holding the frames after a lost one until the keyframe lands,
  they go on to the decoder: the picture smears where the lost frame changed
  it and heals with the keyframe, but it keeps moving. The very first
  keyframe, and one the decoder asked for after an error, are still waited
  for. The report counts these frames as *frames shown through a loss*.

Each complete frame becomes an `EncodedFrame` (Annex B bytes, frame number,
keyframe flag, when its first packet arrived, and when an IDR was requested
for it) handed to the session's `VideoSink`.

## 2. Decoder thread (`hestia-media::decode`)

`DecodingSink::submit` only queues the frame; a dedicated `hestia-decode`
thread feeds the decoder. Compressed frames are never dropped for being
late: each is a reference for the next, so dropping one would cost a
keyframe. Bursts (Wi-Fi, VPNs, a large keyframe) are decoded through and only
the newest picture is shown. Only a decoder that cannot keep up at all
(48 frames queued, or the oldest one waiting longer than 300 ms, or eight
frame times at low frame rates) is flushed, and an IDR requested. Decoder errors flush the queue and request an IDR too;
repeated failures space the requests out instead of flooding the host.

## 3. Decoders

| Platform | Decoder | Output |
| --- | --- | --- |
| Android | MediaCodec (H.264, HEVC, AV1), hardware | `AHardwareBuffer`s drawn by the GPU (zero-copy), or read back on the CPU through an image reader or the codec's output buffers |
| Android | OpenH264, software (fallback, H.264) | RGBA on the CPU |
| Linux desktop | VA-API (H.264, HEVC, AV1), hardware | NV12 DMA-BUFs drawn by the GPU (zero-copy), or read back as YUV planes for the GPU or RGBA |
| Linux desktop | OpenH264, software (fallback, H.264) | YUV planes converted by the GPU, or RGBA on the CPU |

`video_decoder::select_decoder_for_renderer` picks the decoder before the
stream starts and tells the host which formats it can take. For SDR,
turning off **Hardware decoding** selects the OpenH264 fallback.

### High Definition Media on Android

In **Settings → High Definition Media**, choose **HDR** for standard HDR10 or
**HDR10+** for dynamic HDR metadata. Enabling either switch turns off the
other. Turn both off for SDR. The **Speakers** choice applies independently.

**HDR10 game tone mapping** lets a compatible Hermes app use this display's
peak brightness when streaming standard HDR over HEVC. Enable **Match HDR
brightness to the client display** for that app in Hermes. The Android
switch is on by default and can be turned off for the device. The feature
uses HDR10 output. The HDR10+ and Dolby Vision modes have separate controls.

Hestia RS checks for a hardware HDR decoder at the requested resolution and
frame rate and selects direct playback for the session. HDR10+ also needs
a compatible display and decoder, support on the host, and a shared
10-bit HEVC or AV1 mode. Playback can fall back to HDR10 or SDR. The stream
report records the selected mode and any HDR10+ metadata received.

The decoder reads the stream's
colour information. When the host also sends HDR10 mastering metadata on
the control stream, Hestia passes it to the running Android decoder. Decoder
support for this update varies. A rejected update leaves playback running.

### VA-API (Linux)

`hestia-media`'s `vaapi` module, built with the `vaapi` feature (on by
default in the app and the CLI). cros-codecs, ChromeOS's stateless decoders
(vendored in `third_party/cros-codecs`), parses the bitstream and keeps the
references; libva runs the GPU's decoder. 8-bit 4:2:0 H.264, HEVC and AV1.

* **Probe**, at stream start: the render node of the window's GPU first (EGL
  names it; DMA-BUFs import only within one GPU), then every
  `/dev/dri/renderD*`. A device must decode H.264 Main (cros-codecs starts
  every decoder with it) and let a surface be exported as a DMA-BUF and
  imported back, which decoding into shared memory needs; NVIDIA's VA-API
  driver can't import, so NVIDIA falls back to OpenH264. The formats offered
  to the host are the codecs the device decodes.
* **Memory**: once the stream's size is known, the driver allocates the NV12
  surfaces (the codec's minimum plus four: one being decoded into, one
  waiting for the window, one drawn, one kept until the next draw), and each
  is exported once as a DMA-BUF. cros-codecs decodes into frames that import
  those DMA-BUFs back, so every picture is in memory the window can sample.
  A frame goes back to the pool when the decoder no longer needs it as a
  reference and the window has let it go.
* **Latency**: upstream cros-codecs finishes a picture only when the next
  one starts and outputs it only when its DPB needs the room (one to
  sixteen frames late for a game stream). The vendored copy has a
  low-delay mode, on here: each access unit is finished as soon as it is
  fed, and each picture leaves as soon as it is decoded (hosts send no
  B-frames, so decoding order is output order). Decoding is blocking: the
  picture is complete when `decode` returns.
* **Output**, per picture:
  * **zero-copy** (`VA-API (hardware, zero-copy)`): when the window imports
    DMA-BUFs, the picture goes to it as a `DmabufPicture` (section 4);
  * **copied, GPU colour**: when the window draws planes but cannot import
    (X11 with GLX, or an import that failed), the picture is read back
    (`vaGetImage`) and its chroma split into I420 planes;
  * **copied, CPU colour**: without a GPU renderer (the CLI, the software
    renderer, Settings → GPU colour conversion off), read back and converted
    to RGBA.
* **Failures**: decode errors go through the usual keyframe recovery; a
  reset flushes the decoder, which resumes at the next keyframe. If the
  device cannot be opened mid-stream, or cros-codecs panics, the stream
  stops with the reason (no switch to software mid-stream).

### Experimental Vulkan Video (Linux)

Build the GUI with Cargo feature `vulkan-video` and FFmpeg development
packages for libavcodec and libavutil, plus Vulkan headers. FFmpeg needs
Vulkan Video decode, libdrm, and a driver that can export a DRM-modifier
NV12 decode target.

```sh
cargo run --release -p hestia-app --features vulkan-video
```

Choose SDR and turn on **Hardware decoding** and **Prefer Vulkan Video decoding**
in the Decoding section. Keep GPU colour conversion enabled. The separate
Hermes encoding preference controls the host. For command-line testing,
`HESTIA_VULKAN_VIDEO=1` enables this decoder preference and
`HESTIA_VULKAN_VIDEO=0` disables it for that launch. Hestia probes
H.264, HEVC and AV1 on the renderer's DRM GPU. It checks the Vulkan
profile's coded size limits against the requested stream, then decodes
sample access units. Each sample must export luma and chroma with modifiers EGL
reports as usable for ordinary 2D textures. If either side lacks support, the
normal decoder selection remains available. The EGL renderer holds an
exported frame until its GPU read fence signals. This path supports SDR
and requires separate hardware testing for each vendor and display stack.

### MediaCodec Direct video (Android)

For HEVC Main 10 in Direct video, Hestia RS uses the vendor's
`vdec-lowlatency` option on Realtek Codec2 decoders. Android's standard
`low-latency` option can leave some TCL TVs waiting for frames.

If this Realtek decoder fails to start or stalls, Hestia RS tries once with
its low-latency options disabled. Three input timeouts within ten seconds
also trigger recovery on this path.

### OpenH264

Each access unit goes through `DecodeFrameNoDelay`, so the picture comes
out of the same call that fed it: no reordering delay (hosts send no
B-frames). The picture then leaves OpenH264's internal buffers in one of two
ways, chosen per frame:

* **GPU colour** (desktop, the default): the three 4:2:0 planes are copied
  into pooled buffers (1.5 bytes per pixel; the pool means no allocation per
  frame) and handed to the window's GL renderer, which converts them to RGB
  while drawing (section 4).
* **CPU colour**: converted to RGBA in `color.rs` (8.8 fixed point, two
  pixels per chroma sample, eight at a time with SSE2 on x86-64, split over
  up to four threads for large pictures) and uploaded by Slint as an image.

If the GL renderer fails or goes away, the next frame is converted on the
CPU and the stream carries on.

**SIMD.** On x86-64 the `openh264` crate assembles OpenH264's SSE2/SSSE3
routines (motion compensation, IDCT, deblocking) with `nasm`, and quietly
builds the plain C decoder when `nasm` is missing. ARM builds compile their
NEON code with the C compiler and need nothing. The decoder checks what it
got at run time: without SIMD its name reads `OpenH264 (software, no SIMD)`
in the stats overlay and the report, a warning is logged, and the
`hestia-media` build prints a cargo warning when it cannot find `nasm`. After
installing `nasm`, rebuild it: `cargo clean -p openh264-sys2`.

## 4. Presentation

The decoder thread hands each picture to a presenter (`presentation.rs` in
`hestia-frontend`), which keeps only the newest one in a `PictureMailbox`
shared with the UI thread. A newer picture replaces one that was not shown
yet (counted as "replaced before handoff" / "replaced before draw"). The
renderers below belong to the Slint shell (`apps/hestia-app`); another UI
toolkit would provide its own (see [FRONTENDS.md](FRONTENDS.md)).

* **RGBA pictures** go to the shell (`View::show_video_frame`); Slint copies
  them into an image on the event loop, then creates a texture for that image
  and uploads it, every frame.
* **Native pictures** only request a redraw. The window's GPU renderer takes
  the newest one inside Slint's rendering notifier, with Slint's GL context
  current, and draws it into one RGBA texture that the stream view keeps
  showing as a borrowed texture. Every bit of GL state it changes is put
  back afterwards.
  * Android (`gpu_render.rs`): the hardware buffer becomes an `EGLImage` on
    an external texture; the GPU's sampler does the YUV to RGB conversion.
    The buffer goes back to MediaCodec with a GPU fence.
  * Desktop (`gl_video.rs`, running the frontend's `gl_yuv.rs`): the planes
    are uploaded into three persistent single-channel textures and one
    shader pass applies the colour matrix (`Colorimetry::gpu_conversion`). Chroma is upsampled
    bilinearly.
  * Linux, VA-API pictures (`gl_dmabuf.rs`): the DMA-BUF becomes two EGL
    images, `R8` for luma and `GR88` for the interleaved chroma (with the
    buffer's format modifier, and Intel's compression planes when there are
    any), bound to two textures; the same kind of pass converts them, its
    sampling kept inside the picture when the buffer is larger (1088 rows
    for 1080p). Nothing is uploaded. The last picture drawn is kept until
    the next draw, so its buffer returns to the decoder only after the GPU
    has read it. EGL is loaded from `libEGL.so.1` at run time; a window that
    doesn't render through EGL, or an import that fails, turns DMA-BUF
    import off and VA-API copies its pictures instead. Needs OpenGL 3.0 or OpenGL ES 3.0; Slint's default FemtoVG
    renderer on winit asks for ES 2.0 and Mesa, NVIDIA and AMD drivers hand
    out 3.x. With the software renderer (`SLINT_BACKEND=winit-software`) or
    Qt, or an older context, the desktop converts on the CPU.

Settings → Decoding → **Zero-copy video** (Android) / **GPU colour
conversion** (desktop) is the same setting (`gpu_video`); off forces the CPU
path, for comparison or to work around a driver.

Settings → Decoding → **Allow tearing** (desktop, off by default): while a
stream runs, the window asks the compositor (`wp_tearing_control_v1`) to
show each frame as soon as it is committed instead of at the next refresh.
A compositor that allows it flips mid-refresh: the picture can tear, and
each one reaches the screen up to a refresh sooner. KWin does this for a
full-screen window when Display settings → "Allow tearing in full screen"
is on; elsewhere the hint changes nothing. The report counts the frames the
compositor showed that way.

## 5. Cost per 1080p frame (desktop)

Measured on a 2-core 2.1 GHz x86-64 CPU (AVX2) with an 18 Mbit/s 1080p60
High-profile stream; a desktop CPU is faster, but the proportions hold.

| Step | GPU colour (default) | CPU colour |
| --- | --- | --- |
| OpenH264 decode | 12 ms (16 ms without SIMD) | the same |
| YUV → RGB | in the shader, while drawing | 1.6 ms on the decoder thread |
| UI thread | 3 MB of planes into persistent textures | 8 MB copied into a Slint image, then uploaded into a new texture |

At 1440p and 4K everything but decoding scales with the pixel count, so the
GPU path matters even more there.

## 6. Reading a stream report

The report's video sections, from the network to the screen:

* **Video transport**: packets, frames assembled, frames lost, FEC
  recoveries, IDR requests by cause, the reorder window, and the keyframe
  request timing the round trip gave.
* **Decoder totals**: the decoder in use as it calls itself (fallbacks and
  the GPU/CPU colour switch show up here), decoded, dropped, errors, resets,
  backlog drops, mean decode time (decode plus CPU colour conversion).
* **Video latency**, as p50/p95/p99 from histograms:
  * *first packet to decode queue*: network reassembly;
  * *decoder queue*: waiting for the decoder thread;
  * *codec input to output*: the decoder itself;
  * *codec output to frame ready*: CPU colour conversion, the plane copy
    with GPU colour, or VA-API's read-back when it copies (nothing when it
    hands the DMA-BUF over);
  * *RGBA ready to Slint handoff* / *GPU picture ready to draw submission*:
    waiting for the UI thread or the next frame drawn;
  * *GPU draw submission to on screen* (Linux on Wayland, when the
    compositor has `wp_presentation`): from the draw to the refresh the
    compositor says showed the frame, compositing and the wait for that
    refresh included; *first packet to on screen* is the whole way;
  * *IDR request to first …*: how long a recovery took.
* **Video delivery** / **GPU video**: how many pictures went each way and how
  many were replaced before being shown; on Wayland, how many frames with a
  new picture the compositor showed, discarded (a newer one replaced them),
  showed without a copy, or showed without waiting for a refresh (tearing).
* **Direct video** (Android): releases to the surface and the system's
  render callbacks (Android 13+). *Visible buffer release to render (system
  clock)* is the time from a picture's release to the refresh that showed
  it, as the system reports it; *… to callback arrival* adds the callback's
  own delivery. Pictures are released for the current system time, which
  lets the window replace one still waiting for the screen with a newer one
  instead of queuing both.
* **Settings**: whether hardware decoding and the GPU path were on.

The live diagnosis (stats overlay, and per second in the report) blames
**decode** when decoding plus conversion takes more than 60% of the frame
time, and **display** when decoded pictures are replaced before being shown
(more than 2%).

### Chasing lag

Lag with Hermes is the open problem (see the ROADMAP). A report splits the
picture's way into parts that can be compared:

* **Host**: each per-second line carries the host's capture-to-send time
  (`host … ms`, from the frame headers) when the host reports it.
* **Network**: `rtt` and its variance, FEC recoveries and lost frames, and
  *first packet to decode queue* (how long a frame takes to arrive whole).
* **Client**: *decoder queue*, *codec input to output* and *codec output to
  frame ready*, then *… to Slint handoff* or *… to GPU draw submission*.
  *First packet to Slint handoff* / *first packet to GPU draw submission*
  add these up, from the frame's first packet to the moment it is handed to
  the toolkit.

After the draw, *GPU draw submission to on screen* (Wayland) and *visible
buffer release to render* (Android direct video) carry the way to the
refresh that showed the picture.

What the report doesn't see: one-way network delay (only the round trip),
input's way back to the host, the display's delay where the window can't
report it (X11, Slint on Android, compositors without `wp_presentation`),
and the screen's own delay after the refresh.

## 7. Next

* VA-API on real hardware: latency next to OpenH264, compressed (Intel
  CCS) surfaces, AMD; then keeping each buffer's EGL images instead of
  importing per picture.
* Verify BT.2020/PQ presentation on Linux and test HDR10 across Android TV decoders.

### PyroWave with Hermes

Enable PyroWave on the Hermes host, then select **PyroWave (SDR)** under the
client's video codec settings. Enable hardware decoding and disable HDR. Start
with 720p60 on a fast LAN. Auto continues to negotiate H.264, HEVC or AV1.

Linux and the 64-bit Android APKs (arm64-v8a and x86_64) bundle the PyroWave
0.5 runtime pinned to the Hermes encoder revision. The client opens the Vulkan
decoder at the requested resolution before launch. A compatible GPU and driver
are required. Video is 8-bit, limited-range BT.709, 4:2:0, with even dimensions.
The stream report identifies the decoder as **PyroWave (Vulkan, I420 readback)**.

The decoder writes into pooled I420 planes through the synchronous Vulkan
readback API. The GL renderer uploads these planes and converts them to RGB.
If GPU presentation is disabled or unavailable, the worker converts to RGBA.
Each frame is independent, so a damaged frame can be skipped and an older frame
waiting to decode can be replaced by the newest one.

For a local Linux build, run `scripts/build-pyrowave.sh linux target/debug/lib`
(use `target/release/lib` for a release build). The client looks first in
`lib/` beside its executable, then on the system library path. To exercise
the decoder with the encoded test picture on Linux (CI uses Mesa 26 Lavapipe with `LP_NATIVE_VECTOR_WIDTH=512`):

```sh
LD_LIBRARY_PATH="$PWD/target/debug/lib" cargo test -p hestia-media decodes_reference_frame_on_vulkan -- --ignored
```

For local Android packaging, set `ANDROID_NDK_HOME` to the app's NDK, then
run `scripts/build-pyrowave.sh arm64-v8a jni/arm64-v8a` alongside the matching
`libhestia_app.so`. Repeat for `x86_64` when building that ABI. Pass `jni` to
`scripts/android-package.sh` as usual.
