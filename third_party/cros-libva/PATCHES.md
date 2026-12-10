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
