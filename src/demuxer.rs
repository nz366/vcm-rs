//! Pull-based demuxing: `Demuxer` + `DemuxerStream`, with `read()` returning a
//! buffer instead of invoking a `ReadCB`.

use crate::decoder_buffer::DecoderBuffer;
use crate::file_reader::{DefaultFileReader, FileReader};
use crate::timestamp::Timestamp;
use crate::video_frame::ColorSpace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    Unknown,
    H264,
    H265,
    Vp8,
    Vp9,
    Av1,
    Mpeg2,
    Mpeg4,
    Theora,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::Unknown => "unknown",
            VideoCodec::H264 => "h264",
            VideoCodec::H265 => "h265",
            VideoCodec::Vp8 => "vp8",
            VideoCodec::Vp9 => "vp9",
            VideoCodec::Av1 => "av1",
            VideoCodec::Mpeg2 => "mpeg2",
            VideoCodec::Mpeg4 => "mpeg4",
            VideoCodec::Theora => "theora",
        }
    }
}

/// The container-level description the decoder needs, named after
/// `media::VideoDecoderConfig`.
#[derive(Clone, Debug)]
pub struct VideoDecoderConfig {
    pub codec: VideoCodec,
    pub codec_name: String,
    pub codec_id: i32,
    pub coded_width: i32,
    pub coded_height: i32,
    pub frame_rate: f64,
    pub bit_depth: i32,
    pub extradata: Vec<u8>,
    pub color_space: ColorSpace,
    pub full_range: bool,
}

impl Default for VideoDecoderConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::Unknown,
            codec_name: String::new(),
            codec_id: -1,
            coded_width: 0,
            coded_height: 0,
            frame_rate: 0.0,
            bit_depth: 8,
            extradata: Vec::new(),
            color_space: ColorSpace::Unknown,
            full_range: false,
        }
    }
}

/// Named after `media::AudioDecoderConfig`.
#[derive(Clone, Debug, Default)]
pub struct AudioDecoderConfig {
    pub codec_name: String,
    pub codec_id: i32,
    pub sample_rate: i32,
    pub channels: i32,
    pub channel_layout: u64,
    pub bit_rate: i32,
    pub extradata: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemuxerStreamType {
    Video,
    Audio,
}

/// `media::DemuxerStream::Type`.
pub trait DemuxerStream {
    fn stream_type(&self) -> DemuxerStreamType;

    /// Only the accessor matching `stream_type()` is `Some`.
    fn video_decoder_config(&self) -> Option<&VideoDecoderConfig>;
    fn audio_decoder_config(&self) -> Option<&AudioDecoderConfig>;

    /// Pulls the next compressed buffer. Returns false at end of stream (empty
    /// error) or on a hard error (error filled in).
    fn read(&mut self, buffer: &mut DecoderBuffer, error: &mut String) -> bool;

    /// Drops any buffers queued by a preceding `Demuxer::seek()`.
    fn reset(&mut self);

    /// Average frame duration derived from the container, in microseconds.
    fn frame_duration(&self) -> Timestamp {
        0
    }
}

/// `media::Demuxer`: owns the container and exposes one stream per type.
///
/// Streams are handed out as raw pointers on purpose: the renderer keeps both
/// of them while still seeking the demuxer, which a `&mut` borrow cannot
/// express. They are owned by the demuxer and live as long as it does.
pub trait Demuxer {
    fn duration(&self) -> Timestamp;

    /// Seeks to the keyframe at or before `timestamp`; streams must be reset.
    fn seek(&mut self, timestamp: Timestamp, error: &mut String) -> bool;

    fn video_stream(&mut self) -> Option<*mut dyn DemuxerStream>;
    fn audio_stream(&mut self) -> Option<*mut dyn DemuxerStream>;
}

/// `Demuxer::Create()`.
pub fn create_demuxer(path: &str, error: &mut String) -> Option<Box<dyn Demuxer>> {
    let reader = match DefaultFileReader::open(path) {
        Ok(reader) => reader,
        Err(e) => {
            *error = format!("open media file {path}: {e}");
            return None;
        }
    };
    create_demuxer_from_reader(Box::new(reader), path, error)
}

/// Creates a demuxer from a custom seekable byte source.
pub fn create_demuxer_from_reader(
    reader: Box<dyn FileReader>,
    label: &str,
    error: &mut String,
) -> Option<Box<dyn Demuxer>> {
    crate::ffmpeg_demuxer::FfmpegDemuxer::create(reader, label, error)
}
