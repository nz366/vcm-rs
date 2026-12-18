//! Generates the FFmpeg and SDL2 bindings and records the link flags.
//!
//! The library talks to libav* and SDL2 directly; `bindgen` keeps the raw
//! structs (AVFrame, AVPacket, AVCodecContext, SDL_Event) in sync with the
//! installed headers so the hot paths stay a plain C call away.

use std::path::PathBuf;
use std::process::Command;

const LIBS: &[&str] = &[
    "libavformat",
    "libavcodec",
    "libavutil",
    "libswscale",
    "libswresample",
    "sdl2",
];

fn pkg_config(args: &[&str], lib: &str) -> String {
    let output = Command::new("pkg-config")
        .args(args)
        .arg(lib)
        .output()
        .unwrap_or_else(|e| panic!("failed to run pkg-config for {lib}: {e}"));
    if !output.status.success() {
        panic!(
            "pkg-config {} {lib} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn main() {
    for lib in LIBS {
        let _ = pkg_config(&["--exists"], lib);
    }
    for lib in LIBS {
        for token in pkg_config(&["--libs-only-L"], lib).split_whitespace() {
            if let Some(path) = token.strip_prefix("-L") {
                println!("cargo:rustc-link-search=native={path}");
            }
        }
        for token in pkg_config(&["--libs-only-l"], lib).split_whitespace() {
            if let Some(name) = token.strip_prefix("-l") {
                println!("cargo:rustc-link-lib={name}");
            }
        }
    }

    let mut include_dirs: Vec<String> = Vec::new();
    for lib in LIBS {
        for token in pkg_config(&["--cflags-only-I"], lib).split_whitespace() {
            if let Some(path) = token.strip_prefix("-I") {
                include_dirs.push(path.to_string());
            }
        }
    }
    if let Ok(extra) = std::env::var("VCM_FFMPEG_INCLUDE_DIR") {
        include_dirs.push(extra);
    }
    for dir in &include_dirs {
        println!("cargo:rerun-if-changed={dir}");
    }

    let header = r#"
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/frame.h>
#include <libavutil/opt.h>
#include <libavutil/channel_layout.h>
#include <libavutil/samplefmt.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>
#include <libswresample/swresample.h>
#include <SDL2/SDL.h>
#include <sys/resource.h>
"#;

    let mut builder = bindgen::Builder::default()
        .header_contents("vcm_wrapper.h", header)
        // glibc 2.4x exposes these as both macros and enum values, which
        // makes bindgen emit the same const twice.
        .blocklist_item("FP_.*")
        // Keep FFmpeg/SDL enum constants under their C names (AV_PIX_FMT_*,
        // SDLK_*, ...) instead of bindgen's `AVPixelFormat_...` prefix.
        .prepend_enum_name(false)
        .allowlist_item("AV.*")
        .allowlist_item("av.*")
        .allowlist_item("Sws.*")
        .allowlist_item("sws.*")
        .allowlist_item("SWS_.*")
        .allowlist_item("Swr.*")
        .allowlist_item("swr.*")
        .allowlist_item("SDL.*")
        .allowlist_item("SDLK_.*")
        .allowlist_item("AUDIO_.*")
        .allowlist_item("getrusage")
        .allowlist_item("rusage")
        .allowlist_item("RUSAGE_SELF")
        .derive_default(false)
        .derive_debug(false)
        .layout_tests(false)
        .clang_arg("-D_GNU_SOURCE=1")
        .clang_arg("-D_REENTRANT=1");
    for dir in &include_dirs {
        builder = builder.clang_arg(format!("-I{dir}"));
    }
    let bindings = builder.generate().expect("bindgen failed for FFmpeg/SDL2");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    bindings
        .write_to_file(out.join("bindings.rs"))
        .expect("failed to write bindings.rs");
}
