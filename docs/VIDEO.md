# Video pipeline

How a frame travels from the host to the screen in Hestia, what each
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

When no video arrives for 6 s, the session ends with "video stopped arriving
from the host". That and a lost control connection are the two endings marked
as dropped, and the only ones after which the app resumes the stream by itself
(see [ARCHITECTURE.md](ARCHITECTURE.md), hestia-frontend).

## 2. Decoder thread (`hestia-media::decode`)

`DecodingSink::submit` only queues the frame; a dedicated `hestia-decode`
thread feeds the decoder. Compressed frames are never dropped for being
late: each is a reference for the next, so dropping one would cost a
keyframe. Bursts (Wi-Fi, VPNs, a large keyframe) are decoded through and only
the newest picture is shown. Only a decoder that cannot keep up at all
(48 frames queued, or the oldest one waiting longer than 300 ms, or eight
frame times at low frame rates) is flushed, and an IDR requested. The
decoder still works, so that request waits at most the spacing of a fresh
loss (section 1), unless decoding failed and no picture has come out since:
then it counts as a decoder error. Decoder errors flush the queue and
request an IDR too; repeated failures space the requests out, up to 4 s
apart, instead of flooding the host.

The decoder is reset before it takes that IDR. The exception is GStreamer's,
when it was only too slow: it returns every picture from the call that fed
it, so the IDR is all it needs, and reopening its pipeline would start the
next backlog.

A decoder can also fall behind *inside itself*: it keeps its input buffers
full, so the queue above never ages, while the pictures it is holding stack
up behind it and the stream slides tens of milliseconds late. A watch in the
decode loop judges three witnesses of that hold and flushes for a keyframe
while the backlog is still young. A **streak**: three consecutive pictures
whose codec input→output time crosses the per-picture bar (three frame
periods, never under 30 ms) — one or two slow pictures are a keyframe's
decode or a catch-up burst, decoded through, three in a row are not. A
**sustained mean**: the rolling four-second mean of that latency, judged
against the same bar, because a hold whose pictures jitter across it never
builds a streak even though four seconds of it is plainly late. And
**residency**: pictures fed with no output coming back, past a hundred ms of
video, which catches a decoder that stops emitting entirely — invisible to
the first two, which only see pictures that come out. A decoder that has
never run fast is judged only after ninety pictures (startup runs slow and
must not count against the codec), and after a flush it must prove it can
run fast again before the next judgment, so a pipeline that is simply deep
is not punished with a keyframe it cannot use.

The bar is the bar for the whole session: nothing a decoder does lifts it.
An earlier design learned the session's largest self-recovered catch-up run
and judged above it, on the reasoning that links deliver in clumps and a
healthy decoder drains them tens of milliseconds late without being held.
That memory was the right fix for the wrong cause — the clumpy tail it was
calming was the decoder backlog itself, and once Balanced pacing always
drains (so nothing is held in the codec to pile up), the healthy tail went
with it: codec p99 fell from tens of milliseconds to under eight over twenty
thousand pictures. A learned bar then carried a real cost of its own: one
startup spike could lift it above a hold that settled just beneath, and a
twenty-three-second hold ran unjudged under a hundred-millisecond ceiling
learned from a single eighty-millisecond spike. With the cause gone and the
masking real, the memory came out. A hold is simply a hold now — above the
bar for three pictures, or four seconds on average, it flushes — and no
episode can change the bar for the next one.

## 3. Decoders

| Platform | Decoder | Output |
| --- | --- | --- |
| Android | MediaCodec (H.264, HEVC, AV1), hardware | `AHardwareBuffer`s drawn by the GPU (zero-copy), or read back through an image reader or the codec's output buffers; the image reader hands over YUV planes whenever the window's renderer is drawing, and converts to RGBA only when it is not |
| Android | OpenH264, software (fallback, H.264) | RGBA on the CPU |
| Linux desktop | VA-API (H.264, HEVC, AV1), hardware | NV12 DMA-BUFs drawn by the GPU (zero-copy), or read back as YUV planes for the GPU or RGBA |
| Linux on ARM boards | GStreamer: V4L2 or Rockchip MPP (H.264), hardware | NV12 or I420 planes converted by the GPU, or RGBA on the CPU |
| Linux desktop | OpenH264, software (fallback, H.264) | YUV planes converted by the GPU, or RGBA on the CPU |

`video_decoder::select_decoder_for_renderer` picks the decoder before the
stream starts and tells the host which formats it can take. For SDR,
turning off **Hardware decoding** selects the OpenH264 fallback.

On Android, when no hardware decoder takes the requested resolution at the
requested frame rate, the stream runs at the highest lower rate (144, 120, 90, 60
or 30 fps) that one takes, and a notice says so.

### Codec "Auto"

With **Codec** on Auto and at least two SDR codecs shared with the host, Hestia
decodes a short bundled clip in each of them and offers the fastest first. When
they are about as fast (within 1 ms or 20%), HEVC goes before H.264, because it
looks better at the same bitrate. The measurement runs while the host starts the
app, and must end within 3 seconds of the launch page. A quick host can be ready
earlier, so the stream may wait for it. The result is therefore stored
(`codec-checks.json` in the data directory) and used for the next launches,
until one of these changes: the Hestia build, the Android build or Linux kernel,
the video driver or codec components, the resolution or frame rate, the codecs
shared with the host, or where the decoded pictures go (direct video, GPU, CPU,
Strict GPU-only).

Nothing is measured or stored when the decoder offers 10 bits for one of these
codecs. That is so for HDR streams, and on Linux also for SDR streams while the
system could show HDR, for example with a screen in HDR mode (see "HDR on Linux"
below). The decoder's own order is used then, and the stream report has no "Auto
codec benchmark" row.

Results where a codec failed, fell behind or ran out of time are not stored. A
stored one is dropped after 7 days, because the device may have been hot or
busy, and when a stream can't start, its decoder fails, or it ends before any
picture was decoded. The stream report's "Auto codec benchmark" row says whether
the result is new or stored, and from when.

### High Definition Media on Android

In **Settings → High Definition Media**, choose **HDR** for standard HDR10 or
**HDR10+** for dynamic HDR metadata. Enabling either switch turns off the
other. Turn both off for SDR. The **Speakers** choice applies independently.

**HDR10 game tone mapping** lets a compatible Hermes app use this display's
peak brightness when streaming standard HDR over HEVC. Enable **Match HDR
brightness to the client display** for that app in Hermes. The Android
switch is on by default and can be turned off for the device. The feature
uses HDR10 output. The HDR10+ and Dolby Vision modes have separate controls.

Hestia checks for a hardware HDR decoder at the requested resolution and
frame rate and selects direct playback for the session. HDR10+ also needs
a compatible display and decoder, support on the host, and a shared
10-bit HEVC or AV1 mode. Playback can fall back to HDR10 or SDR. The stream
report records the selected mode and any HDR10+ metadata received.

The decoder reads the stream's
colour information. When the host also sends HDR10 mastering metadata on
the control stream, Hestia passes it to the running Android decoder. Decoder
support for this update varies. A rejected update leaves playback running.

### HDR on Linux (beta)

In **Settings → High Definition Media**, **HDR (beta)** asks the host for
HDR10 (HEVC Main10 or AV1 10-bit). It is off by default. Hestia offers
10-bit only when all of these hold when the stream starts:

* the VA-API driver decodes the codec in 10 bits (for PyroWave, see
  "PyroWave in 10 bits");
* the window's GPU renderer draws 10-bit pictures (16-bit textures);
* the compositor has colour management (`wp_color_manager_v1`) that takes PQ
  BT.2020 video, and a screen is in HDR mode (KDE Plasma 6: System Settings →
  Display → Enable HDR; GNOME: Settings → Displays → HDR; for Hyprland and Sway
  see below);
* the window can have a 10-bit surface for it, and that surface has not failed
  since Hestia started.

Otherwise the stream is SDR and a short notice says why;
the log and the stream report's "HDR on this client" section
say which piece was missing ("VA-API HDR10 offer"). **Check HDR
compatibility** on a host's tools page asks the same questions without a
stream: the screens and their modes, the 10-bit decoders under this host's
settings, whether the window can have an HDR surface, and the best format
shared with the host. The decoder an HDR stream would use gets the trial a
stream makes for the resolution, also when no screen is in HDR mode. For Vulkan
Video that trial doesn't ask for the size, so only a stream can tell whether it
works there. The check names what is missing. HDR10+ isn't shown on Linux: there
it is HDR10.

Hyprland and Sway have no such switch. It is a line in their config:

* Hyprland: `cm = "hdr"` and `bitdepth = 10` in the monitor's `hl.monitor({ … })`
  in `hyprland.lua`, or `bitdepth, 10, cm, hdr` at the end of its `monitor` line in
  `hyprland.conf`. Hyprland's automatic HDR (`render.cm_auto_hdr`) doesn't
  help: it waits for an app that shows HDR, and Hestia waits for a screen in HDR
  mode.
* Sway 1.12 and later: `output <name> hdr on`. The screen and Sway's renderer
  must support it.

HDR in Hestia hasn't been tried on either of them yet.

For testing, the environment variable `HESTIA_HDR_OUTPUT` overrides the
compositor's part:

* `auto` (the default): as above;
* `hdr`: screens count as HDR even if none seems to be in HDR mode. The
  compositor must still take PQ BT.2020 video;
* `tonemap`: HDR10 is taken whatever the screens are and tone-mapped to SDR in
  the window (see below), with no HDR surface.

The decoder and renderer conditions stay. An override is logged once and named
in the stream report and in the compatibility check.

HDR10 video goes on a 10-bit Wayland surface below the window, tagged PQ
BT.2020 for the compositor, which maps it to the screen. The window draws
nothing over the picture except its overlays (stats, menu, notices), so they
stay on top and input stays with the window. The surface is desynchronised:
each picture reaches the compositor as soon as it is drawn. The picture is
placed as **Video scale** says; zoom and pan don't apply to HDR video.

Pictures come straight from the decoder's DMA-BUFs (P010 imported as
`R16` and `GR1616`), with no copy. The NVIDIA VA-API driver copies every
picture, 8-bit included; 10-bit pictures are copied there too. With **Strict
GPU-only**, 10-bit is offered only without a copy.

With **Vulkan Video decoding (beta)** on, Vulkan Video decodes HEVC Main10
and AV1 10-bit when the driver says it can
(`vkGetPhysicalDeviceVideoCapabilitiesKHR` with a 10-bit 4:2:0 profile) and
the same conditions hold. Each picture is copied on the GPU into a P010
DMA-BUF, as 8-bit pictures go into NV12 ones; nothing goes through CPU
memory, so it counts under Strict GPU-only. This is the GPU-only HDR route
on NVIDIA. The stream report's "Vulkan Video HDR10 offer" row says what it
found. Where Vulkan Video offers no 10-bit and VA-API does, VA-API decodes
HDR streams (under Strict GPU-only, only without a copy) and a short notice
says so; otherwise Vulkan Video decodes it in SDR.

The host's HDR10 static metadata (mastering display primaries and
luminance, MaxCLL, MaxFALL) goes to the compositor with the surface's
description, so it can map the content to the screen's own range. Only values
the compositor accepts are sent: it must advertise mastering metadata for the
primaries and luminance, primaries must lie within BT.2020 (or within 0.002 of
it, as DCI-P3's red does), and MaxFALL must not exceed MaxCLL. The surface is
described again when the host's metadata changes.

If the HDR surface fails during a stream, or the screen leaves HDR mode before
the stream starts, 10-bit video is tone-mapped into the window (BT.2390, from the
host's MaxCLL or mastering peak, or 1000 cd/m² when it sends neither, to SDR
white at 203 cd/m²).

**HDR10 game tone mapping** works as on Android: Hestia tells the host how
bright the video may get, and Hermes fits an app to it when **Match HDR
brightness to the client display** is on for that app (HEVC only). The value
is not simply the screen's peak. The compositor shows the video's reference
white (203 cd/m²) as bright as its own (KDE's "SDR brightness"), so on a
1000 cd/m² screen with SDR at 400 cd/m² the video reaches the screen's limit at
507. GNOME does not say how bright a screen gets, so there the peak comes from
the monitor's EDID. The value is read when the stream starts; with several HDR
screens the dimmest one counts. `hestia check-hdr` prints it, and the stream report has it under
"HDR10 game tone mapping".

A host whose own screen isn't in HDR mode sends SDR in the 10-bit stream and
says so. That video is drawn in the window with the stream's own colours, with
no HDR surface or tone map, and a notice says the host is sending SDR.

Hermes can say before the stream starts that it will be SDR, for example for an
app on a private desktop. Hestia then asks for 8-bit video, which costs less to
copy and decode, and shows Hermes's reason. This also applies on Android.

The statistics overlay says which of these a 10-bit stream gets: `HDR` (handed to
the compositor as HDR), `HDR shown as SDR` or `10-bit SDR`. The stream report
counts the pictures of each and notes when it changes. The overlay says nothing
while 10-bit video is converted on the CPU, or on Android.

### VA-API (Linux)

`hestia-media`'s `vaapi` module, built with the `vaapi` feature (on by
default in the app and the CLI). cros-codecs, ChromeOS's stateless decoders
(vendored in `third_party/cros-codecs`), parses the bitstream and keeps the
references; libva runs the GPU's decoder. 8-bit 4:2:0 H.264, HEVC and AV1.
libva is opened at run time (`libva-drm.so.2`, see
`third_party/cros-libva/PATCHES.md`): without it, the probe finds nothing
and OpenH264 decodes.

* **Probe**, at stream start: the render node of the window's GPU first (EGL
  names it; DMA-BUFs import only within one GPU), then every
  `/dev/dri/renderD*`. A device must decode one of H.264, HEVC or AV1 and
  let a surface be exported as a DMA-BUF and imported back, which decoding
  into shared memory needs, or at least exported (see **Memory**; the
  NVIDIA driver exports one layer per plane and its pictures are always
  copied out, see `copies_only`). If another GPU than the window's decodes,
  its pictures are copied too, and Strict GPU-only refuses it. The formats
  offered to the host are the codecs the device decodes, plus OpenH264's
  H.264 when the device has none.
* **Negotiation**: during the RTSP handshake each candidate format is
  configured before it is accepted. VA-API opens a trial session at the
  stream's size and decodes the nearest reference picture for HEVC and AV1;
  a device that fails makes the handshake try the next format.
* **Memory**: once the stream's size is known, the driver allocates the NV12
  surfaces (the codec's minimum plus four: one being decoded into, one
  waiting for the window, one drawn, one kept until the next draw), and each
  is exported once as a DMA-BUF. cros-codecs decodes into frames that import
  those DMA-BUFs back, so every picture is in memory the window can sample.
  A frame goes back to the pool when the decoder no longer needs it as a
  reference and the window has let it go.
  Some drivers cannot decode into imported memory: with the Intel iHD
  driver 26.3.5 every picture of every codec failed in `vaSyncSurface`. So
  when a libva call fails before the first picture has come out, or an
  import is refused, the device switches to decoding into the driver's own
  surfaces, the ones the DMA-BUFs were exported from, and the access unit
  is decoded again at once; the device stays in that mode for the rest of
  the process, so a benchmark's discovery carries over to the stream.
  `HESTIA_VAAPI_SURFACES=driver` or `=imported` fixes the mode instead.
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
  reset flushes the decoder, which resumes at the next keyframe. For H.264
  (`linux_decoder.rs`), a failing keyframe or a terminal error (the device
  cannot be opened, cros-codecs panics) hands the stream to OpenH264, which
  decodes the same keyframe or asks for the next one. HEVC and AV1 can't
  change codec mid-stream: a terminal error stops the stream with the
  reason.

### GStreamer (Linux ARM boards)

ARM boards rarely have VA-API; their video blocks are V4L2 drivers
(stateless: Rockchip, Allwinner, i.MX; stateful: Raspberry Pi) or Rockchip's
MPP. GStreamer wraps them all, so `gst_decoder.rs` drives a fixed pipeline
`appsrc ! h264parse ! <decoder> ! videoconvert ! appsink` through a small C
library (`crates/hestia-media/gst/hestia-gst.c`, built by
`scripts/build-gst-decoder.sh`, shipped in `lib/`). The library is opened at
run time, so GStreamer stays optional.

* **Probe**, on ARM only and after VA-API: `v4l2slh264dec`, `v4l2h264dec`
  and `mppvideodec` in turn decode the first pictures of the reference
  clip, each of which must come out of the call that fed it (a decoder that
  holds pictures back would add latency). The first that passes is kept
  for the rest of the run. H.264 only.
* **Output**: NV12 (what most of these decoders write, so `videoconvert`
  passes it through) or I420, copied into pooled planes for the GPU
  renderer or converted to RGBA on the CPU, as for OpenH264.
* **Failures**: an error, or a picture that doesn't come out within 100 ms,
  reopens the pipeline for the next keyframe. A keyframe that fails is tried
  again on a new pipeline at once; if it fails there too, OpenH264 takes over,
  as for VA-API's H.264.
* **Checked** in CI through FFmpeg's software decoder (`avdec_h264`) in the
  same pipeline: its pictures, as NV12 and I420, must equal OpenH264's. Of
  the hardware decoders, only `v4l2h264dec` has been tried, on one device.

### MediaCodec Direct video (Android)

For HEVC Main 10 in Direct video, Hestia uses the vendor's
`vdec-lowlatency` option on Realtek Codec2 decoders. Android's standard
`low-latency` option can leave some TCL TVs waiting for frames.

If this Realtek decoder fails to start or stalls, Hestia tries once with
its low-latency options disabled. Three input timeouts within ten seconds
also trigger recovery on this path.

The surface the decoder renders to is scaled by the picture scale against
**the window**, not against the box the content view hands out, which can be
smaller. On the SHIELD at 4K that box was 1920x984 and 96 down: the strip above
it was the action bar of Android's default theme, not a system bar. The app's
theme no longer has one. Fitting a 16:9 stream into that box left black along
both sides and along the top, with nothing from the stream missing. The view
goes straight into the decor view, which is as big as the window, and is
measured with the size Android gives it. Don't ask the decor view for its width
while measuring: during a turn of the screen that is still the old one, and the
picture stays small. The Slint path is not affected because the native window's
surface is the window itself.

Where the surface ended up is logged once when it is first laid out, and again
each time its size changes: the screen turns, picture-in-picture opens or
closes, or another picture scale is chosen
(`direct video surface 1920x1080 at 0,0 of a 1920x1080 window`). That tells a
bar that is ours apart from one the stream sent.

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
`hestia-frontend`), which keeps the newest one in a `PictureMailbox`
shared with the UI thread. By default a newer picture replaces one that was
not shown yet (counted as "replaced before handoff" / "replaced before draw"). The
renderers below belong to the Slint shell (`apps/hestia-app`); another UI
toolkit would provide its own (see [FRONTENDS.md](FRONTENDS.md)).

* **RGBA pictures** go to the shell (`View::show_video_frame`); Slint copies
  them into an image on the event loop, then creates a texture for that image
  and uploads it, every frame.
* **Native pictures** only request a redraw. The window's GPU renderer takes
  the next one inside Slint's rendering notifier, with Slint's GL context
  current, and draws it into one RGBA texture that the stream view keeps
  showing as a borrowed texture. Every bit of GL state it changes is put
  back afterwards.
  * Android (`gpu_render.rs`): the hardware buffer becomes an `EGLImage` on
    an external texture, one per buffer and kept while that stream's reader
    lives, so a picture is imported once rather than every frame; the GPU's
    sampler does the YUV to RGB conversion. The buffer goes back to
    MediaCodec with a GPU fence. The extensions that import needs are asked
    for one at a time, and a driver that lacks them (Tegra on Android 11 has
    no native buffer fences) keeps its renderer up rather than failing the
    GPU path: the decoder reads its planes back and this renderer uploads
    them, through the same pass the desktop uses.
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

Settings → **Video frame pacing** decides which native picture a refresh
draws (Direct video on Android has its own schedule, `pacing.rs`):

* *Prefer lowest latency* (default): the newest. When a picture is late, one
  refresh repeats the old picture and the next drops one of the two that
  arrived together.
* *Smoothest*: keeps one earlier picture and draws it first, so two that
  arrive together take successive refreshes. Unless the display is faster
  than the stream, the pictures then stay one refresh behind until another
  late one uses that up.
* *Balanced*: like Smoothest, but when every picture of two seconds had to
  wait for the display (4 ms or more), it drops one to return to the lowest
  delay (*of these, dropped to catch up* in the report). When that did not
  help, because the window is slow or the pictures arrive just too late for a
  refresh, it waits twice as long before the next try, up to 64 seconds. With
  a picture late about once a second it behaves like Smoothest, delay
  included; the rarer late pictures are, the closer it gets to the lowest
  latency, in delay and in drops. It can drop more than the lowest latency
  when the stream is slightly faster than the display. On displays of 120 Hz
  and more a wait is often shorter than 4 ms, so it catches up less often. A
  stream much faster than the display (90 fps on 60 Hz) stays behind, as with
  Smoothest: a drop would not shorten that queue.

Pictures converted on the CPU are not paced: the newest one is shown.

### Variable refresh

A screen with variable refresh (VRR, FreeSync, G-Sync) refreshes when a picture
comes. That removes the wait for the next refresh, but every difference in how
long pictures travel and decode then shows as uneven motion.

Settings → Decoding → **Follow the game's rhythm (beta)** (desktop, off by
default) shows each picture the same time after the host captured it
(`host_pacing.rs`). Hestia learns from the last 240 pictures how long most of
them need, and lets the early ones wait for that. No picture waits longer than
4 ms or half the time between two pictures; one that comes later than planned is
shown at once. This works on top of the frame pacing above and stops by itself,
picture by picture, when

* the compositor doesn't report variable refresh, or can't tell (gamescope),
* the pictures come about as fast as the screen's highest rate. Choose the frame
  rate marked *for variable refresh*, such as 116 fps on a 120 Hz screen,
* the host sends no usable times.

If no picture was shown this way twelve seconds into a stream, Hestia says why,
where it can tell.

To use it, turn on variable refresh for the screen: in KDE Plasma under Display
Configuration → Adaptive sync → Automatic, in Hyprland with `vrr = 2`. Then
stream in full screen, at that frame rate. The report says *shown in the host's rhythm: X of Y
pictures* with the reasons for the others, and *as they are shown* under **Frame
rhythm** says how even it was. A simulation (not a measurement):
`cargo test -p hestia-media motion_follows -- --nocapture`. This hasn't been
tried on a real screen with variable refresh yet.

A simulation (not a measurement) in `picture_mailbox.rs` compares the three:
`cargo test -p hestia-media costs_less_delay -- --nocapture`.

Direct video on Android has no window that draws; there the pacing decides
which refresh a decoded picture is released for (`pacing.rs`):

* *Prefer lowest latency* releases the newest picture for right now. Of two
  released within one refresh, the display shows only the newer one.
* *Balanced* also releases the newest picture at once, but for a refresh of its
  own: the next one a picture can still make, or the one after it when that is
  taken. If that is taken too, as in a burst, the picture replaces the last
  one, and so does the first picture after a burst, so its delay doesn't stay.
  When every picture of two seconds had to wait for an earlier one, one is
  replaced to bring the delay down. When that lasted less than a second, the
  next try waits twice as long, up to 64 seconds. When clearly more pictures
  come than the display has refreshes, as with 120 fps at 60 Hz, none waits:
  each refresh gets the newest. Nothing stays in the codec, and a release is
  never timed before an earlier one.
* *Smoothest* shows pictures oldest first, one per refresh, in a queue of up to
  50 ms. While it is full, output waits in the codec; of more pictures than
  fit, the oldest are dropped.

*The next refresh a picture can make* depends on the device. A phone may need a
few milliseconds from the release to the refresh, a TV about a whole refresh.
Balanced and Smoothest start with half a refresh before the vsync timestamps
and then learn both the real refreshes and the time needed from the system's
render times (Android 13+). The time stays between a quarter of a refresh and
two refreshes. It grows only when more pictures missed a refresh than made it
with less time, and a longer time is forgotten within half a minute or so.
Without render times the start values stay. They also stay on devices whose
render times aren't real: Android's codecs may call back as soon as a picture
is queued and just repeat the time it was released for. Pacing ignores such
times once 30 in a row match the requested ones to the microsecond and at least
one of them is impossible: not after the release, or not yet reached when the
callback came. A later time that differs ends that. When no time within the
bounds explains them, the start values apply for 2 seconds and learning starts
over; each time in a row doubles that, up to 64 seconds. The same happens when
pictures also appear halfway between the refreshes Android reports, as on a
120 Hz display that gives the app 60 Hz. Render times that are off by a constant
few milliseconds can't be told apart from refreshes that are.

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
  recoveries, IDR requests by cause (*from decoder* counts errors, *from
  decoder backlog* a decoder too slow for the stream), the reorder window,
  and the keyframe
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
  *Replaced before draw* includes the pictures dropped to catch up.
  *Variable refresh* is what the compositor reported, not proof that the
  panel's rate changed: *reported for 1180 of 1200 pictures* counts the ones
  shown without a constant refresh rate, *not reported (fixed 60.0 Hz)* means
  every one had a constant rate (the latest is shown), and *cannot tell* means
  there was no feedback, or gamescope, which always reports a fixed rate.
  *Refreshes between new pictures, estimated from timing* leaves out pictures
  without a constant rate, and says so when there were any.
* **Frame rhythm**: where motion becomes uneven. The host puts a time on each
  picture (the RTP timestamp, 90 kHz). For each picture and the one before it,
  the report compares the gap between the host's times with the gap between
  the same two pictures when they arrived (first packet), were decoded and
  were shown. Only gaps are compared, so the clocks need not agree.
  * *Uneven motion* is the short answer: *already in the host's times*, *added
    after the host's times* (and at which of those stages it can be seen), both,
    *little*, or *cannot tell* with the reason. More than one uneven gap in a
    hundred counts.
  * *Host's frame times* counts gaps that differ from the gap before by more
    than half a frame (8.5 ms at 60 fps). A game that runs below the stream's
    rate, or a desktop that only changes now and then, has many.
  * *As pictures arrive* / *as they are decoded* / *as they are shown* count
    gaps that are more than half a frame off the host's, and say by how much
    (p50/p95/p99). One late picture makes two: a long gap and a short one. A
    display that isn't at a multiple of the stream's rate is off by up to one
    of its refreshes. That can stay under the limit and show only in the
    percentiles: 40 fps on a 60 Hz display is always off by 8.3 ms.
  * Pictures the pacing skipped or the network lost are no error by themselves:
    the next one shown is compared with the last one shown, by both clocks.
    They still make motion coarser, so *uneven motion* adds how many of the
    pictures that arrived have no time on screen, when that is more than one
    in a hundred. Pictures the host repeated are passed over, and so are gaps
    over 250 ms (pauses, restarts).
  * **The host's times are not the game's.** Hermes takes them at capture, and
    0.8.1 and older move one within a quarter of a frame of a steady beat onto
    that beat. An even host line doesn't prove that the game was even.
  * The shown times come from the compositor (Wayland) or, on Android 13+,
    from direct video's render callbacks.
    Without them, or when they only repeat the release times (see *direct
    video* below), the line stops at the decoder and says so. *Cannot tell*
    about the host means its times stand still, run backwards or don't run at
    90 kHz, as with hosts that don't send any.
* **Direct video** (Android): releases to the surface and the system's
  render callbacks (Android 13+). *Visible buffer release to render (system
  clock)* is the time from a picture's release to the refresh that showed
  it, as the system reports it; *… to callback arrival* adds the callback's
  own delivery. Pictures are released for the current system time, which
  lets the window replace one still waiting for the screen with a newer one
  instead of queuing both; *Balanced* and *Smoothest* time them half a refresh
  before the one they are meant for.
  *Real display times: not reported by this device* means the render times only
  repeat the times the pictures were released for. The report then leaves out
  everything it would take from them: the time to the screen, the gaps between
  shown pictures and what was not confirmed.
  *Released but not confirmed on screen* counts the releases whose callback
  hadn't come after 5 seconds. Most of them were replaced by a newer picture for
  the same refresh, but a callback can also get lost. *Pictures queued for a
  later refresh* and *pictures dropped to catch up* are the pacing's own
  decisions; the latter includes the pictures Balanced replaced in a burst or
  because the stream is faster than the display.
* **Display refresh** (Android, in every pacing mode): which rate the display
  really ran at.
  * *Panel and app* is the short answer. The panel's rate is that of its active
    mode (`Display.getMode()`). The app's is `Display.getRefreshRate()`, the
    rate of the vsync callbacks Android gives it. From Android 12 the two can
    differ: *DIFFERENT: the panel runs at 120 Hz, the app gets only every 2nd
    refresh (60 Hz)*. Up to Android 11 they are the same. The rate the pacing
    measured from those callbacks (*display refresh seen by pacing*) is compared
    as well. *Prefer lowest latency* and streams without direct video don't
    measure one, and the line says so. The pacing's rate is the one it had most
    often. It counts only while pictures are shown, and not within about a
    second of a change, when the two sides can be a moment apart. The line is
    about the rates the display had longest, counted once a second, because the
    touch that ends a stream can change them. Rates within 3 % count as the
    same, so 59.94 and 60 Hz do.
  * *At the start* is from before the stream asks for a rate, *at the end*
    from just before the stream stops. Changes in between are in the report's
    events with their time, the first 100 of them.
  * *Rate asked for* is what `Surface.setFrameRate` was given on Android 11+,
    for direct video and, above 60 fps, for the app's own window. It is the
    stream's frame rate. Direct video with *Prefer lowest latency* asks for the
    highest rate of the panel that is a whole multiple of it, such as 120 Hz
    for 60 fps: a picture then waits less for the next refresh. It is a hint: Android may keep another rate.
    *Rates the panel has* lists those at the active size, and a faster one if
    another size has it.
  * It doesn't show when a picture was on screen: the *Direct video* and *Frame
    rhythm* lines do. On a panel with a variable refresh rate the mode's rate is
    the highest.
* **Settings**: whether hardware decoding and the GPU path were on, and the
  frame pacing (on Android only where it takes effect).

The live diagnosis (stats overlay, and per second in the report) blames
**decode** when fewer pictures come out of the decoder than went in for two
seconds, and **client frame drops** when the client discards more than 5% of
the decoded pictures (at least three in a second) instead of showing them. A
picture discarded now and then is only counted.

**Fewer frames from the host** states that the host averaged less than 90% of
the requested frame rate over five seconds, at least three of them below it,
while the picture was moving and nothing was lost on the way. It isn't an error, so it has no warning sign and isn't
counted as a spike: a game capped at 30 fps looks like this. When it isn't
intended, look at the game, the capture or the encoder on the host. It says
nothing while the picture stands still, when Hermes only repeats it now and
then (told by the bitrate; PyroWave spends as much on still pictures, so it is
never judged). Any other verdict goes first.

The summary's *Frames* line adds up a session: what the host sent of what was
asked for, what the network lost, and what the client skipped or discarded.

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
buffer release to render* (Android direct video, on devices that report real
display times) carry the way to the refresh that showed the picture.

What the report doesn't see: one-way network delay (only the round trip),
input's way back to the host, the display's delay where the window can't
report it (X11, Slint on Android, compositors without `wp_presentation`),
and the screen's own delay after the refresh.

## 7. Next

* VA-API on Intel hardware and compressed (Intel CCS) surfaces; then
  keeping each buffer's EGL images instead of importing per picture.
* GStreamer decoders on real ARM boards (Raspberry Pi, RK3588): latency
  next to OpenH264, and DMA-BUF output instead of copied planes.
* Verify BT.2020/PQ presentation on Linux and test HDR10 across Android TV decoders.
  `hestia check-hdr` and the stream report's "HDR on this client" section show
  what this machine offers: the compositor's colour management
  (`wp_color_manager_v1`: PQ, BT.2020, and whether each output is in HDR now),
  10-bit EGL window configs, VA-API 10-bit (P010) decoding and whether HDR10
  was offered.

### PyroWave with Hermes

Enable PyroWave on the Hermes host, then select **PyroWave (SDR)** under the
client's video codec settings. Enable hardware decoding and disable HDR (the
exception, for hosts that don't exist yet, is below). Start with 720p60 on a
fast LAN. Auto continues to negotiate H.264, HEVC or AV1.

Linux and the 64-bit Android APKs (arm64-v8a and x86_64) bundle the PyroWave
0.5 runtime pinned to the Hermes encoder revision. The client opens the Vulkan
decoder at the requested resolution before launch. A compatible GPU and driver
are required. SDR video is 8-bit, limited-range BT.709, 4:2:0, with even
dimensions.

On Linux the decoder writes Y, U and V into three linear DMA-BUF images that
the window's renderer imports, so no picture passes through CPU memory. The
stream report then names the decoder **PyroWave (Vulkan, zero-copy)**, and
**Strict GPU-only** can be used. This needs the window's GPU to decode, to
write linear `R8` images that can be shared (`VK_EXT_image_drm_format_modifier`,
`VK_EXT_external_memory_dma_buf`), and to import them in EGL. Four pictures
circulate; if all are still on screen, the new one is skipped. A built-in GPU
decodes only when the computer has no graphics card that PyroWave can use.

Otherwise, and on Android, the decoder is **PyroWave (Vulkan, I420 readback)**:
it writes into pooled I420 planes through the synchronous Vulkan readback API,
and the GL renderer uploads these planes and converts them to RGB. The log says
why (`PyroWave pictures are copied through CPU memory: ...`).
If GPU presentation is disabled or unavailable, the worker converts to RGBA.
Each frame is independent, so a damaged frame can be skipped and an older frame
waiting to decode can be replaced by the newest one.

#### PyroWave in 10 bits (Linux, beta)

With **HDR (beta)** on, PyroWave carries HDR10 from a host that says it can.
No Hermes release does yet, and this has not run against a host or on a GPU.
From other hosts PyroWave streams in 8-bit SDR, with a notice.

* Before launch, the host's `/serverinfo` must have `HermesPyroWaveHdr10` set
  to 1. `ServerCodecModeSupport` has no part in it: other hosts give its
  PyroWave bits other meanings.
* The host's DESCRIBE must have `a=x-hermes-video[0].pyrowave10:1`. The client
  repeats it in ANNOUNCE, with `dynamicRangeMode` 1.
* An HDR launch offers PyroWave in 10 bits only, because an 8-bit stream of a
  screen in HDR mode has wrong colours. If the host then lacks the second line,
  the stream ends with an error.
* The window and screen must show HDR, as under "HDR on Linux" above. If they
  don't, or this GPU can't decode 10 bits, HDR is turned off before launch and
  PyroWave streams in 8-bit SDR, with a notice. `hestia stream` always does
  that. The stream report's "PyroWave HDR10 offer" row says what was missing.

Byte 7 of each frame, part of PyroWave's start-of-frame header, names its
colours: `0x78` is BT.2020 PQ, `0x40` is BT.709 SDR (the host's screen isn't in
HDR mode), both limited range. Any other value ends the stream.

The decoder writes three linear `R16` images. The window imports them when its
EGL lists linear `R16` for ordinary textures, which is checked apart from the
8-bit `R8` images. Otherwise, or when another GPU decodes, the GPU copies its
images into memory the CPU reads, as 16-bit samples
(**PyroWave (Vulkan, 16-bit readback)**); the runtime's own read-back has only
8 bits. Under **Strict GPU-only**, 10 bits are offered only without that copy.

For a local Linux build, run `scripts/build-pyrowave.sh linux target/debug/lib`
(use `target/release/lib` for a release build). The client looks first in
`lib/` beside its executable, then on the system library path. To exercise
the decoder with the encoded test picture on Linux (CI uses Mesa 26 Lavapipe with `LP_NATIVE_VECTOR_WIDTH=512`):

```sh
LD_LIBRARY_PATH="$PWD/target/debug/lib" cargo test -p hestia-media decodes_reference_frame_on_vulkan -- --ignored --test-threads=1
```

For local Android packaging, set `ANDROID_NDK_HOME` to the app's NDK, then
run `scripts/build-pyrowave.sh arm64-v8a jni/arm64-v8a` alongside the matching
`libhestia_app.so`. Repeat for `x86_64` when building that ABI. Pass `jni` to
`scripts/android-package.sh` as usual.

## Linux release checks

Record the Hermes and Hestia commits and the exact package tested. Record the
host and client GPU, render node, kernel, driver versions, compositor, output
mode, requested and negotiated codec, and whether the session was fresh or
resumed. Use the Linux build artifacts from the candidate CI run for the smoke
checks, then try the candidate AppImage in a real Wayland session.

### Check the decoder without a host

Run the CLI from the unpacked Linux archive.

~~~sh
./hestia check-decode --backend software --codec h264 --height 1080 --fps 30
RUST_LOG=info timeout 15s ./hestia check-decode --backend vaapi --codec h264 --height 1080 --fps 60
RUST_LOG=info timeout 15s env HESTIA_VAAPI_SURFACES=driver ./hestia check-decode --backend vaapi --codec h264 --height 1080 --fps 60
~~~

10-bit (HEVC Main10, AV1 10-bit) decodes a bundled 720p HDR10 clip into P010
surfaces and reads it back (streams offer 10-bit as in "HDR on Linux" above):

~~~sh
RUST_LOG=info timeout 15s ./hestia check-decode --backend vaapi --readback --ten-bit --codec hevc
RUST_LOG=info timeout 15s ./hestia check-decode --backend vaapi --readback --ten-bit --codec av1
~~~

Vulkan Video decodes the same clips into P010 DMA-BUFs (no HDR screen
needed for the check):

~~~sh
RUST_LOG=info timeout 15s ./hestia check-decode --backend vulkan-video --ten-bit --codec hevc
RUST_LOG=info timeout 15s ./hestia check-decode --backend vulkan-video --ten-bit --codec av1
~~~

Run each VA-API case for H.264, HEVC and AV1 where the target driver advertises
the corresponding SDR profile. Confirm the driver and, for VA-API, the render
node in the log. Test automatic surface selection and forced driver-owned
surfaces in separate processes. On a known-good device that supports imported
surfaces, repeat with HESTIA_VAAPI_SURFACES=imported to cover that path too.
For a Vulkan Video build and a supported codec, repeat with
--backend vulkan-video. Start at 1080p60 and repeat at 1080p120 and 2160p60
when the device is expected to handle those modes.

The check uses the same bundled clips and decode measurement as Hestia's
graphical Auto selection. It exits with an error on an unavailable backend,
unsupported codec, decode failure or failure to deliver 90% of the
scheduled pictures. Hardware checks fail if the selected hardware decoder is unavailable. The
hardware checks require native output by default. For the NVIDIA VA-API wrapper or changes to CPU readback, use
--backend vaapi --readback and record it as a separate run. CI runs the packaged CLI's software check and tests
H.264 keyframe assembly and decode at 1080p and 4K, including padded shards
at both LAN and WAN packet sizes. Positive VA-API and Vulkan Video results
require a machine with a render node. The offline check stops at the
decoder output.

### Launch a real stream on Wayland

| Host capture and encoder | Client and presentation | Cases to record |
| --- | --- | --- |
| Plasma/KWin with AMD VA-API encoding | Intel Arc with iHD on GNOME Wayland | This regression. Run 1080p60 H.264 with VA-API and with OpenH264. Repeat with Auto and hardware decode at 2880×1920 @ 120. |
| Plasma/KWin with AMD VA-API encoding | AMD with Mesa VA-API on Plasma/KWin | 1080p60 and 4K60, then 120 fps where supported. Run Auto and force each supported codec. Exercise fullscreen on a matching output, windowed and scaled. |
| Plasma/KWin with NVIDIA NVENC or Intel VA-API encoding | NVIDIA, Intel or AMD on Plasma/KWin | Exercise each affected encoder against a known-good client and each affected client decoder against a known-good host. Include the VA-API wrapper or Vulkan Video only where supported and record the actual backend. |

Complete the checklist for each affected capture or decoder path.

- [ ] Start Desktop with a shared display, then with a virtual display. Run the
  detached desktop case for changes to detached capture or session routing.
- [ ] Get a first presented picture, then run a moving workload for at least
  60 seconds. Exercise fresh launch and resume. A first packet, assembled keyframe
  or successful RTSP handshake is insufficient evidence of display output.
- [ ] Confirm the requested codec, resolution and refresh against what was
  negotiated. Check H.264, HEVC and AV1 independently on systems that advertise
  them. Add 10-bit HEVC or AV1 with an HDR-ready output for HDR changes.
- [ ] Confirm the expected renderer and backend in the report. For strict
  GPU-only runs, confirm the host's capture-to-encode path, zero client CPU
  pixel copies and continued Wayland presentation. Record whether the compositor
  used direct scanout when that information is available.
- [ ] Compare decoder errors and resets, recovery requests, displayed cadence
  and latency against the last known-good candidate. Keep stream and relevant
  host logs for failures. A failed hardware check, zero presented pictures or
  an unexpected software fallback keeps the affected path unverified.

Test SDR on wired LAN first to isolate the media path. For transport changes,
repeat on the target network after the LAN baseline. Record each row as
passed, failed, or pending for the specific hardware and candidate. Run the
applicable hardware rows before promoting a candidate for general use.
