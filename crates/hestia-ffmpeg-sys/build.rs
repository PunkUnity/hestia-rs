//! Builds the pinned FFmpeg (`scripts/build-ffmpeg.sh`) and generates the
//! bindings Hestia's Vulkan Video decoder uses. Set `HESTIA_FFMPEG_DIR` to a
//! prefix that script already filled (CI caches one) to skip the build.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=HESTIA_FFMPEG_DIR");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let script = manifest.join("../../scripts/build-ffmpeg.sh");
    println!("cargo:rerun-if-changed={}", script.display());
    let prefix = match env::var_os("HESTIA_FFMPEG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => {
            let prefix = out.join("ffmpeg");
            let status = Command::new("bash")
                .arg(&script)
                .arg(&prefix)
                .status()
                .expect("run scripts/build-ffmpeg.sh");
            assert!(status.success(), "scripts/build-ffmpeg.sh failed");
            prefix
        }
    };
    link(&prefix);
    bind(&prefix, &out);
}

fn link(prefix: &Path) {
    println!("cargo:rustc-link-search=native={}", prefix.join("lib").display());
    println!("cargo:rustc-link-lib=static=avcodec");
    println!("cargo:rustc-link-lib=static=avutil");
    println!("cargo:rustc-link-lib=dylib=m");
}

fn bind(prefix: &Path, out: &Path) {
    let include = prefix.join("include");
    let header = out.join("hestia-ffmpeg.h");
    std::fs::write(
        &header,
        "#include <libavcodec/avcodec.h>\n\
         #include <libavutil/hwcontext.h>\n\
         #include <libavutil/hwcontext_vulkan.h>\n\
         #include <libavutil/pixdesc.h>\n",
    )
    .expect("write header");
    bindgen::Builder::default()
        .header(header.to_string_lossy())
        .clang_arg(format!("-I{}", include.display()))
        .allowlist_function("av_.*|avcodec_.*")
        .allowlist_type("AV.*")
        .allowlist_var("AV_.*|AVERROR_.*|LIBAV.*|FF_.*")
        .default_enum_style(bindgen::EnumVariation::Rust { non_exhaustive: false })
        // Vulkan values come from drivers and FFmpeg as plain integers.
        .constified_enum("Vk.*")
        .derive_default(true)
        .layout_tests(false)
        .generate_comments(false)
        .generate()
        .expect("generate FFmpeg bindings")
        .write_to_file(out.join("bindings.rs"))
        .expect("write FFmpeg bindings");
}
