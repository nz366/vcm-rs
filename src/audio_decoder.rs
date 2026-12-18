//! Pull-based audio decoding, mirroring `media::AudioDecoder` send/receive.

use std::ffi::CString;
use std::os::raw::c_int;
use std::ptr;

use crate::audio_buffer::AudioBuffer;
use crate::decoder_buffer::DecoderBuffer;
use crate::decoder_result::ReceiveResult;
use crate::demuxer::AudioDecoderConfig;
use crate::ffi;
use crate::logging::av_error_string;
use crate::timestamp::{kMicrosecondsPerSecond, kNoTimestamp, Timestamp};

pub trait AudioDecoder {
    fn decode(&mut self, buffer: &DecoderBuffer, error: &mut String) -> bool;
    fn receive_frame(&mut self, buffer: &mut AudioBuffer, error: &mut String) -> ReceiveResult;
    fn flush(&mut self, error: &mut String) -> bool;
    fn reset(&mut self);
    fn draining(&self) -> bool;
}

pub fn create_audio_decoder(
    config: &AudioDecoderConfig,
    error: &mut String,
) -> Option<Box<dyn AudioDecoder>> {
    let mut decoder = Box::new(FfmpegAudioDecoder::new());
    if decoder.open(config, error) {
        Some(decoder)
    } else {
        None
    }
}

struct FfmpegAudioDecoder {
    context: *mut ffi::AVCodecContext,
    packet: *mut ffi::AVPacket,
    frame: *mut ffi::AVFrame,
    swr: *mut ffi::SwrContext,
    swr_layout: ffi::AVChannelLayout,
    swr_channels: i32,
    swr_format: i32,
    swr_rate: i32,
    draining: bool,
    sample_rate: i32,
    channels: i32,
    last_timestamp: Timestamp,
    last_duration: Timestamp,
}

unsafe impl Send for FfmpegAudioDecoder {}

impl FfmpegAudioDecoder {
    fn new() -> Self {
        Self {
            context: ptr::null_mut(),
            packet: ptr::null_mut(),
            frame: ptr::null_mut(),
            swr: ptr::null_mut(),
            swr_layout: unsafe { std::mem::zeroed() },
            swr_channels: 0,
            swr_format: -1,
            swr_rate: 0,
            draining: false,
            sample_rate: 0,
            channels: 0,
            last_timestamp: kNoTimestamp,
            last_duration: 0,
        }
    }

    fn open(&mut self, info: &AudioDecoderConfig, error: &mut String) -> bool {
        unsafe {
            let mut codec: *const ffi::AVCodec = ptr::null();
            if info.codec_id >= 0 {
                codec = ffi::avcodec_find_decoder(info.codec_id as ffi::AVCodecID);
            }
            if codec.is_null() && !info.extradata.is_empty() {
                let name = CString::new(info.codec_name.as_str()).unwrap_or_default();
                codec = ffi::avcodec_find_decoder_by_name(name.as_ptr());
            }
            if codec.is_null() {
                *error = format!("no decoder for audio codec {}", info.codec_name);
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
            (*self.context).thread_count = 0;
            (*self.context).sample_rate = info.sample_rate;
            if info.channel_layout != 0 {
                ffi::av_channel_layout_from_mask(
                    &mut (*self.context).ch_layout,
                    info.channel_layout,
                );
            } else {
                ffi::av_channel_layout_default(
                    &mut (*self.context).ch_layout,
                    info.channels as c_int,
                );
            }

            if !info.extradata.is_empty() {
                let size = info.extradata.len();
                let padding = ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
                (*self.context).extradata = (ffi::av_mallocz(size + padding) as *mut u8).cast();
                if (*self.context).extradata.is_null() {
                    *error = "av_mallocz(extradata) failed".to_string();
                    return false;
                }
                ptr::copy_nonoverlapping(info.extradata.as_ptr(), (*self.context).extradata, size);
                (*self.context).extradata_size = size as c_int;
            }

            let ret = ffi::avcodec_open2(self.context, codec, ptr::null_mut());
            if ret < 0 {
                *error = format!(
                    "avcodec_open2({}): {}",
                    info.codec_name,
                    av_error_string(ret)
                );
                return false;
            }

            self.sample_rate = info.sample_rate;
            self.channels = info.channels;
            self.packet = ffi::av_packet_alloc();
            self.frame = ffi::av_frame_alloc();
            if self.packet.is_null() || self.frame.is_null() {
                *error = "av_packet_alloc/av_frame_alloc failed".to_string();
                return false;
            }
            true
        }
    }

    fn ensure_resampler(&mut self, frame: *const ffi::AVFrame, error: &mut String) -> bool {
        unsafe {
            let channels = (*frame).ch_layout.nb_channels;
            if !self.swr.is_null()
                && self.swr_channels == channels
                && self.swr_format == (*frame).format
                && self.swr_rate == (*frame).sample_rate
            {
                return true;
            }
            if !self.swr.is_null() {
                ffi::swr_free(&mut self.swr);
                ffi::av_channel_layout_uninit(&mut self.swr_layout);
            }
            ffi::av_channel_layout_copy(&mut self.swr_layout, &(*frame).ch_layout);
            let ret = ffi::swr_alloc_set_opts2(
                &mut self.swr,
                &self.swr_layout,
                ffi::AV_SAMPLE_FMT_S16,
                (*frame).sample_rate,
                &(*frame).ch_layout,
                (*frame).format as ffi::AVSampleFormat,
                (*frame).sample_rate,
                0,
                ptr::null_mut(),
            );
            if ret < 0 || self.swr.is_null() {
                *error = format!("swr_alloc_set_opts2: {}", av_error_string(ret));
                return false;
            }
            if ffi::swr_init(self.swr) < 0 {
                *error = "swr_init failed".to_string();
                ffi::swr_free(&mut self.swr);
                return false;
            }
            self.swr_channels = channels;
            self.swr_format = (*frame).format;
            self.swr_rate = (*frame).sample_rate;
            true
        }
    }
}

impl AudioDecoder for FfmpegAudioDecoder {
    fn decode(&mut self, chunk: &DecoderBuffer, error: &mut String) -> bool {
        if self.context.is_null() {
            return false;
        }
        unsafe {
            ffi::av_packet_unref(self.packet);
            (*self.packet).data = chunk.data.as_ptr() as *mut u8;
            (*self.packet).size = chunk.data.len() as c_int;
            (*self.packet).pts = if chunk.timestamp == kNoTimestamp {
                ffi::AV_NOPTS_VALUE
            } else {
                chunk.timestamp
            };
            (*self.packet).dts = (*self.packet).pts;
            (*self.packet).duration = chunk.duration;
            let ret = ffi::avcodec_send_packet(self.context, self.packet);
            if ret < 0 && ret != ffi::AVERROR_EAGAIN {
                *error = format!("avcodec_send_packet: {}", av_error_string(ret));
                return false;
            }
            self.draining = false;
            true
        }
    }

    fn receive_frame(&mut self, buffer: &mut AudioBuffer, error: &mut String) -> ReceiveResult {
        if self.context.is_null() {
            return ReceiveResult::Error;
        }
        unsafe {
            let ret = ffi::avcodec_receive_frame(self.context, self.frame);
            if ret == ffi::AVERROR_EAGAIN {
                return ReceiveResult::NeedInput;
            }
            if ret == ffi::AVERROR_EOF {
                return ReceiveResult::Eof;
            }
            if ret < 0 {
                *error = format!("avcodec_receive_frame: {}", av_error_string(ret));
                return ReceiveResult::Error;
            }

            let mut timestamp = kNoTimestamp;
            if (*self.frame).best_effort_timestamp != ffi::AV_NOPTS_VALUE {
                timestamp = ffi::av_rescale_q(
                    (*self.frame).best_effort_timestamp,
                    (*self.context).pkt_timebase,
                    ffi::AV_TIME_BASE_Q,
                );
            } else if (*self.frame).pts != ffi::AV_NOPTS_VALUE {
                timestamp = ffi::av_rescale_q(
                    (*self.frame).pts,
                    (*self.context).pkt_timebase,
                    ffi::AV_TIME_BASE_Q,
                );
            } else if self.last_timestamp != kNoTimestamp {
                timestamp = self.last_timestamp + self.last_duration;
            }

            if !self.ensure_resampler(self.frame, error) {
                ffi::av_frame_unref(self.frame);
                return ReceiveResult::Error;
            }

            let channels = (*self.frame).ch_layout.nb_channels;
            let sample_rate = if (*self.frame).sample_rate > 0 {
                (*self.frame).sample_rate
            } else {
                self.sample_rate
            };
            if channels <= 0 || sample_rate <= 0 {
                *error = "decoded audio frame has no channel layout".to_string();
                ffi::av_frame_unref(self.frame);
                return ReceiveResult::Error;
            }

            // Convert straight into the caller's Vec, reusing its capacity and
            // skipping the zero-fill that a fresh vec! would perform.
            let max_samples = (*self.frame).nb_samples as usize * channels as usize;
            buffer.samples.clear();
            buffer.samples.reserve(max_samples);
            let mut out_planes = [buffer.samples.as_mut_ptr() as *mut u8];
            let converted = ffi::swr_convert(
                self.swr,
                out_planes.as_mut_ptr(),
                (*self.frame).nb_samples,
                (*self.frame).extended_data as *const *const u8,
                (*self.frame).nb_samples,
            );
            if converted < 0 {
                *error = format!("swr_convert: {}", av_error_string(converted));
                ffi::av_frame_unref(self.frame);
                return ReceiveResult::Error;
            }
            buffer
                .samples
                .set_len(converted as usize * channels as usize);

            buffer.timestamp = timestamp;
            buffer.duration = (converted as i64 * kMicrosecondsPerSecond) / sample_rate as i64;
            buffer.sample_rate = sample_rate;
            buffer.channel_count = channels;

            if timestamp != kNoTimestamp {
                self.last_timestamp = timestamp;
                self.last_duration = buffer.duration;
            }
            self.sample_rate = sample_rate;
            self.channels = channels;

            ffi::av_frame_unref(self.frame);
            ReceiveResult::Frame
        }
    }

    fn flush(&mut self, error: &mut String) -> bool {
        if self.context.is_null() {
            return false;
        }
        let ret = unsafe { ffi::avcodec_send_packet(self.context, ptr::null()) };
        if ret < 0 && ret != ffi::AVERROR_EOF && ret != ffi::AVERROR_EAGAIN {
            *error = format!("avcodec_send_packet(flush): {}", av_error_string(ret));
            return false;
        }
        self.draining = true;
        true
    }

    fn reset(&mut self) {
        unsafe {
            if !self.context.is_null() {
                ffi::avcodec_flush_buffers(self.context);
            }
            if !self.swr.is_null() {
                ffi::swr_free(&mut self.swr);
                ffi::av_channel_layout_uninit(&mut self.swr_layout);
            }
        }
        self.draining = false;
        self.last_timestamp = kNoTimestamp;
        self.last_duration = 0;
    }

    fn draining(&self) -> bool {
        self.draining
    }
}

impl Drop for FfmpegAudioDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.frame.is_null() {
                ffi::av_frame_free(&mut self.frame);
            }
            if !self.packet.is_null() {
                ffi::av_packet_free(&mut self.packet);
            }
            if !self.swr.is_null() {
                ffi::swr_free(&mut self.swr);
            }
            if !self.context.is_null() {
                ffi::avcodec_free_context(&mut self.context);
            }
        }
    }
}
