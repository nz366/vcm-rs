//! vcm-rs: a pull-based media player library, ported from the C++ `vcm`
//! (itself shaped after Chromium's `//media`).
//!
//! FFmpeg and SDL2 are called through raw bindings and the decode loop is
//! synchronous, so the port keeps the C++ call graph and its hot path: one
//! `avcodec_receive_frame` per frame, one `SDL_UpdateYUVTexture` per present,
//! and no intermediate copy unless a pixel format actually needs converting.

#![allow(non_upper_case_globals, non_camel_case_types, non_snake_case)]
#![allow(clippy::missing_safety_doc)]

#[allow(dead_code, unnecessary_transmutes, clippy::all)]
pub(crate) mod ffi {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

    pub use std::os::raw::c_int;

    /// `AV_NOPTS_VALUE` is a plain macro, so bindgen leaves it out.
    pub const AV_NOPTS_VALUE: i64 = i64::MIN;
    /// `AVERROR_EOF` (FFERRTAG('E', 'O', 'F', ' ')).
    pub const AVERROR_EOF: c_int = -541_478_725;
    /// `AVERROR(EAGAIN)` is `-EAGAIN` on every platform FFmpeg supports.
    pub const AVERROR_EAGAIN: c_int = -11;
    /// `AV_TIME_BASE_Q` is a compound literal in the headers.
    pub const AV_TIME_BASE_Q: AVRational = AVRational {
        num: 1,
        den: AV_TIME_BASE as c_int,
    };
    /// `SDL_WINDOWPOS_CENTERED` is `SDL_WINDOWPOS_CENTERED_DISPLAY(0)`.
    pub const SDL_WINDOWPOS_CENTERED: c_int = SDL_WINDOWPOS_CENTERED_MASK as c_int;
}

pub mod audio_buffer;
pub mod audio_decoder;
pub mod audio_renderer_sink;
pub mod cpal_audio_renderer_sink;
pub mod decoder_buffer;
pub mod decoder_result;
pub mod demuxer;
pub mod file_reader;
pub mod logging;
pub mod perf;
pub mod pull_renderer;
#[cfg(feature = "sdl-audio")]
pub mod sdl_audio_renderer_sink;
pub mod sdl_video_renderer_sink;
pub mod timestamp;
pub mod video_decoder;
pub mod video_frame;
pub mod video_renderer_sink;

mod ffmpeg_demuxer;

pub use decoder_buffer::DecoderBuffer;
pub use decoder_result::ReceiveResult;
pub use demuxer::{
    create_demuxer, create_demuxer_from_reader, AudioDecoderConfig, Demuxer, DemuxerStream,
    DemuxerStreamType, VideoCodec, VideoDecoderConfig,
};
pub use file_reader::{DefaultFileReader, FileReader};
pub use perf::{
    DriftStats, PerfMetrics, ResourceSnapshot, ResourceUsage, SinkPerfStats, TimingStats,
};
pub use timestamp::{
    kMicrosecondsPerSecond, kNoTimestamp, seconds_to_timestamp, timestamp_to_seconds, Timestamp,
};
pub use video_frame::{ColorSpace, PixelFormat, VideoFrame, VideoFrameConverter};

/// ABI marker exported with Stabby canaries for Rust dynamic-library consumers.
///
/// Rust APIs exchanged through the `dylib` still require the same compatible
/// Rust toolchain on both sides; the marker provides an explicit symbol for
/// consumers to verify that the expected `vcm` library was loaded.
pub const ABI_VERSION: u32 = 1;

#[stabby::export(canaries)]
pub fn abi_version() -> u32 {
    ABI_VERSION
}
