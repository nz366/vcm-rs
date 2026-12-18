//! `VCMRenderer`: the `media::Renderer` shape (Initialize, StartPlayingFrom,
//! Start/Stop, SetVolume) plus the pull loop that replaces Chromium's message
//! loop. `advance()` moves playback forward by one frame.

use std::time::{Duration, Instant};

fn null_stream() -> *mut dyn DemuxerStream {
    // A fat pointer is (data, vtable); both words zero is the null sentinel.
    // It is only ever compared with `is_null()`, never dereferenced.
    unsafe { std::mem::transmute::<[usize; 2], *mut dyn DemuxerStream>([0, 0]) }
}

use crate::audio_buffer::AudioBuffer;
use crate::audio_decoder::{create_audio_decoder, AudioDecoder};
use crate::audio_renderer_sink::{AudioParameters, AudioRendererSink};
use crate::decoder_buffer::DecoderBuffer;
use crate::decoder_result::ReceiveResult;
use crate::demuxer::{
    create_demuxer_from_reader, AudioDecoderConfig, Demuxer, DemuxerStream, DemuxerStreamType,
    VideoDecoderConfig,
};
use crate::file_reader::{DefaultFileReader, FileReader};
use crate::perf::{
    CollectingPerfRecorder, NoopPerfRecorder, PerfMetrics, PerfRecorder, PerfStage,
    ResourceSnapshot, ResourceUsage,
};
use crate::timestamp::{kNoTimestamp, Timestamp};
use crate::video_decoder::{create_video_decoder, VideoDecoder};
use crate::video_frame::VideoFrame;
use crate::video_renderer_sink::VideoRendererSink;

// A video frame this far behind the audio clock is dropped instead of shown.
const kMaxVideoLag: Timestamp = 100_000; // 100 ms
                                         // Frames are presented slightly early so they are on screen when due.
const kFrameTolerance: Timestamp = 2_000; // 2 ms
                                          // Longest single sleep; audio must keep being pumped while video waits.
const kMaxSleep: Timestamp = 5_000;

fn now_microseconds() -> i64 {
    // `steady_clock` is monotonic; Rust's closest portable equivalent for the
    // duration arithmetic below is an `Instant` anchored once at first use.
    static ANCHOR: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let anchor = *ANCHOR.get_or_init(Instant::now);
    anchor.elapsed().as_micros() as i64
}

fn sleep_microseconds(microseconds: Timestamp) {
    if microseconds > 0 {
        std::thread::sleep(Duration::from_micros(microseconds as u64));
    }
}

#[derive(Clone, Debug)]
pub struct VCMRendererOptions {
    pub start_timestamp: Timestamp,
    pub drop_late_frames: bool,
    /// Playback rate. Video pacing follows it; audio pitch is not corrected.
    pub rate: f64,
    pub enable_audio: bool,
    /// How much decoded audio to keep queued, in seconds of playback.
    pub audio_buffer_seconds: f64,
    /// Collect per-stage timing and resource performance metrics. Disabled by
    /// default so the playback hot path reads no clocks for metrics.
    pub collect_perf: bool,
}

impl Default for VCMRendererOptions {
    fn default() -> Self {
        Self {
            start_timestamp: 0,
            drop_late_frames: true,
            rate: 1.0,
            enable_audio: true,
            audio_buffer_seconds: 0.20,
            collect_perf: false,
        }
    }
}

pub struct VCMRenderer {
    options: VCMRendererOptions,
    demuxer: Option<Box<dyn Demuxer>>,
    video_stream: *mut dyn DemuxerStream,
    audio_stream: *mut dyn DemuxerStream,
    video_decoder: Option<Box<dyn VideoDecoder>>,
    audio_decoder: Option<Box<dyn AudioDecoder>>,
    video_sink: Option<Box<dyn VideoRendererSink>>,
    audio_sink: Option<Box<dyn AudioRendererSink>>,

    playing: bool,
    eof: bool,
    video_eof_input: bool,
    video_eof: bool,
    audio_eof_input: bool,
    audio_eof: bool,

    drop_until: Timestamp,
    audio_drop_until: Timestamp,

    has_pending_frame: bool,
    has_frame_ever: bool,
    pending_frame: VideoFrame,
    video_decoder_buffer: DecoderBuffer,
    audio_decoder_buffer: DecoderBuffer,
    audio_buffer: AudioBuffer,
    last_presented_ts: Timestamp,

    video_clock_start_ts: Timestamp,
    video_clock_origin_us: i64,

    rendered_frames: i32,
    dropped_frames: i32,
    skipped_frames: i32,
    decoded_frames: i32,
    decoded_audio_frames: i32,
    av_drift: Timestamp,

    video_packets: u64,
    video_bytes: u64,
    audio_packets: u64,
    audio_bytes: u64,

    perf: Box<dyn PerfRecorder>,
    perf_baseline: PerfCounterBaseline,
    playback_origin: Option<Instant>,
    resource_origin: Option<ResourceSnapshot>,
    last_render_instant: Option<Instant>,
}

#[derive(Clone, Copy, Default)]
struct PerfCounterBaseline {
    rendered_frames: i32,
    decoded_frames: i32,
    dropped_frames: i32,
    skipped_frames: i32,
    decoded_audio_frames: i32,
    audio_underruns: i64,
}

impl Default for VCMRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl VCMRenderer {
    pub fn new() -> Self {
        Self {
            options: VCMRendererOptions::default(),
            demuxer: None,
            video_stream: null_stream(),
            audio_stream: null_stream(),
            video_decoder: None,
            audio_decoder: None,
            video_sink: None,
            audio_sink: None,
            playing: true,
            eof: false,
            video_eof_input: false,
            video_eof: false,
            audio_eof_input: false,
            audio_eof: false,
            drop_until: kNoTimestamp,
            audio_drop_until: kNoTimestamp,
            has_pending_frame: false,
            has_frame_ever: false,
            pending_frame: VideoFrame::new(),
            video_decoder_buffer: DecoderBuffer::new(),
            audio_decoder_buffer: DecoderBuffer::new(),
            audio_buffer: AudioBuffer::new(),
            last_presented_ts: 0,
            video_clock_start_ts: 0,
            video_clock_origin_us: 0,
            rendered_frames: 0,
            dropped_frames: 0,
            skipped_frames: 0,
            decoded_frames: 0,
            decoded_audio_frames: 0,
            av_drift: 0,
            video_packets: 0,
            video_bytes: 0,
            audio_packets: 0,
            audio_bytes: 0,
            perf: Box::new(NoopPerfRecorder::new()),
            perf_baseline: PerfCounterBaseline::default(),
            playback_origin: None,
            resource_origin: None,
            last_render_instant: None,
        }
    }

    /// `media::Renderer::Initialize()`: opens the container, creates both
    /// decoders and initializes whatever sinks are supplied.
    pub fn initialize(
        &mut self,
        path: &str,
        video_sink: Option<Box<dyn VideoRendererSink>>,
        audio_sink: Option<Box<dyn AudioRendererSink>>,
        options: &VCMRendererOptions,
        error: &mut String,
    ) -> bool {
        let reader = match DefaultFileReader::open(path) {
            Ok(reader) => reader,
            Err(e) => {
                *error = format!("open media file {path}: {e}");
                return false;
            }
        };
        self.initialize_with_reader(
            path,
            Box::new(reader),
            video_sink,
            audio_sink,
            options,
            error,
        )
    }

    /// Initializes playback from a caller supplied seekable reader.
    pub fn initialize_with_reader(
        &mut self,
        label: &str,
        reader: Box<dyn FileReader>,
        video_sink: Option<Box<dyn VideoRendererSink>>,
        audio_sink: Option<Box<dyn AudioRendererSink>>,
        options: &VCMRendererOptions,
        error: &mut String,
    ) -> bool {
        self.options = options.clone();
        self.perf = if self.options.collect_perf {
            Box::new(CollectingPerfRecorder::new())
        } else {
            Box::new(NoopPerfRecorder::new())
        };
        let init_timer = self.perf.start_timer();
        self.video_packets = 0;
        self.video_bytes = 0;
        self.audio_packets = 0;
        self.audio_bytes = 0;
        if self.options.rate <= 0.0 {
            self.options.rate = 1.0;
        }
        self.last_presented_ts = self.options.start_timestamp;

        let mut message = String::new();
        let mut demuxer = match create_demuxer_from_reader(reader, label, &mut message) {
            Some(demuxer) => demuxer,
            None => {
                *error = message;
                return false;
            }
        };
        self.video_stream = demuxer.video_stream().unwrap_or_else(null_stream);
        self.audio_stream = demuxer.audio_stream().unwrap_or_else(null_stream);
        self.demuxer = Some(demuxer);

        if !self.initialize_video(video_sink, error) {
            return false;
        }
        if !self.initialize_audio(audio_sink, error) {
            return false;
        }

        if self.video_decoder.is_none() && self.audio_decoder.is_none() {
            *error = format!("no playable audio or video stream in {label}");
            return false;
        }

        self.reset_video_clock(self.options.start_timestamp);
        if let Some(sink) = self.audio_sink.as_mut() {
            sink.set_base_timestamp(self.options.start_timestamp);
        }
        if self.options.start_timestamp > 0
            && !self.start_playing_from(self.options.start_timestamp, error)
        {
            return false;
        }
        self.perf.set_init_time(init_timer.elapsed());
        true
    }

    fn initialize_video(
        &mut self,
        sink: Option<Box<dyn VideoRendererSink>>,
        error: &mut String,
    ) -> bool {
        self.video_sink = sink;
        if self.video_stream.is_null() {
            self.video_sink = None;
            return true;
        }
        let config =
            unsafe { (*self.video_stream).video_decoder_config().cloned() }.unwrap_or_default();
        let mut message = String::new();
        match create_video_decoder(&config, &mut message) {
            Some(decoder) => self.video_decoder = Some(decoder),
            None => {
                *error = message;
                return false;
            }
        }
        if let Some(sink) = self.video_sink.as_mut() {
            if !sink.initialize(config.coded_width, config.coded_height, &mut message) {
                *error = message;
                return false;
            }
        }
        true
    }

    fn initialize_audio(
        &mut self,
        sink: Option<Box<dyn AudioRendererSink>>,
        error: &mut String,
    ) -> bool {
        self.audio_sink = sink;
        if self.audio_stream.is_null() || !self.options.enable_audio || self.audio_sink.is_none() {
            self.audio_sink = None;
            return true;
        }
        let config =
            unsafe { (*self.audio_stream).audio_decoder_config().cloned() }.unwrap_or_default();
        let mut message = String::new();
        match create_audio_decoder(&config, &mut message) {
            Some(decoder) => self.audio_decoder = Some(decoder),
            None => {
                *error = message;
                return false;
            }
        }
        let params = AudioParameters {
            sample_rate: config.sample_rate,
            channel_count: config.channels,
        };
        if let Some(sink) = self.audio_sink.as_mut() {
            if !sink.initialize(&params, &mut message) {
                *error = message;
                return false;
            }
        }
        true
    }

    fn sleep_paced(&mut self, microseconds: Timestamp) {
        if microseconds > 0 {
            let perf = &mut *self.perf;
            perf.measure(PerfStage::PacingWait, &mut || {
                sleep_microseconds(microseconds);
            });
        }
    }

    fn next_video_frame(&mut self, frame: &mut VideoFrame, error: &mut String) -> bool {
        let mut buffer = std::mem::take(&mut self.video_decoder_buffer);
        let ok = self.next_video_frame_inner(frame, &mut buffer, error);
        self.video_decoder_buffer = buffer;
        ok
    }

    fn next_video_frame_inner(
        &mut self,
        frame: &mut VideoFrame,
        buffer: &mut DecoderBuffer,
        error: &mut String,
    ) -> bool {
        if self.video_decoder.is_none() {
            return false;
        }
        let mut decode_elapsed = Duration::ZERO;
        loop {
            let mut decoded = VideoFrame::new();
            let mut message = String::new();
            let mut result = ReceiveResult::NeedInput;
            {
                let perf = &mut *self.perf;
                let decoder = self.video_decoder.as_mut().unwrap();
                perf.measure_accumulate(&mut decode_elapsed, &mut || {
                    result = decoder.receive_frame(&mut decoded, &mut message);
                });
            }
            match result {
                ReceiveResult::Frame => {
                    self.decoded_frames += 1;
                    self.perf
                        .record_accumulated(PerfStage::VideoDecode, decode_elapsed);
                    *frame = decoded;
                    return true;
                }
                ReceiveResult::Eof => {
                    self.video_eof = true;
                    return false;
                }
                ReceiveResult::Error => {
                    *error = message;
                    return false;
                }
                ReceiveResult::NeedInput => {}
            }
            if self.video_eof_input {
                self.video_eof = true;
                return false;
            }
            let mut read = false;
            {
                let perf = &mut *self.perf;
                let stream = self.video_stream;
                let buffer_ref = &mut *buffer;
                let message_ref = &mut message;
                perf.measure(PerfStage::VideoDemux, &mut || {
                    read = unsafe { (*stream).read(buffer_ref, message_ref) };
                });
            }
            if read {
                self.video_packets += 1;
                self.video_bytes += buffer.size() as u64;
                let mut ok = false;
                {
                    let perf = &mut *self.perf;
                    let decoder = self.video_decoder.as_mut().unwrap();
                    let buffer_ref: &DecoderBuffer = buffer;
                    perf.measure_accumulate(&mut decode_elapsed, &mut || {
                        ok = decoder.decode(buffer_ref, error);
                    });
                }
                if !ok {
                    return false;
                }
            } else if !message.is_empty() {
                *error = message;
                return false;
            } else {
                self.video_eof_input = true;
                let mut ok = false;
                {
                    let perf = &mut *self.perf;
                    let decoder = self.video_decoder.as_mut().unwrap();
                    perf.measure_accumulate(&mut decode_elapsed, &mut || {
                        ok = decoder.flush(error);
                    });
                }
                if !ok {
                    return false;
                }
            }
        }
    }

    fn pump_audio(&mut self, error: &mut String) -> bool {
        let mut chunk = std::mem::take(&mut self.audio_decoder_buffer);
        let mut buffer = std::mem::take(&mut self.audio_buffer);
        let ok = self.pump_audio_inner(&mut chunk, &mut buffer, error);
        self.audio_decoder_buffer = chunk;
        self.audio_buffer = buffer;
        ok
    }

    fn pump_audio_inner(
        &mut self,
        chunk: &mut DecoderBuffer,
        buffer: &mut AudioBuffer,
        error: &mut String,
    ) -> bool {
        if self.audio_decoder.is_none() || self.audio_sink.is_none() || self.audio_eof {
            return true;
        }
        let rate = self.audio_sink.as_ref().unwrap().sample_rate();
        let target_frames = ((self.options.audio_buffer_seconds * rate as f64) as i32).max(1024);
        let mut decode_elapsed = Duration::ZERO;

        while self.audio_sink.as_ref().unwrap().buffered_frames() < target_frames {
            let mut message = String::new();
            let mut result = ReceiveResult::NeedInput;
            {
                let perf = &mut *self.perf;
                let decoder = self.audio_decoder.as_mut().unwrap();
                let buffer_ref = &mut *buffer;
                perf.measure_accumulate(&mut decode_elapsed, &mut || {
                    result = decoder.receive_frame(buffer_ref, &mut message);
                });
            }
            match result {
                ReceiveResult::Frame => {
                    self.perf
                        .record_accumulated(PerfStage::AudioDecode, decode_elapsed);
                    decode_elapsed = Duration::ZERO;
                    if self.audio_drop_until != kNoTimestamp
                        && buffer.timestamp != kNoTimestamp
                        && buffer.timestamp < self.audio_drop_until
                    {
                        // Seek leftover: drop it, keep feeding.
                    } else {
                        self.audio_drop_until = kNoTimestamp;
                        self.decoded_audio_frames += 1;
                        let mut written = false;
                        {
                            let perf = &mut *self.perf;
                            let sink = self.audio_sink.as_mut().unwrap();
                            let buffer_ref = &*buffer;
                            perf.measure(PerfStage::AudioWrite, &mut || {
                                written = sink.write(buffer_ref, &mut message);
                            });
                        }
                        if !written {
                            if !message.is_empty() {
                                *error = message;
                                return false;
                            }
                            return true; // ring full: the sink is the throttle
                        }
                    }
                }
                ReceiveResult::Eof => {
                    self.audio_eof = true;
                    return true;
                }
                ReceiveResult::Error => {
                    *error = message;
                    return false;
                }
                ReceiveResult::NeedInput => {}
            }

            if self.audio_eof_input {
                self.audio_eof = true;
                return true;
            }
            let mut read = false;
            {
                let perf = &mut *self.perf;
                let stream = self.audio_stream;
                let chunk_ref = &mut *chunk;
                let message_ref = &mut message;
                perf.measure(PerfStage::AudioDemux, &mut || {
                    read = unsafe { (*stream).read(chunk_ref, message_ref) };
                });
            }
            if read {
                self.audio_packets += 1;
                self.audio_bytes += chunk.size() as u64;
                let mut ok = false;
                {
                    let perf = &mut *self.perf;
                    let decoder = self.audio_decoder.as_mut().unwrap();
                    let chunk_ref: &DecoderBuffer = chunk;
                    perf.measure_accumulate(&mut decode_elapsed, &mut || {
                        ok = decoder.decode(chunk_ref, error);
                    });
                }
                if !ok {
                    return false;
                }
            } else if !message.is_empty() {
                *error = message;
                return false;
            } else {
                self.audio_eof_input = true;
                let mut ok = false;
                {
                    let perf = &mut *self.perf;
                    let decoder = self.audio_decoder.as_mut().unwrap();
                    perf.measure_accumulate(&mut decode_elapsed, &mut || {
                        ok = decoder.flush(error);
                    });
                }
                if !ok {
                    return false;
                }
            }
        }
        true
    }

    fn render_video(&mut self, frame: &VideoFrame, error: &mut String) -> bool {
        if self.drop_until != kNoTimestamp
            && frame.timestamp() != kNoTimestamp
            && frame.timestamp() >= self.drop_until
        {
            self.drop_until = kNoTimestamp;
        }
        if let Some(sink) = self.video_sink.as_mut() {
            let mut ok = false;
            {
                let perf = &mut *self.perf;
                perf.measure(PerfStage::VideoRender, &mut || {
                    ok = sink.render(frame, error);
                });
            }
            if !ok {
                return false;
            }
        }
        self.perf
            .record_frame_interval(&mut self.last_render_instant);
        self.last_presented_ts = frame.timestamp();
        if let Some(sink) = self.audio_sink.as_ref() {
            self.av_drift = sink.current_media_time() - frame.timestamp();
            self.perf.record_av_drift(self.av_drift);
        }
        self.rendered_frames += 1;
        true
    }

    /// Pull loop: decode and present exactly one video frame. Returns false at
    /// end of stream (empty error) or on failure (error filled in).
    pub fn advance(&mut self, error: &mut String) -> bool {
        error.clear();
        let timer = self.perf.start_timer();
        if self.playback_origin.is_none() {
            self.playback_origin = Some(Instant::now());
            if self.perf.is_enabled() {
                self.resource_origin = Some(ResourceSnapshot::capture());
            }
        }
        let ok = self.advance_inner(error);
        self.perf.record_elapsed(PerfStage::Advance, &timer);
        ok
    }

    fn advance_inner(&mut self, error: &mut String) -> bool {
        if !self.has_video() {
            if self.audio_sink.is_none() {
                self.eof = true;
                return false;
            }
            if !self.playing {
                sleep_microseconds(5000);
                return true;
            }
            if !self.pump_audio(error) {
                return false;
            }
            if self.audio_eof && self.audio_sink.as_ref().unwrap().buffered_frames() == 0 {
                self.eof = true;
                return false;
            }
            self.sleep_paced(5000);
            return true;
        }

        loop {
            if !self.has_pending_frame {
                let mut frame = VideoFrame::new();
                if !self.next_video_frame(&mut frame, error) {
                    if !error.is_empty() {
                        return false;
                    }
                    self.eof = true;
                    return false;
                }
                if self.drop_until != kNoTimestamp
                    && frame.timestamp() != kNoTimestamp
                    && frame.timestamp() < self.drop_until
                {
                    self.skipped_frames += 1;
                    continue;
                }
                self.pending_frame = frame;
                self.has_pending_frame = true;
            }

            let timestamp = if self.pending_frame.timestamp() != kNoTimestamp {
                self.pending_frame.timestamp()
            } else {
                self.last_presented_ts
            };

            if !self.playing {
                sleep_microseconds(5000);
                return true;
            }

            let use_audio_clock = self.audio_sink.is_some()
                && (self.options.rate - 1.0).abs() < 1e-9;
            if use_audio_clock {
                if !self.audio_sink.as_ref().unwrap().playing() {
                    let stalled_since = Instant::now();
                    while !self.audio_sink.as_ref().unwrap().playing() {
                        if !self.pump_audio(error) {
                            return false;
                        }
                        if !self.playing {
                            return true;
                        }
                        if self.audio_eof
                            && self.audio_sink.as_ref().unwrap().buffered_frames() == 0
                        {
                            break;
                        }
                        if stalled_since.elapsed().as_secs_f64() > 1.0 {
                            *error = format!(
                                "audio device did not start (buffered {} frames)",
                                self.audio_sink.as_ref().unwrap().buffered_frames()
                            );
                            return false;
                        }
                        self.sleep_paced(2000);
                    }
                }
                let mut now = self.audio_sink.as_ref().unwrap().current_media_time();
                let mut last_now = now;
                let mut last_progress = Instant::now();
                while now + kFrameTolerance < timestamp {
                    if !self.pump_audio(error) {
                        return false;
                    }
                    if !self.playing {
                        return true;
                    }
                    let wait = timestamp - now;
                    self.sleep_paced(wait.min(kMaxSleep));
                    now = self.audio_sink.as_ref().unwrap().current_media_time();
                    if now != last_now {
                        last_now = now;
                        last_progress = Instant::now();
                    } else if last_progress.elapsed().as_secs_f64() > 1.0 {
                        *error = "audio clock stalled".to_string();
                        return false;
                    }
                }
                if self.options.drop_late_frames && now > timestamp + kMaxVideoLag {
                    self.dropped_frames += 1;
                    self.has_pending_frame = false;
                    continue;
                }
            } else {
                if !self.has_frame_ever {
                    self.reset_video_clock(timestamp);
                }
                let due = self.video_clock_origin_us as i128
                    + ((timestamp - self.video_clock_start_ts) as f64 / self.options.rate) as i128;
                let now = now_microseconds() as i128;
                if self.options.drop_late_frames
                    && self.has_frame_ever
                    && now > due + kMaxVideoLag as i128
                {
                    self.dropped_frames += 1;
                    self.has_pending_frame = false;
                    continue;
                }
                if now < due {
                    self.sleep_paced((due - now) as Timestamp);
                }
            }

            let frame = std::mem::take(&mut self.pending_frame);
            if !self.render_video(&frame, error) {
                return false;
            }
            self.has_frame_ever = true;
            self.has_pending_frame = false;
            return true;
        }
    }

    /// Calls `advance()` until the stream ends, `stop_after_seconds` elapses
    /// (< 0 means no limit), or an error occurs.
    pub fn run(&mut self, stop_after_seconds: f64, error: &mut String) -> bool {
        let started = Instant::now();
        loop {
            let mut message = String::new();
            if !self.advance(&mut message) {
                if !message.is_empty() {
                    *error = message;
                    return false;
                }
                return true;
            }
            if stop_after_seconds >= 0.0 && started.elapsed().as_secs_f64() >= stop_after_seconds {
                return true;
            }
        }
    }

    /// Decode and present one frame without pacing (single step forward).
    pub fn step_frame(&mut self, error: &mut String) -> bool {
        if !self.has_video() {
            *error = "no video stream".to_string();
            return false;
        }
        let timer = self.perf.start_timer();
        if self.playback_origin.is_none() {
            self.playback_origin = Some(Instant::now());
            if self.perf.is_enabled() {
                self.resource_origin = Some(ResourceSnapshot::capture());
            }
        }
        let resume_audio = self.audio_sink.is_some() && self.playing;
        if let Some(sink) = self.audio_sink.as_mut() {
            sink.stop();
        }
        let result = self.step_frame_inner(error);
        self.finish_step(resume_audio);
        self.perf.record_elapsed(PerfStage::Advance, &timer);
        result
    }

    fn step_frame_inner(&mut self, error: &mut String) -> bool {
        loop {
            let mut frame = VideoFrame::new();
            if !self.next_video_frame(&mut frame, error) {
                if !error.is_empty() {
                    return false;
                }
                self.eof = true;
                return false;
            }
            if self.drop_until != kNoTimestamp
                && frame.timestamp() != kNoTimestamp
                && frame.timestamp() < self.drop_until
            {
                self.skipped_frames += 1;
                continue;
            }
            if !self.render_video(&frame, error) {
                return false;
            }
            self.has_frame_ever = true;
            return true;
        }
    }

    fn finish_step(&mut self, resume_audio: bool) {
        if resume_audio {
            if let Some(sink) = self.audio_sink.as_mut() {
                sink.set_base_timestamp(self.last_presented_ts);
                sink.flush();
                sink.start();
            }
        }
    }

    /// Step back one frame: seek to the preceding keyframe, decode forward, and
    /// present the last frame before the current one.
    pub fn step_frame_backward(&mut self, error: &mut String) -> bool {
        if !self.has_video() {
            *error = "no video stream".to_string();
            return false;
        }
        if !self.has_frame_ever || self.last_presented_ts <= 0 {
            *error = "already at the start".to_string();
            return false;
        }
        let current = self.last_presented_ts;
        let mut step = unsafe { (*self.video_stream).frame_duration() };
        if step <= 0 {
            step = 40_000;
        }
        let target = if current > step { current - step } else { 0 };

        let resume_audio = self.audio_sink.is_some() && self.playing;
        if let Some(sink) = self.audio_sink.as_mut() {
            sink.stop();
        }

        if !self.start_playing_from(target, error) {
            self.finish_step(resume_audio);
            return false;
        }

        let mut candidate = VideoFrame::new();
        let mut have_candidate = false;
        loop {
            let mut frame = VideoFrame::new();
            if !self.next_video_frame(&mut frame, error) {
                if !error.is_empty() {
                    self.finish_step(resume_audio);
                    return false;
                }
                break;
            }
            let timestamp = if frame.timestamp() != kNoTimestamp {
                frame.timestamp()
            } else {
                self.last_presented_ts
            };
            if timestamp >= current {
                break;
            }
            candidate = frame;
            have_candidate = true;
        }

        if !have_candidate {
            *error = "no earlier frame".to_string();
            self.finish_step(resume_audio);
            return false;
        }
        let result = self.render_video(&candidate, error);
        if result {
            self.has_frame_ever = true;
        }
        self.finish_step(resume_audio);
        result
    }

    /// `media::Renderer::StartPlayingFrom()`: seeks both streams and re-anchors
    /// the clocks. Does not change the play/pause state.
    pub fn start_playing_from(&mut self, target: Timestamp, error: &mut String) -> bool {
        let mut target = target.max(0);
        if self.duration() > 0 && target > self.duration() {
            target = self.duration();
        }

        let mut seek_ok = false;
        {
            let perf = &mut *self.perf;
            let demuxer = &mut self.demuxer;
            perf.measure(PerfStage::Seek, &mut || {
                seek_ok = demuxer
                    .as_mut()
                    .is_some_and(|demuxer| demuxer.seek(target, error));
            });
        }
        if !seek_ok {
            return false;
        }

        if !self.video_stream.is_null() {
            unsafe { (*self.video_stream).reset() };
            if let Some(decoder) = self.video_decoder.as_mut() {
                decoder.reset();
            }
            self.video_eof_input = false;
            self.video_eof = false;
            self.drop_until = target;
            self.has_pending_frame = false;
        }
        if let (Some(decoder), Some(sink)) = (self.audio_decoder.as_mut(), self.audio_sink.as_mut())
        {
            if !self.audio_stream.is_null() {
                unsafe { (*self.audio_stream).reset() };
            }
            decoder.reset();
            self.audio_eof_input = false;
            self.audio_eof = false;
            sink.flush();
            sink.set_base_timestamp(target);
            self.audio_drop_until = target;
        }

        self.last_presented_ts = target;
        self.eof = false;
        self.has_frame_ever = false;
        self.av_drift = 0;
        self.last_render_instant = None;
        self.reset_video_clock(target);
        if let Some(sink) = self.audio_sink.as_mut() {
            sink.set_base_timestamp(target);
        }
        true
    }

    /// Convenience alias for `start_playing_from()`.
    pub fn seek(&mut self, target: Timestamp, error: &mut String) -> bool {
        self.start_playing_from(target, error)
    }

    pub fn start(&mut self) {
        self.playing = true;
        self.last_render_instant = None;
        let normal_rate = (self.options.rate - 1.0).abs() < 1e-9;
        if let Some(sink) = self.audio_sink.as_mut() {
            if normal_rate {
                sink.start();
            } else {
                // At a non-default rate the video clock paces playback and
                // audio is temporarily muted until the rate returns to 1x.
                sink.stop();
                self.reset_video_clock(self.last_presented_ts);
            }
        } else {
            self.reset_video_clock(self.last_presented_ts);
        }
    }

    pub fn stop(&mut self) {
        self.playing = false;
        if let Some(sink) = self.audio_sink.as_mut() {
            sink.stop();
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        if let Some(sink) = self.audio_sink.as_mut() {
            sink.set_volume(volume);
        }
    }

    /// Changes the playback rate. Audio is muted while the rate is not 1x and
    /// resynchronized with the video when it returns to normal speed.
    pub fn set_rate(&mut self, rate: f64, error: &mut String) -> bool {
        let rate = if rate > 0.0 { rate } else { 1.0 };
        let old = self.options.rate;
        if (old - rate).abs() < 1e-9 {
            return true;
        }
        let was_normal = (old - 1.0).abs() < 1e-9;
        let now_normal = (rate - 1.0).abs() < 1e-9;
        self.options.rate = rate;
        if !now_normal {
            if let Some(sink) = self.audio_sink.as_mut() {
                sink.stop();
            }
            self.reset_video_clock(self.last_presented_ts);
        } else if !was_normal && self.audio_sink.is_some() && self.playing {
            // Re-seek both streams to the last presented frame so audio and
            // video resume in sync after the temporary speed change.
            error.clear();
            if !self.start_playing_from(self.last_presented_ts, error) {
                if error.is_empty() {
                    *error = "resuming playback after speed change failed".to_string();
                }
                return false;
            }
            self.start();
        } else {
            self.reset_video_clock(self.last_presented_ts);
        }
        true
    }

    /// Current playback rate (1.0 is normal speed).
    pub fn rate(&self) -> f64 {
        self.options.rate
    }

    /// Drops buffered audio and re-anchors the audio clock at the current
    /// position (`media::Renderer::Flush()`).
    pub fn flush(&mut self) {
        if let Some(sink) = self.audio_sink.as_mut() {
            sink.set_base_timestamp(self.last_presented_ts);
            sink.flush();
        }
        if !self.video_stream.is_null() {
            self.drop_until = self.last_presented_ts;
            self.has_pending_frame = false;
        }
        self.av_drift = 0;
        self.last_render_instant = None;
        self.reset_video_clock(self.last_presented_ts);
    }

    fn reset_video_clock(&mut self, timestamp: Timestamp) {
        self.video_clock_start_ts = timestamp;
        self.video_clock_origin_us = now_microseconds();
    }

    pub fn playing(&self) -> bool {
        self.playing
    }

    pub fn eof(&self) -> bool {
        self.eof
    }

    pub fn has_video(&self) -> bool {
        !self.video_stream.is_null()
    }

    pub fn has_audio(&self) -> bool {
        self.audio_decoder.is_some()
    }

    pub fn video_decoder_config(&self) -> Option<&VideoDecoderConfig> {
        if self.video_stream.is_null() {
            None
        } else {
            unsafe { (*self.video_stream).video_decoder_config() }
        }
    }

    pub fn audio_decoder_config(&self) -> Option<&AudioDecoderConfig> {
        if self.audio_stream.is_null() {
            None
        } else {
            unsafe { (*self.audio_stream).audio_decoder_config() }
        }
    }

    pub fn duration(&self) -> Timestamp {
        self.demuxer
            .as_ref()
            .map_or(0, |demuxer| demuxer.duration())
    }

    /// Presentation time of the last rendered frame (or the audio clock).
    pub fn media_time(&self) -> Timestamp {
        if self.video_decoder.is_some() && self.has_frame_ever {
            return self.last_presented_ts;
        }
        if let Some(sink) = self.audio_sink.as_ref() {
            return sink.current_media_time();
        }
        self.last_presented_ts
    }

    /// `media::AudioClock::CurrentMediaTime()` of the audio sink.
    pub fn audio_time(&self) -> Timestamp {
        self.audio_sink
            .as_ref()
            .map_or(kNoTimestamp, |sink| sink.current_media_time())
    }

    /// `audio_time() - media_time()` measured at the last rendered frame.
    pub fn av_drift(&self) -> Timestamp {
        self.av_drift
    }

    pub fn rendered_frames(&self) -> i32 {
        self.rendered_frames
    }

    pub fn dropped_frames(&self) -> i32 {
        self.dropped_frames
    }

    pub fn skipped_frames(&self) -> i32 {
        self.skipped_frames
    }

    pub fn decoded_frames(&self) -> i32 {
        self.decoded_frames
    }

    pub fn decoded_audio_frames(&self) -> i32 {
        self.decoded_audio_frames
    }

    pub fn audio_underruns(&self) -> i64 {
        self.audio_sink
            .as_ref()
            .map_or(0, |sink| sink.underrun_frames())
    }

    /// Returns a snapshot of accumulated performance metrics across all
    /// pipeline stages.
    pub fn perf_metrics(&self) -> PerfMetrics {
        let mut snapshot = self.perf.snapshot();
        snapshot.wall_time = self
            .playback_origin
            .map_or(Duration::ZERO, |origin| origin.elapsed());
        snapshot.rendered_frames = self.rendered_frames - self.perf_baseline.rendered_frames;
        snapshot.decoded_frames = self.decoded_frames - self.perf_baseline.decoded_frames;
        snapshot.dropped_frames = self.dropped_frames - self.perf_baseline.dropped_frames;
        snapshot.skipped_frames = self.skipped_frames - self.perf_baseline.skipped_frames;
        snapshot.decoded_audio_frames =
            self.decoded_audio_frames - self.perf_baseline.decoded_audio_frames;
        snapshot.audio_underruns =
            (self.audio_underruns() - self.perf_baseline.audio_underruns).max(0);
        snapshot.video_packets = self.video_packets;
        snapshot.video_bytes = self.video_bytes;
        snapshot.audio_packets = self.audio_packets;
        snapshot.audio_bytes = self.audio_bytes;
        snapshot.media_duration = self.duration();
        snapshot.media_time = self.media_time();
        snapshot.audio_time = self.audio_time();
        snapshot.video_sink = self.video_sink.as_ref().and_then(|s| s.perf_stats());
        snapshot.resources = self.resource_origin.as_ref().map(|start| {
            let end = ResourceSnapshot::capture();
            ResourceUsage::between(start, &end, snapshot.wall_time)
        });
        snapshot
    }

    /// Clears accumulated stage timings and counters (useful after warmup).
    pub fn reset_perf_metrics(&mut self) {
        self.perf.reset();
        self.video_packets = 0;
        self.video_bytes = 0;
        self.audio_packets = 0;
        self.audio_bytes = 0;
        self.perf_baseline = PerfCounterBaseline {
            rendered_frames: self.rendered_frames,
            decoded_frames: self.decoded_frames,
            dropped_frames: self.dropped_frames,
            skipped_frames: self.skipped_frames,
            decoded_audio_frames: self.decoded_audio_frames,
            audio_underruns: self.audio_underruns(),
        };
        self.playback_origin = None;
        self.resource_origin = None;
        self.last_render_instant = None;
        if let Some(sink) = self.video_sink.as_mut() {
            sink.reset_perf_stats();
        }
    }
}

#[allow(dead_code)]
fn _assert_stream_type(_: DemuxerStreamType) {}
