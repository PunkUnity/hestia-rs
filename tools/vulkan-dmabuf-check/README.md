# Linux Vulkan decode and DMA-BUF check

This program derives a Vulkan device from the specified DRM render node. It
decodes a local video using FFmpeg Vulkan Video, requests DRM-modifier
surfaces, and maps each decoded picture to DRM PRIME with direct read-only
mapping. It reports the native pixel format, transfer function, DMA-BUF layer
formats, modifiers and throughput. A successful run verifies that decode
surfaces can reach the DMA-BUF boundary without a CPU readback. Display
presentation and HDR output need separate on-device checks.

Build with Vulkan headers and an FFmpeg development package compiled with
Vulkan Video decode and libdrm.

```sh
cc -O2 -Wall -Wextra -Werror tools/vulkan-dmabuf-check/main.c \
  $(pkg-config --cflags --libs libavformat libavcodec libavutil) \
  -o vulkan-dmabuf-check
./vulkan-dmabuf-check sample.mp4 /dev/dri/renderD128
```

Use the render node of the intended GPU. For throughput comparisons, use the
same moving 4K60 and 4K120 HDR10 samples on each system. Record the first
frame's format and transfer and report the number of exported frames. A
failure to allocate or map modifier surfaces can still allow decode into
optimal-tiling Vulkan images on a shared Vulkan presenter.
