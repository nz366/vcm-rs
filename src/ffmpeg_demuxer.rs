//! libavformat-backed `Demuxer`, one container for both streams.

use std::collections::VecDeque;
use std::ffi::CStr;
use std::io::{self, SeekFrom};
use std::os::raw::c_int;
use std::ptr;

use crate::decoder_buffer::DecoderBuffer;
use crate::demuxer::{
    AudioDecoderConfig, Demuxer, DemuxerStream, DemuxerStreamType, VideoCodec, VideoDecoderConfig,
};
use crate::ffi;
use crate::file_reader::FileReader;
use crate::logging::av_error_string;
use crate::timestamp::{kMicrosecondsPerSecond, kNoTimestamp, Timestamp};
use crate::video_frame::{color_space_from_av, ColorSpace};

pub(crate) struct FfmpegDemuxerStream {
    demuxer: *mut FfmpegDemuxer,
    stream_type: DemuxerStreamType,
    stream_index: i32,
    video_config: VideoDecoderConfig,
    audio_config: AudioDecoderConfig,
    queue: VecDeque<DecoderBuffer>,
    frame_duration: Timestamp,
}

impl FfmpegDemuxerStream {
    fn new(demuxer: *mut FfmpegDemuxer, stream_type: DemuxerStreamType, stream_index: i32) -> Self {
        Self {
            demuxer,
            stream_type,
            stream_index,
            video_config: VideoDecoderConfig::default(),
            audio_config: AudioDecoderConfig::default(),
            queue: VecDeque::new(),
            frame_duration: 0,
        }
    }

    /// Copies the current `AVPacket` into `out`, reusing `out.data`'s buffer.
    fn convert_packet_into(&self, out: &mut DecoderBuffer) {
        unsafe {
            let demuxer = &*self.demuxer;
            let packet = demuxer.packet;
            let stream = *(*demuxer.format).streams.add(self.stream_index as usize);
            let pts = if (*packet).pts != ffi::AV_NOPTS_VALUE {
                (*packet).pts
            } else {
                (*packet).dts
            };
            out.timestamp = if pts == ffi::AV_NOPTS_VALUE {
                kNoTimestamp
            } else {
                ffi::av_rescale_q(pts, (*stream).time_base, ffi::AV_TIME_BASE_Q)
            };
            out.duration = if (*packet).duration > 0 {
                ffi::av_rescale_q((*packet).duration, (*stream).time_base, ffi::AV_TIME_BASE_Q)
            } else {
                0
            };
            let data = std::slice::from_raw_parts((*packet).data, (*packet).size as usize);
            out.data.clear();
            out.data.extend_from_slice(data);
            out.is_key_frame = ((*packet).flags & ffi::AV_PKT_FLAG_KEY as i32) != 0;
            out.end_of_stream = false;
        }
    }

    fn convert_packet(&self) -> DecoderBuffer {
        let mut out = DecoderBuffer::new();
        self.convert_packet_into(&mut out);
        out
    }
}

impl DemuxerStream for FfmpegDemuxerStream {
    fn stream_type(&self) -> DemuxerStreamType {
        self.stream_type
    }

    fn video_decoder_config(&self) -> Option<&VideoDecoderConfig> {
        (self.stream_type == DemuxerStreamType::Video).then_some(&self.video_config)
    }

    fn audio_decoder_config(&self) -> Option<&AudioDecoderConfig> {
        (self.stream_type == DemuxerStreamType::Audio).then_some(&self.audio_config)
    }

    fn read(&mut self, buffer: &mut DecoderBuffer, error: &mut String) -> bool {
        if let Some(queued) = self.queue.pop_front() {
            *buffer = queued;
            return true;
        }
        loop {
            let read = unsafe { (*self.demuxer).read_packet(error) };
            if !read {
                return false;
            }
            let demuxer = unsafe { &mut *self.demuxer };
            let index = unsafe { (*demuxer.packet).stream_index };
            if index == self.stream_index {
                self.convert_packet_into(buffer);
                unsafe { ffi::av_packet_unref(demuxer.packet) };
                return true;
            }
            // The packet belongs to the sibling stream: queue it there so that
            // reader sees it when it pulls next.
            let other = demuxer.stream_for_index(index);
            unsafe {
                if !other.is_null() {
                    (*other).queue.push_back((*other).convert_packet());
                }
                ffi::av_packet_unref(demuxer.packet);
            }
        }
    }

    fn reset(&mut self) {
        self.queue.clear();
    }

    fn frame_duration(&self) -> Timestamp {
        self.frame_duration
    }
}

pub(crate) struct FfmpegDemuxer {
    format: *mut ffi::AVFormatContext,
    io: *mut ffi::AVIOContext,
    reader: Box<ReaderState>,
    packet: *mut ffi::AVPacket,
    video_index: i32,
    audio_index: i32,
    video_stream: Option<Box<FfmpegDemuxerStream>>,
    audio_stream: Option<Box<FfmpegDemuxerStream>>,
    duration: Timestamp,
    eof: bool,
}

struct ReaderState {
    reader: Box<dyn FileReader>,
}

unsafe extern "C" fn read_packet(
    opaque: *mut std::ffi::c_void,
    buf: *mut u8,
    size: c_int,
) -> c_int {
    if opaque.is_null() || buf.is_null() || size <= 0 {
        return -5;
    }
    let state = &mut *(opaque as *mut ReaderState);
    let target = std::slice::from_raw_parts_mut(buf, size as usize);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| state.reader.read(target))) {
        Ok(Ok(0)) => ffi::AVERROR_EOF,
        Ok(Ok(n)) => n.min(c_int::MAX as usize) as c_int,
        _ => -5,
    }
}

unsafe extern "C" fn seek_reader(opaque: *mut std::ffi::c_void, offset: i64, whence: c_int) -> i64 {
    if opaque.is_null() {
        return -5;
    }
    let state = &mut *(opaque as *mut ReaderState);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if whence & ffi::AVSEEK_SIZE as c_int != 0 {
            return state.reader.size().map(|n| n as i64);
        }
        let mode = whence & !((ffi::AVSEEK_FORCE as c_int) | (ffi::AVSEEK_SIZE as c_int));
        let from = match mode {
            0 => SeekFrom::Start(
                u64::try_from(offset).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?,
            ),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            _ => return Err(io::Error::from(io::ErrorKind::InvalidInput)),
        };
        state.reader.seek(from).map(|n| n as i64)
    }));
    match result {
        Ok(Ok(position)) => position,
        _ => -5,
    }
}

impl FfmpegDemuxer {
    pub fn create(
        reader: Box<dyn FileReader>,
        label: &str,
        error: &mut String,
    ) -> Option<Box<dyn Demuxer>> {
        let mut demuxer = Box::new(Self {
            format: ptr::null_mut(),
            io: ptr::null_mut(),
            reader: Box::new(ReaderState { reader }),
            packet: ptr::null_mut(),
            video_index: -1,
            audio_index: -1,
            video_stream: None,
            audio_stream: None,
            duration: 0,
            eof: false,
        });
        if !demuxer.initialize(label, error) {
            return None;
        }
        Some(demuxer)
    }

    fn initialize(&mut self, path: &str, error: &mut String) -> bool {
        unsafe {
            let buffer_size = 32 * 1024;
            let buffer = ffi::av_malloc(buffer_size) as *mut u8;
            if buffer.is_null() {
                *error = "failed to allocate FFmpeg IO buffer".to_string();
                return false;
            }
            self.io = ffi::avio_alloc_context(
                buffer,
                buffer_size as c_int,
                0,
                &mut *self.reader as *mut ReaderState as *mut _,
                Some(read_packet),
                None,
                Some(seek_reader),
            );
            if self.io.is_null() {
                ffi::av_free(buffer as *mut _);
                *error = "failed to create FFmpeg IO context".to_string();
                return false;
            }
            self.format = ffi::avformat_alloc_context();
            if self.format.is_null() {
                *error = "failed to create FFmpeg format context".to_string();
                return false;
            }
            (*self.format).pb = self.io;
            let mut ret = ffi::avformat_open_input(
                &mut self.format,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if ret < 0 {
                *error = format!("avformat_open_input({path}): {}", av_error_string(ret));
                return false;
            }
            ret = ffi::avformat_find_stream_info(self.format, ptr::null_mut());
            if ret < 0 {
                *error = format!("avformat_find_stream_info: {}", av_error_string(ret));
                return false;
            }

            self.video_index = ffi::av_find_best_stream(
                self.format,
                ffi::AVMEDIA_TYPE_VIDEO,
                -1,
                -1,
                ptr::null_mut(),
                0,
            );
            self.audio_index = ffi::av_find_best_stream(
                self.format,
                ffi::AVMEDIA_TYPE_AUDIO,
                -1,
                -1,
                ptr::null_mut(),
                0,
            );
            if self.video_index < 0 && self.audio_index < 0 {
                *error = format!("no audio or video stream in {path}");
                return false;
            }

            let self_ptr = self as *mut FfmpegDemuxer;

            if self.video_index >= 0 {
                let mut stream = Box::new(FfmpegDemuxerStream::new(
                    self_ptr,
                    DemuxerStreamType::Video,
                    self.video_index,
                ));
                let av_stream = *(*self.format).streams.add(self.video_index as usize);
                let params = (*av_stream).codecpar;
                let config = &mut stream.video_config;
                config.codec_id = (*params).codec_id as i32;
                config.codec = codec_from_av((*params).codec_id);
                config.codec_name = codec_name((*params).codec_id);
                config.coded_width = (*params).width;
                config.coded_height = (*params).height;
                if !(*params).extradata.is_null() && (*params).extradata_size > 0 {
                    config.extradata = std::slice::from_raw_parts(
                        (*params).extradata,
                        (*params).extradata_size as usize,
                    )
                    .to_vec();
                }
                config.color_space = color_space_from_av((*params).color_space);
                config.full_range = (*params).color_range == ffi::AVCOL_RANGE_JPEG;
                let descriptor = ffi::av_pix_fmt_desc_get((*params).format as ffi::AVPixelFormat);
                if !descriptor.is_null() && (*descriptor).nb_components > 0 {
                    config.bit_depth = (*descriptor).comp[0].depth;
                }
                let frame_rate = ffi::av_guess_frame_rate(self.format, av_stream, ptr::null_mut());
                if frame_rate.num > 0 && frame_rate.den > 0 {
                    config.frame_rate = frame_rate.num as f64 / frame_rate.den as f64;
                    stream.frame_duration =
                        (kMicrosecondsPerSecond as f64 / config.frame_rate) as Timestamp;
                }
                self.video_stream = Some(stream);
            }

            if self.audio_index >= 0 {
                let mut stream = Box::new(FfmpegDemuxerStream::new(
                    self_ptr,
                    DemuxerStreamType::Audio,
                    self.audio_index,
                ));
                let av_stream = *(*self.format).streams.add(self.audio_index as usize);
                let params = (*av_stream).codecpar;
                let config = &mut stream.audio_config;
                config.codec_id = (*params).codec_id as i32;
                config.codec_name = codec_name((*params).codec_id);
                config.sample_rate = (*params).sample_rate;
                let layout = (*params).ch_layout;
                config.channels = layout.nb_channels;
                if layout.order == ffi::AV_CHANNEL_ORDER_NATIVE {
                    config.channel_layout = layout.u.mask;
                }
                config.bit_rate = (*params).bit_rate as i32;
                if !(*params).extradata.is_null() && (*params).extradata_size > 0 {
                    config.extradata = std::slice::from_raw_parts(
                        (*params).extradata,
                        (*params).extradata_size as usize,
                    )
                    .to_vec();
                }
                if config.channels <= 0 {
                    config.channels = 2;
                }
                if config.sample_rate <= 0 {
                    *error = "audio stream has no sample rate".to_string();
                    return false;
                }
                self.audio_stream = Some(stream);
            }

            if (*self.format).duration > 0 {
                self.duration = (*self.format).duration;
            } else {
                for index in 0..(*self.format).nb_streams {
                    let stream = *(*self.format).streams.add(index as usize);
                    if (*stream).duration > 0 {
                        let scaled = ffi::av_rescale_q(
                            (*stream).duration,
                            (*stream).time_base,
                            ffi::AV_TIME_BASE_Q,
                        );
                        self.duration = self.duration.max(scaled);
                    }
                }
            }

            self.packet = ffi::av_packet_alloc();
            if self.packet.is_null() {
                *error = "av_packet_alloc failed".to_string();
                return false;
            }
            true
        }
    }

    fn read_packet(&mut self, error: &mut String) -> bool {
        if self.format.is_null() || self.eof {
            return false;
        }
        loop {
            let ret = unsafe { ffi::av_read_frame(self.format, self.packet) };
            if ret == ffi::AVERROR_EOF {
                self.eof = true;
                return false;
            }
            if ret < 0 {
                self.eof = true;
                *error = format!("av_read_frame: {}", av_error_string(ret));
                return false;
            }
            let index = unsafe { (*self.packet).stream_index };
            if index == self.video_index || index == self.audio_index {
                return true;
            }
            unsafe { ffi::av_packet_unref(self.packet) };
        }
    }

    fn stream_for_index(&self, stream_index: i32) -> *mut FfmpegDemuxerStream {
        if stream_index == self.video_index {
            self.video_stream
                .as_ref()
                .map_or(ptr::null_mut(), |stream| &**stream as *const _ as *mut _)
        } else if stream_index == self.audio_index {
            self.audio_stream
                .as_ref()
                .map_or(ptr::null_mut(), |stream| &**stream as *const _ as *mut _)
        } else {
            ptr::null_mut()
        }
    }
}

impl Demuxer for FfmpegDemuxer {
    fn duration(&self) -> Timestamp {
        self.duration
    }

    fn seek(&mut self, timestamp: Timestamp, error: &mut String) -> bool {
        if self.format.is_null() {
            return false;
        }
        let ret = unsafe {
            ffi::av_seek_frame(
                self.format,
                -1,
                timestamp.max(0),
                ffi::AVSEEK_FLAG_BACKWARD as c_int,
            )
        };
        if ret < 0 {
            *error = format!("av_seek_frame({timestamp}): {}", av_error_string(ret));
            return false;
        }
        unsafe { ffi::avformat_flush(self.format) };
        self.eof = false;
        if let Some(stream) = self.video_stream.as_mut() {
            stream.reset();
        }
        if let Some(stream) = self.audio_stream.as_mut() {
            stream.reset();
        }
        true
    }

    fn video_stream(&mut self) -> Option<*mut dyn DemuxerStream> {
        self.video_stream
            .as_mut()
            .map(|stream| &mut **stream as *mut FfmpegDemuxerStream as *mut dyn DemuxerStream)
    }

    fn audio_stream(&mut self) -> Option<*mut dyn DemuxerStream> {
        self.audio_stream
            .as_mut()
            .map(|stream| &mut **stream as *mut FfmpegDemuxerStream as *mut dyn DemuxerStream)
    }
}

impl Drop for FfmpegDemuxer {
    fn drop(&mut self) {
        unsafe {
            if !self.packet.is_null() {
                ffi::av_packet_free(&mut self.packet);
            }
            if !self.format.is_null() {
                ffi::avformat_close_input(&mut self.format);
            }
            if !self.io.is_null() {
                ffi::avio_context_free(&mut self.io);
            }
        }
    }
}

fn codec_name(codec_id: ffi::AVCodecID) -> String {
    unsafe {
        let name = ffi::avcodec_get_name(codec_id);
        if name.is_null() {
            String::new()
        } else {
            CStr::from_ptr(name).to_string_lossy().into_owned()
        }
    }
}

fn codec_from_av(codec_id: ffi::AVCodecID) -> VideoCodec {
    match codec_id {
        ffi::AV_CODEC_ID_H264 => VideoCodec::H264,
        ffi::AV_CODEC_ID_HEVC => VideoCodec::H265,
        ffi::AV_CODEC_ID_VP8 => VideoCodec::Vp8,
        ffi::AV_CODEC_ID_VP9 => VideoCodec::Vp9,
        ffi::AV_CODEC_ID_AV1 => VideoCodec::Av1,
        ffi::AV_CODEC_ID_MPEG2VIDEO => VideoCodec::Mpeg2,
        ffi::AV_CODEC_ID_MPEG4 => VideoCodec::Mpeg4,
        ffi::AV_CODEC_ID_THEORA => VideoCodec::Theora,
        _ => VideoCodec::Unknown,
    }
}

#[allow(dead_code)]
fn _assert_color_space(_: ColorSpace) {}
