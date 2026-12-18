//! Pull-based video decoding on top of libavcodec.
//!
//! `media::VideoDecoder::Decode()` posts a callback when a frame is ready. Here
//! the same split exists, but pulling: `decode()` feeds one `DecoderBuffer` and
//! `receive_frame()` asks for output, which maps onto libavcodec send/receive.

use std::ffi::CString;
use std::os::raw::c_int;
use std::ptr;

use crate::decoder_buffer::DecoderBuffer;
use crate::decoder_result::ReceiveResult;
use crate::demuxer::{VideoCodec, VideoDecoderConfig};
use crate::ffi;
use crate::logging::av_error_string;
use crate::timestamp::{kMicrosecondsPerSecond, kNoTimestamp, Timestamp};
use crate::video_frame::{ColorSpace, VideoFrame};

pub trait VideoDecoder {
    /// Pushes one compressed buffer. Returns false on a hard decoder error.
    fn decode(&mut self, buffer: &DecoderBuffer, error: &mut String) -> bool;

    /// Pulls one frame, or reports that more input is needed.
    fn receive_frame(&mut self, frame: &mut VideoFrame, error: &mut String) -> ReceiveResult;

    /// Signals end of stream; `receive_frame()` then drains until `Eof`.
    fn flush(&mut self, error: &mut String) -> bool;

    /// Drops decoder state after a seek.
    fn reset(&mut self);

    fn draining(&self) -> bool;

    /// `rast` convenience matching the C++ `PullFrame()`.
    fn pull_frame(&mut self, frame: &mut VideoFrame, error: &mut String) -> bool {
        self.receive_frame(frame, error) == ReceiveResult::Frame
    }
}

pub fn create_video_decoder(
    config: &VideoDecoderConfig,
    error: &mut String,
) -> Option<Box<dyn VideoDecoder>> {
    let mut decoder = Box::new(FfmpegVideoDecoder::new());
    if decoder.open(config, error) {
        Some(decoder)
    } else {
        None
    }
}

struct FfmpegVideoDecoder {
    context: *mut ffi::AVCodecContext,
    packet: *mut ffi::AVPacket,
    scratch_frame: *mut ffi::AVFrame,
    last_chunk_timestamp: Timestamp,
    last_chunk_duration: Timestamp,
    stream_colorspace: ffi::AVColorSpace,
    stream_range: ffi::AVColorRange,
    draining: bool,
    eof: bool,
}

unsafe impl Send for FfmpegVideoDecoder {}

impl FfmpegVideoDecoder {
    fn new() -> Self {
        Self {
            context: ptr::null_mut(),
            packet: ptr::null_mut(),
            scratch_frame: ptr::null_mut(),
            last_chunk_timestamp: kNoTimestamp,
            last_chunk_duration: 0,
            stream_colorspace: ffi::AVCOL_SPC_UNSPECIFIED,
            stream_range: ffi::AVCOL_RANGE_UNSPECIFIED,
            draining: false,
            eof: false,
        }
    }

    fn open(&mut self, config: &VideoDecoderConfig, error: &mut String) -> bool {
        unsafe {
            let mut codec: *const ffi::AVCodec = ptr::null();
            if config.codec_id >= 0 {
                codec = ffi::avcodec_find_decoder(config.codec_id as ffi::AVCodecID);
            }
            if codec.is_null() && !config.codec_name.is_empty() {
                let name = CString::new(config.codec_name.as_str()).unwrap_or_default();
                codec = ffi::avcodec_find_decoder_by_name(name.as_ptr());
            }
            if codec.is_null() {
                *error = format!("no libavcodec decoder for {}", config.codec_name);
                return false;
            }

            self.context = ffi::avcodec_alloc_context3(codec);
            if self.context.is_null() {
                *error = "avcodec_alloc_context3 failed".to_string();
                return false;
            }
            (*self.context).pkt_timebase = ffi::AVRational {
                num: 1,
                den: kMicrosecondsPerSecond as c_int,
            };
            (*self.context).thread_count = 0; // let libavcodec pick

            // Seed stream-level colour metadata; frames inherit it when the
            // bitstream leaves the fields unset.
            self.stream_colorspace = match config.color_space {
                ColorSpace::BT709 => ffi::AVCOL_SPC_BT709,
                ColorSpace::BT601 => ffi::AVCOL_SPC_SMPTE170M,
                ColorSpace::BT2020 => ffi::AVCOL_SPC_BT2020_NCL,
                ColorSpace::Unknown => ffi::AVCOL_SPC_UNSPECIFIED,
            };
            self.stream_range = if config.full_range {
                ffi::AVCOL_RANGE_JPEG
            } else if config.color_space == ColorSpace::Unknown {
                ffi::AVCOL_RANGE_UNSPECIFIED
            } else {
                ffi::AVCOL_RANGE_MPEG
            };

            if !config.extradata.is_empty() {
                let size = config.extradata.len();
                let padding = ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
                (*self.context).extradata = (ffi::av_mallocz(size + padding) as *mut u8).cast();
                if (*self.context).extradata.is_null() {
                    *error = "av_mallocz(extradata) failed".to_string();
                    return false;
                }
                ptr::copy_nonoverlapping(
                    config.extradata.as_ptr(),
                    (*self.context).extradata,
                    size,
                );
                (*self.context).extradata_size = size as c_int;
            }

            let ret = ffi::avcodec_open2(self.context, codec, ptr::null_mut());
            if ret < 0 {
                *error = format!("avcodec_open2: {}", av_error_string(ret));
                return false;
            }

            self.packet = ffi::av_packet_alloc();
            if self.packet.is_null() {
                *error = "av_packet_alloc failed".to_string();
                return false;
            }
            true
        }
    }
}

impl VideoDecoder for FfmpegVideoDecoder {
    fn decode(&mut self, chunk: &DecoderBuffer, error: &mut String) -> bool {
        if self.context.is_null() {
            *error = "decode after close".to_string();
            return false;
        }
        unsafe {
            (*self.packet).data = chunk.data.as_ptr() as *mut u8;
            (*self.packet).size = chunk.data.len() as c_int;
            (*self.packet).pts = if chunk.timestamp == kNoTimestamp {
                ffi::AV_NOPTS_VALUE
            } else {
                chunk.timestamp
            };
            (*self.packet).dts = (*self.packet).pts;
            (*self.packet).duration = chunk.duration;
            (*self.packet).flags = if chunk.is_key_frame {
                ffi::AV_PKT_FLAG_KEY as i32
            } else {
                0
            };
            self.last_chunk_timestamp = chunk.timestamp;
            self.last_chunk_duration = chunk.duration;

            let ret = ffi::avcodec_send_packet(self.context, self.packet);
            (*self.packet).data = ptr::null_mut();
            (*self.packet).size = 0;
            if ret < 0 && ret != ffi::AVERROR_EAGAIN {
                *error = format!("avcodec_send_packet: {}", av_error_string(ret));
                return false;
            }
            true
        }
    }

    fn receive_frame(&mut self, frame: &mut VideoFrame, error: &mut String) -> ReceiveResult {
        if self.context.is_null() {
            *error = "receive after close".to_string();
            return ReceiveResult::Error;
        }
        unsafe {
            // Keep one AVFrame around for calls that only discover EAGAIN/EOF;
            // it is handed off to VideoFrame only when a frame is produced.
            let mut decoded = self.scratch_frame;
            if decoded.is_null() {
                decoded = ffi::av_frame_alloc();
                if decoded.is_null() {
                    *error = "av_frame_alloc failed".to_string();
                    return ReceiveResult::Error;
                }
                self.scratch_frame = decoded;
            }
            let ret = ffi::avcodec_receive_frame(self.context, decoded);
            if ret == 0 {
                self.scratch_frame = ptr::null_mut();
                if (*decoded).colorspace == ffi::AVCOL_SPC_UNSPECIFIED {
                    (*decoded).colorspace = self.stream_colorspace;
                }
                if (*decoded).color_range == ffi::AVCOL_RANGE_UNSPECIFIED {
                    (*decoded).color_range = self.stream_range;
                }
                let timestamp = if (*decoded).best_effort_timestamp != ffi::AV_NOPTS_VALUE {
                    (*decoded).best_effort_timestamp
                } else if (*decoded).pts != ffi::AV_NOPTS_VALUE {
                    (*decoded).pts
                } else {
                    self.last_chunk_timestamp
                };
                let duration = if (*decoded).duration > 0 {
                    (*decoded).duration
                } else {
                    self.last_chunk_duration
                };
                let keyframe = ((*decoded).flags & ffi::AV_FRAME_FLAG_KEY as i32) != 0;
                *frame = VideoFrame::adopt(decoded, timestamp, duration, keyframe);
                return ReceiveResult::Frame;
            }
            if ret == ffi::AVERROR_EAGAIN {
                return ReceiveResult::NeedInput;
            }
            if ret == ffi::AVERROR_EOF {
                self.eof = true;
                return ReceiveResult::Eof;
            }
            *error = format!("avcodec_receive_frame: {}", av_error_string(ret));
            ReceiveResult::Error
        }
    }

    fn flush(&mut self, error: &mut String) -> bool {
        if self.context.is_null() {
            *error = "flush after close".to_string();
            return false;
        }
        let ret = unsafe { ffi::avcodec_send_packet(self.context, ptr::null()) };
        if ret == ffi::AVERROR_EOF {
            self.eof = true;
            return true;
        }
        if ret < 0 && ret != ffi::AVERROR_EAGAIN {
            *error = format!("avcodec_send_packet(EOS): {}", av_error_string(ret));
            return false;
        }
        self.draining = true;
        true
    }

    fn reset(&mut self) {
        if !self.context.is_null() {
            unsafe { ffi::avcodec_flush_buffers(self.context) };
        }
        self.draining = false;
        self.eof = false;
    }

    fn draining(&self) -> bool {
        self.draining
    }
}

impl Drop for FfmpegVideoDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.scratch_frame.is_null() {
                ffi::av_frame_free(&mut self.scratch_frame);
            }
            if !self.packet.is_null() {
                ffi::av_packet_free(&mut self.packet);
            }
            if !self.context.is_null() {
                ffi::avcodec_free_context(&mut self.context);
            }
        }
    }
}

#[allow(dead_code)]
fn _assert_codec(_: VideoCodec) {}
