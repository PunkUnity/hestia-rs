# Hestia RS changes to cros-libva

Upstream: https://github.com/chromeos/cros-libva at
`59384456ac2ae78c0c3e5515f41ef1efd9b802cf` (the `lib` crate; the revision
cros-codecs pins). Used through `[patch."https://github.com/chromeos/cros-libva"]`
in the workspace `Cargo.toml`.

## Separate-layers DMA-BUF export

`Surface::export_prime` always asks for one composed layer
(`VA_EXPORT_SURFACE_COMPOSED_LAYERS`). The NVIDIA VA-API driver
(nvidia-vaapi-driver) only supports `VA_EXPORT_SURFACE_SEPARATE_LAYERS` and
answers anything else with `VA_STATUS_ERROR_INVALID_SURFACE`, so the export
failed with "invalid VASurfaceID" and Hestia fell back to software decoding.

`Surface::export_prime_separate_layers` asks for one layer per plane (for
NV12, an R8 layer and a GR88 layer). `export_prime` is unchanged.

## Surfaces that don't own their VA surface

`Surface` always destroyed its VA surface when dropped, so every handle on a
surface had to be a new one. The NVIDIA VA-API driver's releases (through
0.0.15) give each new surface one of the decoder's 32 picture slots and never
hand it back, so importing a frame's memory anew for every picture made every
decode fail after about 31 pictures (`VA_STATUS_ERROR_MAX_NUM_EXCEEDED`).

`Surface::from_raw_parts` wraps an existing surface, and
`SurfaceMemoryDescriptor::destroy_on_drop` (forwarded from
`ExternalBufferDescriptor::destroy_on_drop`, both default true) lets a
descriptor say that something else owns it. Hestia hands cros-codecs such
handles on one shared surface per frame memory.

## Optional Linux runtime

Generate a libloading table for the VA entry points used by this crate.
Opening a DRM display loads libva-drm.so.2 and its libva dependency once.
Missing libraries or symbols fail the probe so OpenH264 remains usable.
The build still needs libva headers. Keep the function allowlist in
bindgen_gen.rs in sync when updating the wrappers.

Debian 12's JPEG picture struct lacks the crop rectangle. Check the header
before assigning it so both layouts build with the installed headers.

## Reading surfaces into one image

`Image::create_from` creates, reads, maps and destroys a `VAImage` for every
read. The NVIDIA VA-API driver allocates a new host buffer for each image, so
reading every 4K picture that way costs a 12 MB allocation and its page faults
per picture.

`ReusableImage` keeps one image: `ReusableImage::read_from` calls `vaGetImage`
into it and maps it, and the returned mapping unmaps on drop. Hestia reads
pictures back through it on drivers that can't share decoded pictures with the
GPU.
