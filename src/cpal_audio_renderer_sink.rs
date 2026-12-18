//! cpal AudioRendererSink: an SPSC ring consumed by the device callback, with
//! the playback position exposed the way media::AudioClock does.
//!
//! cpal vs. the SDL2 version
//!
//! Pros
//!   * Pure Rust: no C library to link, no SDL subsystem init/ownership, and
//!     easier cross-compiling. Uses native backends (WASAPI, CoreAudio, ALSA,
//!     JACK, AAudio) and also supports WASM.
//!   * No raw `userdata` pointer into the sink. The callback owns an
//!     `Arc<Shared>`; its ring is a plain `i16` buffer protected by the SPSC
//!     counter contract, so the producer and callback copy contiguous runs
//!     with `memcpy` instead of one atomic per sample.
//!   * `flush` is race-free: counters are monotonic and flush raises a floor
//!     instead of resetting them under a running callback.
//!   * The `active` gate makes pause/resume exact even on backends where
//!     `Stream::pause` is unsupported.
//!   * Any device sample format (i8..f64) is accepted; the callback converts
//!     from the ring's i16.
//!   * `current_media_time` compensates for output latency using cpal's
//!     callback timestamps (clamped to 250 ms).
//!   * The sink is `Send`. `cpal::Stream` is `!Send`, so it is created, played,
//!     paused and dropped on a dedicated audio thread; the sink only holds a
//!     channel to it and an `Arc<Shared>`.
//!
//! Cons
//!   * Each sink owns one extra thread (the one that holds the `!Send` cpal
//!     stream). Play/pause reach the stream through a channel, so they take
//!     effect slightly after the call returns. The `active` gate and the
//!     clock anchors are updated immediately, so timing is unaffected.
//!   * No built-in format conversion. SDL could convert to the requested spec
//!     for you; here a rate/channel mismatch falls back to our linear
//!     resampler in `convert`, which is lower quality.
//!   * Callback chunk size is not guaranteed. `BufferSize::Fixed` can be
//!     rejected, and `Default` varies by backend, so latency and callback
//!     cadence differ between platforms.
//!   * The ring needs a small unsafe SPSC contract (`UnsafeCell<i16>`); the
//!     callback and producer both reach it through `Arc<Shared>`.
//!   * `pause()` is best effort. Where it is unsupported the stream keeps
//!     waking the callback to output silence while stopped.
//!   * Recovery keeps the ring and clock only if the replacement device offers
//!     the same rate and channel count. If the default device changes format
//!     (say a 44.1 kHz USB headset), `write` reports the loss and the caller
//!     must call `initialize` again.
//!
//! Linux hardening (what stands in for SDL's PulseAudio/PipeWire driver layer)
//!   * Buffer policy: cpal's ALSA backend turns `Fixed(n)` into an n-frame
//!     buffer with n/4-frame periods, so SDL's 1024 would be ~5 ms periods that
//!     xrun under PipeWire/Pulse. On Linux we use cpal's `Default` (25 ms
//!     periods, 100 ms buffer) unless `Options::device_buffer_frames` is set.
//!   * Device fallback: the default device first, then, only if that fails
//!     (enumeration is slow and noisy on ALSA), pipewire, pulse, default,
//!     sysdefault, plughw and front PCMs, in that order.
//!   * Supervisor: the audio thread reopens the stream on the same ring when
//!     the device dies or stops calling back (2 s without a callback while
//!     playing). It retries with backoff for up to 20 s, then `write` reports
//!     the loss. Queued audio and the media clock survive a recovery.
//!   * Error classification: cpal's ALSA backend reports almost everything as
//!     `BackendSpecific`, so ENODEV/EBADFD/EIO text, or a burst of 16 errors in
//!     one second, counts as device loss. Xruns are handled inside cpal and
//!     ignored. Error logging is rate-limited.
//!   * Real-time priority: enable cpal's `audio_thread_priority` feature. It
//!     promotes cpal's ALSA worker thread through rtkit, as SDL does. It needs
//!     `libdbus-1-dev` and `pkg-config` at build time; if the promotion is
//!     refused at run time cpal just logs it and carries on.
//!
//! Cargo.toml (cpal is the default audio sink):
//!     [features]
//!     sdl-audio = []
//!     [dependencies]
//!     cpal = "0.15.3"

use std::cell::UnsafeCell;
use std::ptr;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, FromSample, SampleFormat, SampleRate, SizedSample, StreamConfig,
    SupportedBufferSize, SupportedStreamConfig,
};

use crate::audio_buffer::AudioBuffer;
use crate::audio_renderer_sink::{AudioParameters, AudioRendererSink};
use crate::timestamp::Timestamp;

const kMinPrefillFrames: i32 = 512;
const kDeviceChunkFrames: i32 = 1024;
/// Upper bound for the output latency reported by cpal. Some backends report
/// nonsense timestamps; anything above this is clamped.
const MAX_OUTPUT_LATENCY_US: u64 = 250_000;

// Supervisor tuning (see "Linux hardening" in the header).
/// How often the audio thread wakes up to run the stall watchdog.
const WATCHDOG_TICK: Duration = Duration::from_millis(250);
/// No callback for this long while playing counts as a stalled device.
const STALL_TIMEOUT_MS: u64 = 2000;
const RECOVERY_BACKOFF_START: Duration = Duration::from_millis(100);
const RECOVERY_BACKOFF_MAX: Duration = Duration::from_secs(2);
/// Stop trying to recover a lost device after this long and report it.
const RECOVERY_GIVE_UP: Duration = Duration::from_secs(20);
/// This many stream errors within the window count as a dead device even if
/// no single error looks fatal.
const ERROR_BURST_LIMIT: u32 = 16;
const ERROR_BURST_WINDOW: Duration = Duration::from_secs(1);

fn frames_to_microseconds(frames: i64, sample_rate: i32) -> i64 {
    frames * 1_000_000 / sample_rate as i64
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Ring capacity in frames. 16384 frames is ~340 ms at 48 kHz.
    pub buffer_frames: i32,
    pub volume: f32,
    /// When true, Write() buffers without starting playback until Start().
    pub start_paused: bool,
    /// Device buffer size in frames. `None` picks a platform default: cpal's
    /// own default on Linux (25 ms periods, 100 ms buffer, which is what keeps
    /// ALSA/PipeWire/Pulse from xrunning), 1024 frames elsewhere.
    pub device_buffer_frames: Option<u32>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            buffer_frames: 16384,
            volume: 1.0,
            start_paused: false,
            device_buffer_frames: None,
        }
    }
}

/// State shared with the cpal callback thread. The callback closure must be
/// `'static + Send`, so unlike the SDL version it cannot borrow the sink; it
/// owns an `Arc<Shared>` instead.
///
/// Ring contract (SPSC):
///   * the producer (`write`) is the only writer of `write_frames` and of ring
///     slots in the free region,
///   * the callback is the only writer of `read_frames`, `played_frames` and
///     `underrun_frames`, and the only reader of queued ring slots,
///   * counters are monotonic and never reset. `flush` discards queued audio by
///     raising `flush_floor` to the current write position, so there is no
///     producer/consumer race on the counters.
///   * `deactivate` waits for any in-flight callback before the ring may be
///     reused, so flushing/stopping cannot overwrite a region being copied.
struct Shared {
    /// Plain PCM behind an `UnsafeCell`: accesses are disjoint by the SPSC
    /// contract above and synchronized through the acquire/release counters.
    ring: Box<[UnsafeCell<i16>]>,
    channels: usize,
    capacity_frames: usize,

    write_frames: AtomicU64,
    read_frames: AtomicU64,
    flush_floor: AtomicU64,
    played_frames: AtomicU64,
    underrun_frames: AtomicI64,

    /// Gate for the callback. While false the callback outputs silence and
    /// touches no counters, so pause/resume works even on backends where
    /// `Stream::pause` is unsupported.
    active: AtomicBool,
    /// Number of callbacks currently inside the ring-copy section.
    in_render: AtomicUsize,
    volume_bits: Arc<AtomicU32>,

    /// Latest output latency (callback time -> playback time) reported by cpal.
    latency_us: AtomicU64,
    /// Set by the audio thread when the device was lost and could not be recovered.
    failed: AtomicBool,
    /// Last time the callback ran, in ms since `epoch`. The supervisor uses it
    /// to notice a stream that silently stopped calling back.
    epoch: Instant,
    heartbeat_ms: AtomicU64,
}

// SAFETY: the ring is only accessed under the SPSC contract documented on
// `Shared`; the atomic counters publish producer writes and consumer reads, and
// `deactivate` drains in-flight callbacks before reuse.
unsafe impl Sync for Shared {}

unsafe impl Send for Shared {}

impl Shared {
    fn new(channels: usize, capacity_frames: usize, volume_bits: Arc<AtomicU32>) -> Self {
        let ring: Vec<UnsafeCell<i16>> = (0..channels * capacity_frames)
            .map(|_| UnsafeCell::new(0))
            .collect();
        Self {
            ring: ring.into_boxed_slice(),
            channels,
            capacity_frames,
            write_frames: AtomicU64::new(0),
            read_frames: AtomicU64::new(0),
            flush_floor: AtomicU64::new(0),
            played_frames: AtomicU64::new(0),
            underrun_frames: AtomicI64::new(0),
            active: AtomicBool::new(false),
            in_render: AtomicUsize::new(0),
            volume_bits,
            latency_us: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            epoch: Instant::now(),
            heartbeat_ms: AtomicU64::new(0),
        }
    }

    /// Closes the callback gate and waits until any callback already copying
    /// from the ring has left its critical section.
    fn deactivate(&self) {
        self.active.store(false, Ordering::SeqCst);
        while self.in_render.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
    }

    #[inline]
    fn ring_ptr(&self) -> *mut i16 {
        // UnsafeCell<i16> has the same layout as i16.
        self.ring.as_ptr() as *mut i16
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn touch_heartbeat(&self) {
        self.heartbeat_ms.store(self.now_ms(), Ordering::Relaxed);
    }

    fn heartbeat_age_ms(&self) -> u64 {
        self.now_ms()
            .saturating_sub(self.heartbeat_ms.load(Ordering::Relaxed))
    }

    fn effective_read(&self) -> u64 {
        self.read_frames
            .load(Ordering::Acquire)
            .max(self.flush_floor.load(Ordering::Acquire))
    }

    fn buffered(&self) -> u64 {
        let written = self.write_frames.load(Ordering::Acquire);
        written.saturating_sub(self.effective_read())
    }

    fn push(&self, samples: &[i16], frames: usize) {
        let written = self.write_frames.load(Ordering::Relaxed);
        let total = frames * self.channels;
        let ring_len = self.ring.len();
        let mut index = (written as usize % self.capacity_frames) * self.channels;
        let mut done = 0usize;
        let ring = self.ring_ptr();
        while done < total {
            let chunk = (total - done).min(ring_len - index);
            // SAFETY: producer owns the free region; the consumer reads only
            // the queued region published by `write_frames`.
            unsafe {
                ptr::copy_nonoverlapping(
                    samples.as_ptr().add(done),
                    ring.add(index),
                    chunk,
                );
            }
            done += chunk;
            index += chunk;
            if index == ring_len {
                index = 0;
            }
        }
        self.write_frames
            .store(written + frames as u64, Ordering::Release);
    }

    /// Runs on the audio thread. No allocation, no locks.
    fn render<T: SizedSample + FromSample<i16>>(&self, data: &mut [T], latency_us: u64) {
        self.latency_us.store(latency_us, Ordering::Relaxed);
        self.touch_heartbeat();
        let channels = self.channels;
        if !self.active.load(Ordering::SeqCst) {
            data.fill(T::EQUILIBRIUM);
            return;
        }
        self.in_render.fetch_add(1, Ordering::SeqCst);
        if !self.active.load(Ordering::SeqCst) {
            self.in_render.fetch_sub(1, Ordering::SeqCst);
            data.fill(T::EQUILIBRIUM);
            return;
        }

        let frames_requested = data.len() / channels;
        let read = self.effective_read();
        let written = self.write_frames.load(Ordering::Acquire);
        let available = written.saturating_sub(read) as usize;
        let copy = frames_requested.min(available);

        let volume = f32::from_bits(self.volume_bits.load(Ordering::Relaxed));
        let gain = (volume * 256.0) as i32;
        let apply_gain = volume != 1.0;

        let ring_len = self.ring.len();
        let channels_len = copy * channels;
        let mut index = (read as usize % self.capacity_frames) * channels;
        let mut done = 0usize;
        let ring = self.ring_ptr();
        while done < channels_len {
            let chunk = (channels_len - done).min(ring_len - index);
            let out = &mut data[done..done + chunk];
            // SAFETY: consumer owns the queued region until `read_frames` is
            // published; the producer only writes the disjoint free region.
            let src = unsafe { std::slice::from_raw_parts(ring.add(index), chunk) };
            for (dst, &sample) in out.iter_mut().zip(src) {
                let sample = if apply_gain {
                    ((sample as i32 * gain) >> 8) as i16
                } else {
                    sample
                };
                *dst = T::from_sample(sample);
            }
            done += chunk;
            index += chunk;
            if index == ring_len {
                index = 0;
            }
        }
        self.read_frames
            .store(read + copy as u64, Ordering::Release);

        if copy < frames_requested {
            let silence = frames_requested - copy;
            self.underrun_frames
                .fetch_add(silence as i64, Ordering::Relaxed);
        }
        data[copy * channels..].fill(T::EQUILIBRIUM);

        self.played_frames
            .fetch_add(frames_requested as u64, Ordering::Relaxed);
        self.in_render.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct CpalAudioRendererSink {
    // `cpal::Stream` is !Send, so it lives on a dedicated thread that this
    // handle talks to over a channel. That keeps the sink itself `Send`.
    audio_thread: Option<AudioThread>,
    shared: Option<Arc<Shared>>,
    user_paused: bool,

    rate: i32,
    channels: i32,
    capacity_frames: i32,
    device_buffer_frames: Option<u32>,
    volume_bits: Arc<AtomicU32>,

    playing: bool,
    base_timestamp: Timestamp,
    anchor_ts: Timestamp,
    anchor_played: i64,

    resampled: Vec<i16>,
    previous_frame: Vec<i16>,
    have_previous_frame: bool,
    resample_phase: f64,
}

impl CpalAudioRendererSink {
    pub fn create(options: &Options, error: &mut String) -> Option<Box<CpalAudioRendererSink>> {
        if cpal::default_host().default_output_device().is_none() {
            *error = "cpal: no default output device".to_string();
            return None;
        }
        Some(Box::new(CpalAudioRendererSink {
            audio_thread: None,
            shared: None,
            user_paused: options.start_paused,
            rate: 0,
            channels: 0,
            capacity_frames: options.buffer_frames.max(1024),
            device_buffer_frames: options.device_buffer_frames,
            volume_bits: Arc::new(AtomicU32::new(options.volume.clamp(0.0, 1.0).to_bits())),
            playing: false,
            base_timestamp: 0,
            anchor_ts: 0,
            anchor_played: 0,
            resampled: Vec::new(),
            previous_frame: Vec::new(),
            have_previous_frame: false,
            resample_phase: 0.0,
        }))
    }

    fn start_playback(&mut self) {
        let Some(shared) = &self.shared else {
            return;
        };
        // Keep the paused anchor. `initialize`, `flush` and
        // `set_base_timestamp` have already placed it at the right position;
        // resetting it to `base_timestamp` here would rewind the clock on every
        // pause/resume and make video wait for audio to catch up again.
        if !self.playing {
            self.anchor_played = shared.played_frames.load(Ordering::Relaxed) as i64;
            self.playing = true;
        }
        self.send(Command::Play);
        shared.active.store(true, Ordering::Release);
    }

    fn send(&self, command: Command) {
        if let Some(thread) = &self.audio_thread {
            thread.send(command);
        }
    }

    fn pause_stream(&self) {
        // Best effort: not every backend supports pause. The `active` gate
        // already silences the callback either way.
        self.send(Command::Pause);
    }

    /// Media time of everything handed to the device so far, ignoring output
    /// latency. This is where the clock ends up once the device's pipeline has
    /// drained, which is what `stop` needs to freeze.
    fn handed_media_time(&self) -> Timestamp {
        let Some(shared) = &self.shared else {
            return self.anchor_ts;
        };
        let played = shared.played_frames.load(Ordering::Relaxed) as i64;
        self.anchor_ts + frames_to_microseconds(played - self.anchor_played, self.rate)
    }

    fn convert(&mut self, input: &[i16], frames: i32, in_channels: i32, in_rate: i32) -> Vec<i16> {
        if frames <= 0 {
            return Vec::new();
        }
        let device_channels = self.channels;
        let mut mixed: Vec<i16> = Vec::new();
        let mut source = input;
        if in_channels != device_channels {
            mixed.resize(frames as usize * device_channels as usize, 0);
            for i in 0..frames as usize {
                let src = &input[i * in_channels as usize..(i + 1) * in_channels as usize];
                let dst =
                    &mut mixed[i * device_channels as usize..(i + 1) * device_channels as usize];
                if device_channels == 1 {
                    let sum: i32 = src.iter().map(|&s| s as i32).sum();
                    dst[0] = (sum / in_channels) as i16;
                } else if in_channels == 1 {
                    dst.fill(src[0]);
                } else {
                    for c in 0..device_channels as usize {
                        dst[c] = if c < in_channels as usize { src[c] } else { 0 };
                    }
                }
            }
            source = &mixed;
        }

        let channels = device_channels as usize;
        if in_rate == self.rate || in_rate <= 0 {
            return source.to_vec();
        }

        let step = in_rate as f64 / self.rate as f64;
        let extended_frames = frames as usize + 1;
        self.resampled.clear();
        self.resampled.resize(extended_frames * channels, 0);
        if self.have_previous_frame {
            self.resampled[..channels].copy_from_slice(&self.previous_frame[..channels]);
        } else {
            self.resampled[..channels].copy_from_slice(&source[..channels]);
        }
        self.resampled[channels..channels + frames as usize * channels]
            .copy_from_slice(&source[..frames as usize * channels]);

        let mut output = Vec::new();
        let mut position = self.resample_phase;
        while position < frames as f64 {
            let index = position as usize;
            let fraction = position - index as f64;
            let a = &self.resampled[index * channels..(index + 1) * channels];
            let b = &self.resampled[(index + 1) * channels..(index + 2) * channels];
            for c in 0..channels {
                let value = a[c] as f64 + (b[c] as f64 - a[c] as f64) * fraction;
                output.push(value as i16);
            }
            position += step;
        }
        self.resample_phase = position - frames as f64;

        if self.previous_frame.len() < channels {
            self.previous_frame.resize(channels, 0);
        }
        self.previous_frame[..channels]
            .copy_from_slice(&source[(frames as usize - 1) * channels..frames as usize * channels]);
        self.have_previous_frame = true;
        output
    }
}

/// Picks an output config matching the requested rate/channels, preferring
/// i16 (no conversion on our side) then f32. Falls back to the device default,
/// in which case `convert` resamples/remixes.
fn pick_config(
    device: &cpal::Device,
    rate: u32,
    channels: u16,
) -> Option<SupportedStreamConfig> {
    let mut best: Option<(u8, SupportedStreamConfig)> = None;
    if let Ok(ranges) = device.supported_output_configs() {
        for range in ranges {
            if range.channels() != channels {
                continue;
            }
            if rate < range.min_sample_rate().0 || rate > range.max_sample_rate().0 {
                continue;
            }
            let score = match range.sample_format() {
                SampleFormat::I16 => 3,
                SampleFormat::F32 => 2,
                SampleFormat::I8
                | SampleFormat::I32
                | SampleFormat::U8
                | SampleFormat::U16
                | SampleFormat::U32
                | SampleFormat::F64 => 1,
                _ => continue,
            };
            if best.as_ref().map_or(true, |(s, _)| score > *s) {
                best = Some((score, range.with_sample_rate(SampleRate(rate))));
            }
        }
    }
    best.map(|(_, config)| config)
        .or_else(|| device.default_output_config().ok())
}

// ---------------------------------------------------------------------------
// Linux hardening layers: buffer policy, device fallback, error classification,
// and a supervisor that recovers the stream on the same ring.
// ---------------------------------------------------------------------------

/// What the caller wants from the device. `strict` is set when reopening a lost
/// device: the ring and the sink's converter are already fixed to one format,
/// so only a device that offers exactly that format may take over.
#[derive(Clone, Copy)]
struct Request {
    rate: u32,
    channels: u16,
    device_buffer_frames: Option<u32>,
    strict: bool,
}

enum Command {
    Play,
    Pause,
    Close,
    /// Stream error callback: the stream with this generation is dead.
    DeviceLost(u64),
}

/// What the audio thread reports back once the stream is open.
struct Opened {
    shared: Arc<Shared>,
    rate: i32,
    channels: i32,
}

/// Buffer sizes to try, in order.
///
/// cpal's ALSA backend turns `Fixed(n)` into an n-frame buffer with n/4-frame
/// periods, so the SDL-style 1024 means ~5 ms periods, which xrun under
/// PipeWire/Pulse. Its `Default` is 25 ms periods and a 100 ms buffer. So on
/// Linux we only ask for a fixed size when the caller explicitly did.
fn buffer_size_attempts(supported: &SupportedStreamConfig, requested: Option<u32>) -> Vec<BufferSize> {
    let clamp = |frames: u32| match supported.buffer_size() {
        SupportedBufferSize::Range { min, max } => frames.clamp(*min, *max),
        SupportedBufferSize::Unknown => frames,
    };
    let mut sizes = Vec::new();
    match requested {
        Some(frames) => sizes.push(BufferSize::Fixed(clamp(frames))),
        None if cfg!(target_os = "linux") => {}
        None => sizes.push(BufferSize::Fixed(clamp(kDeviceChunkFrames as u32))),
    }
    sizes.push(BufferSize::Default);
    sizes
}

/// Ranks ALSA PCM names for the fallback chain (lower is tried first). Raw
/// `hw:` devices, `null`, `dmix` and friends are skipped: no mixing or format
/// conversion, or not a real output.
fn device_rank(name: &str) -> Option<u8> {
    if !cfg!(target_os = "linux") {
        return Some(0);
    }
    match name {
        "pipewire" => Some(0),
        "pulse" => Some(1),
        "default" => Some(2),
        _ if name.starts_with("sysdefault") => Some(3),
        _ if name.starts_with("plughw") => Some(4),
        _ if name.starts_with("front") => Some(5),
        _ => None,
    }
}

/// Devices to try after the default one failed. Enumerating is slow and noisy
/// on ALSA, so this only runs when it has to.
fn fallback_devices(host: &cpal::Host) -> Vec<cpal::Device> {
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    let mut ranked: Vec<(u8, cpal::Device)> = devices
        .filter_map(|device| {
            let rank = device_rank(&device.name().ok()?)?;
            Some((rank, device))
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, device)| device).collect()
}

/// cpal's ALSA backend reports nearly everything as `BackendSpecific`, never
/// `DeviceNotAvailable`, so the errno text has to be inspected. Xruns are
/// recovered inside cpal and are not fatal.
fn is_fatal_stream_error(err: &cpal::StreamError) -> bool {
    match err {
        cpal::StreamError::DeviceNotAvailable => true,
        cpal::StreamError::BackendSpecific { err } => {
            let d = &err.description;
            ["ENODEV", "EBADFD", "EIO", "No such device", "bad state", "Input/output error"]
                .iter()
                .any(|needle| d.contains(needle))
        }
        // 0.17 added variants (e.g. `StreamInvalidated`, `BufferUnderrun`); treat
        // anything else as non-fatal here.
        #[allow(unreachable_patterns)]
        _ => false,
    }
}

/// Error callback for one stream generation. Logs the first few errors, then
/// stays quiet (a dead ALSA worker can spin and spam), and reports the stream
/// as lost once on a fatal error or an error burst.
fn error_handler(
    events: mpsc::Sender<Command>,
    generation: u64,
) -> impl FnMut(cpal::StreamError) + Send + 'static {
    let mut seen = 0u32;
    let mut burst = 0u32;
    let mut burst_start = Instant::now();
    let mut reported = false;
    move |err| {
        if seen < 5 {
            eprintln!("cpal stream error: {err}");
        } else if seen == 5 {
            eprintln!("cpal stream error: further errors suppressed");
        }
        seen = seen.saturating_add(1);

        let now = Instant::now();
        if now.duration_since(burst_start) > ERROR_BURST_WINDOW {
            burst_start = now;
            burst = 0;
        }
        burst += 1;
        if !reported && (is_fatal_stream_error(&err) || burst >= ERROR_BURST_LIMIT) {
            reported = true;
            let _ = events.send(Command::DeviceLost(generation));
        }
    }
}

fn build_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    shared: &Arc<Shared>,
    events: &mpsc::Sender<Command>,
    generation: u64,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: SizedSample + FromSample<i16> + Send + 'static,
{
    let data_shared = Arc::clone(shared);
    device.build_output_stream(
        config,
        move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
            let ts = info.timestamp();
            let latency_us = ts
                .playback
                .duration_since(&ts.callback)
                .map_or(0, |d| d.as_micros() as u64);
            data_shared.render(data, latency_us);
        },
        error_handler(events.clone(), generation),
        None,
    )
}

fn build_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    shared: &Arc<Shared>,
    events: &mpsc::Sender<Command>,
    generation: u64,
) -> Result<cpal::Stream, String> {
    let result = match format {
        SampleFormat::I8 => build_typed::<i8>(device, config, shared, events, generation),
        SampleFormat::I16 => build_typed::<i16>(device, config, shared, events, generation),
        SampleFormat::I32 => build_typed::<i32>(device, config, shared, events, generation),
        SampleFormat::U8 => build_typed::<u8>(device, config, shared, events, generation),
        SampleFormat::U16 => build_typed::<u16>(device, config, shared, events, generation),
        SampleFormat::U32 => build_typed::<u32>(device, config, shared, events, generation),
        SampleFormat::F32 => build_typed::<f32>(device, config, shared, events, generation),
        SampleFormat::F64 => build_typed::<f64>(device, config, shared, events, generation),
        other => return Err(format!("unsupported sample format {other:?}")),
    };
    result.map_err(|e| e.to_string())
}

/// Opens one specific device and starts a (gated, paused) stream on it. With
/// `existing` the stream is attached to a ring that is already in use.
fn try_device(
    device: &cpal::Device,
    request: &Request,
    existing: Option<&Arc<Shared>>,
    capacity_frames: usize,
    volume_bits: &Arc<AtomicU32>,
    events: &mpsc::Sender<Command>,
    generation: u64,
) -> Result<(cpal::Stream, Opened), String> {
    let supported = pick_config(device, request.rate, request.channels)
        .ok_or_else(|| "no usable output config".to_string())?;
    let format = supported.sample_format();
    let mut config: StreamConfig = supported.config();
    let rate = config.sample_rate.0 as i32;
    let channels = config.channels as i32;
    if request.strict && (rate != request.rate as i32 || channels != request.channels as i32) {
        return Err(format!("device format changed to {rate} Hz / {channels} ch"));
    }

    let shared = match existing {
        Some(shared) => Arc::clone(shared),
        None => Arc::new(Shared::new(
            channels as usize,
            capacity_frames,
            Arc::clone(volume_bits),
        )),
    };

    let mut stream = None;
    let mut last_error = String::new();
    for size in buffer_size_attempts(&supported, request.device_buffer_frames) {
        config.buffer_size = size;
        match build_stream(device, &config, format, &shared, events, generation) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_error = e,
        }
    }
    let stream = stream.ok_or_else(|| format!("build_output_stream: {last_error}"))?;

    // Some backends only start delivering callbacks after play(); the
    // `active` gate keeps them silent until playback really starts.
    stream.play().map_err(|e| format!("Stream::play: {e}"))?;
    let _ = stream.pause();

    Ok((
        stream,
        Opened {
            shared,
            rate,
            channels,
        },
    ))
}

/// Default device first, then the ranked fallbacks.
fn open_any(
    request: &Request,
    existing: Option<&Arc<Shared>>,
    capacity_frames: usize,
    volume_bits: &Arc<AtomicU32>,
    events: &mpsc::Sender<Command>,
    generation: u64,
) -> Result<(cpal::Stream, Opened), String> {
    let host = cpal::default_host();
    let mut errors: Vec<String> = Vec::new();

    if let Some(device) = host.default_output_device() {
        match try_device(&device, request, existing, capacity_frames, volume_bits, events, generation) {
            Ok(opened) => return Ok(opened),
            Err(e) => errors.push(format!("default device: {e}")),
        }
    } else {
        errors.push("no default output device".to_string());
    }

    for device in fallback_devices(&host) {
        let name = device.name().unwrap_or_else(|_| "?".to_string());
        match try_device(&device, request, existing, capacity_frames, volume_bits, events, generation) {
            Ok(opened) => {
                eprintln!("cpal: using fallback output device '{name}'");
                return Ok(opened);
            }
            Err(e) => errors.push(format!("{name}: {e}")),
        }
    }
    Err(format!("cpal: {}", errors.join("; ")))
}

/// Handle to the thread that owns the (`!Send`) `cpal::Stream`. Everything the
/// stream needs is created, played, paused and dropped on that thread.
struct AudioThread {
    commands: mpsc::Sender<Command>,
    handle: Option<JoinHandle<()>>,
}

impl AudioThread {
    /// Spawns the thread, opens the device on it and waits for the result.
    fn spawn(
        request: Request,
        capacity_frames: usize,
        volume_bits: Arc<AtomicU32>,
    ) -> Result<(Opened, AudioThread), String> {
        let (command_tx, command_rx) = mpsc::channel::<Command>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<Opened, String>>();
        let events = command_tx.clone();

        let handle = std::thread::Builder::new()
            .name("cpal-audio-sink".to_string())
            .spawn(move || {
                run_audio_thread(request, capacity_frames, volume_bits, events, command_rx, ready_tx)
            })
            .map_err(|e| format!("cpal: failed to spawn audio thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(opened)) => Ok((
                opened,
                AudioThread {
                    commands: command_tx,
                    handle: Some(handle),
                },
            )),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err("cpal: audio thread exited during start-up".to_string())
            }
        }
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

impl Drop for AudioThread {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Close);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Body of the audio thread: opens the device, then supervises it.
///
/// Recovery reopens on the *same* `Shared`, so queued audio and the media clock
/// survive. While the stream is gone the callback does not run, so
/// `played_frames` (and with it the clock) simply stands still.
fn run_audio_thread(
    request: Request,
    capacity_frames: usize,
    volume_bits: Arc<AtomicU32>,
    events: mpsc::Sender<Command>,
    commands: mpsc::Receiver<Command>,
    ready: mpsc::Sender<Result<Opened, String>>,
) {
    let mut generation = 0u64;
    let (first_stream, opened) =
        match open_any(&request, None, capacity_frames, &volume_bits, &events, generation) {
            Ok(v) => v,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
    let shared = Arc::clone(&opened.shared);
    // From here on only a device with exactly this format may take over.
    let reopen_request = Request {
        rate: opened.rate as u32,
        channels: opened.channels as u16,
        strict: true,
        ..request
    };
    let _ = ready.send(Ok(opened));

    let mut stream: Option<cpal::Stream> = Some(first_stream);
    let mut want_playing = false;
    let mut lost_since = Instant::now();
    let mut next_attempt = Instant::now();
    let mut backoff = RECOVERY_BACKOFF_START;
    let mut gave_up = false;

    loop {
        let timeout = if stream.is_none() && !gave_up {
            next_attempt.saturating_duration_since(Instant::now())
        } else {
            WATCHDOG_TICK
        };

        let mut lost = false;
        match commands.recv_timeout(timeout) {
            Ok(Command::Play) => {
                want_playing = true;
                shared.touch_heartbeat();
                if let Some(s) = &stream {
                    let _ = s.play();
                }
            }
            Ok(Command::Pause) => {
                want_playing = false;
                if let Some(s) = &stream {
                    let _ = s.pause();
                }
            }
            Ok(Command::Close) | Err(RecvTimeoutError::Disconnected) => break,
            // Stale reports from an older stream are ignored.
            Ok(Command::DeviceLost(g)) => lost = g == generation && stream.is_some(),
            Err(RecvTimeoutError::Timeout) => {}
        }

        // Watchdog: callbacks stopped although we expect audio.
        if !lost && stream.is_some() && want_playing && shared.heartbeat_age_ms() > STALL_TIMEOUT_MS {
            eprintln!("cpal: output stalled, reopening");
            lost = true;
        }
        if lost {
            // Drop first: ALSA must release the device before it can be reopened.
            stream = None;
            lost_since = Instant::now();
            next_attempt = lost_since;
            backoff = RECOVERY_BACKOFF_START;
            gave_up = false;
        }

        if stream.is_none() && !gave_up && Instant::now() >= next_attempt {
            generation += 1;
            match open_any(&reopen_request, Some(&shared), capacity_frames, &volume_bits, &events, generation) {
                Ok((new_stream, _)) => {
                    eprintln!("cpal: output device recovered");
                    if want_playing {
                        shared.touch_heartbeat();
                        let _ = new_stream.play();
                    }
                    stream = Some(new_stream);
                }
                Err(e) => {
                    if lost_since.elapsed() >= RECOVERY_GIVE_UP {
                        eprintln!("cpal: giving up on output device: {e}");
                        shared.failed.store(true, Ordering::Release);
                        gave_up = true;
                    } else {
                        next_attempt = Instant::now() + backoff;
                        backoff = (backoff * 2).min(RECOVERY_BACKOFF_MAX);
                    }
                }
            }
        }
    }
    drop(stream);
}

impl AudioRendererSink for CpalAudioRendererSink {
    fn initialize(&mut self, params: &AudioParameters, error: &mut String) -> bool {
        if params.sample_rate <= 0 || params.channel_count <= 0 {
            *error = "audio renderer: invalid stream params".to_string();
            return false;
        }

        // Tear down any previous device first. Dropping the handle closes the
        // audio thread, which drops the stream on the thread that created it.
        if let Some(shared) = &self.shared {
            shared.deactivate();
        }
        self.audio_thread = None;
        self.shared = None;

        let request = Request {
            rate: params.sample_rate as u32,
            channels: params.channel_count.min(8) as u16,
            device_buffer_frames: self.device_buffer_frames,
            strict: false,
        };
        let (opened, thread) = match AudioThread::spawn(
            request,
            self.capacity_frames as usize,
            Arc::clone(&self.volume_bits),
        ) {
            Ok(v) => v,
            Err(e) => {
                *error = e;
                return false;
            }
        };

        self.rate = opened.rate;
        self.channels = opened.channels;
        self.audio_thread = Some(thread);
        self.shared = Some(opened.shared);
        self.playing = false;
        self.anchor_played = 0;
        self.anchor_ts = self.base_timestamp;
        self.have_previous_frame = false;
        self.resample_phase = 0.0;
        self.previous_frame.clear();
        true
    }

    fn sample_rate(&self) -> i32 {
        self.rate
    }

    fn channel_count(&self) -> i32 {
        self.channels
    }

    fn buffered_frames(&self) -> i32 {
        self.shared.as_ref().map_or(0, |s| s.buffered() as i32)
    }

    fn capacity_frames(&self) -> i32 {
        self.capacity_frames
    }

    fn write(&mut self, buffer: &AudioBuffer, error: &mut String) -> bool {
        match &self.shared {
            None => {
                *error = "audio renderer: device is not configured".to_string();
                return false;
            }
            Some(shared) if shared.failed.load(Ordering::Acquire) => {
                *error = "audio renderer: output device lost and not recoverable; call initialize() again".to_string();
                return false;
            }
            Some(_) => {}
        }
        if buffer.empty() {
            return true;
        }
        let converted = self.convert(
            &buffer.samples,
            buffer.frame_count(),
            buffer.channel_count,
            buffer.sample_rate,
        );
        let frames = converted.len() / self.channels as usize;
        if frames == 0 {
            return true;
        }
        if frames > self.capacity_frames as usize {
            *error = "audio renderer: chunk larger than ring".to_string();
            return false;
        }
        if self.buffered_frames() + frames as i32 > self.capacity_frames {
            return false;
        }

        if let Some(shared) = &self.shared {
            shared.push(&converted, frames);
        }
        if !self.playing
            && !self.user_paused
            && self.buffered_frames() >= kMinPrefillFrames.min(self.capacity_frames / 4)
        {
            self.start_playback();
        }
        true
    }

    fn set_base_timestamp(&mut self, timestamp: Timestamp) {
        self.base_timestamp = timestamp;
        if !self.playing {
            self.anchor_ts = timestamp;
            if let Some(shared) = &self.shared {
                self.anchor_played = shared.played_frames.load(Ordering::Relaxed) as i64;
            }
        }
    }

    fn current_media_time(&self) -> Timestamp {
        if !self.playing {
            return self.anchor_ts;
        }
        let Some(shared) = &self.shared else {
            return self.anchor_ts;
        };
        let played = shared.played_frames.load(Ordering::Relaxed) as i64;
        // Frames handed to the device are heard `latency` later, so the audible
        // position lags what we have handed over. Clamped to never go below the anchor.
        let latency_us = shared
            .latency_us
            .load(Ordering::Relaxed)
            .min(MAX_OUTPUT_LATENCY_US) as i64;
        let latency_frames = latency_us * self.rate as i64 / 1_000_000;
        let heard = (played - self.anchor_played - latency_frames).max(0);
        self.anchor_ts + frames_to_microseconds(heard, self.rate)
    }

    fn playing(&self) -> bool {
        self.playing
    }

    fn start(&mut self) {
        self.user_paused = false;
        if self.shared.is_some() && self.buffered_frames() > 0 {
            self.start_playback();
        }
    }

    fn stop(&mut self) {
        self.user_paused = true;
        if self.playing {
            if let Some(shared) = &self.shared {
                // Gate first so the clock stops advancing, then freeze the anchor.
                shared.deactivate();
            }
            // Freeze at the position of everything handed to the device, not the
            // latency-compensated one: the frames still in the device pipeline
            // will be heard after this call, and after resume the clock
            // subtracts the latency again.
            self.anchor_ts = self.handed_media_time();
            if let Some(shared) = &self.shared {
                self.anchor_played = shared.played_frames.load(Ordering::Relaxed) as i64;
            }
            self.playing = false;
        }
        self.pause_stream();
    }

    fn flush(&mut self) {
        if let Some(shared) = &self.shared {
            shared.deactivate();
            // Drop everything queued so far without touching the consumer's counters.
            shared
                .flush_floor
                .store(shared.write_frames.load(Ordering::Acquire), Ordering::Release);
            self.anchor_played = shared.played_frames.load(Ordering::Relaxed) as i64;
        }
        self.pause_stream();
        self.anchor_ts = self.base_timestamp;
        self.playing = false;
        self.have_previous_frame = false;
        self.resample_phase = 0.0;
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn underrun_frames(&self) -> i64 {
        self.shared
            .as_ref()
            .map_or(0, |s| s.underrun_frames.load(Ordering::Relaxed))
    }
}

impl Drop for CpalAudioRendererSink {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            shared.deactivate();
        }
        // Dropping the handle closes and joins the audio thread, which drops
        // the stream (and so closes the device) on the thread that created it.
        self.audio_thread = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(channels: usize, capacity: usize) -> Shared {
        let s = Shared::new(channels, capacity, Arc::new(AtomicU32::new(1.0f32.to_bits())));
        s.active.store(true, Ordering::Release);
        s
    }

    #[test]
    fn render_copies_frames_and_pads_underrun_with_silence() {
        let s = shared(2, 8);
        s.push(&[1, 2, 3, 4, 5, 6], 3);
        let mut out = [7i16; 8]; // 4 frames requested, 3 queued
        s.render(&mut out, 0);
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 0, 0]);
        assert_eq!(s.underrun_frames.load(Ordering::Relaxed), 1);
        assert_eq!(s.played_frames.load(Ordering::Relaxed), 4);
        assert_eq!(s.buffered(), 0);
    }

    #[test]
    fn ring_wraps_around() {
        let s = shared(1, 4);
        let mut out = [0i16; 3];
        s.push(&[1, 2, 3], 3);
        s.render(&mut out, 0);
        s.push(&[4, 5, 6], 3); // wraps past the end of the 4-frame ring
        s.render(&mut out, 0);
        assert_eq!(out, [4, 5, 6]);
    }

    #[test]
    fn flush_floor_discards_queued_audio_without_resetting_counters() {
        let s = shared(1, 8);
        s.push(&[1, 2, 3], 3);
        s.flush_floor
            .store(s.write_frames.load(Ordering::Acquire), Ordering::Release);
        assert_eq!(s.buffered(), 0);
        s.push(&[9, 8], 2);
        assert_eq!(s.buffered(), 2);
        let mut out = [0i16; 2];
        s.render(&mut out, 0);
        assert_eq!(out, [9, 8]);
    }

    #[test]
    fn inactive_gate_outputs_silence_and_touches_nothing() {
        let s = shared(1, 8);
        s.push(&[5, 5], 2);
        s.active.store(false, Ordering::Release);
        let mut out = [1i16; 2];
        s.render(&mut out, 0);
        assert_eq!(out, [0, 0]);
        assert_eq!(s.played_frames.load(Ordering::Relaxed), 0);
        assert_eq!(s.buffered(), 2);
    }

    #[test]
    fn volume_scales_and_converts_to_f32() {
        let s = shared(1, 4);
        s.volume_bits
            .store(0.5f32.to_bits(), Ordering::Relaxed);
        s.push(&[16384], 1);
        let mut out = [0f32; 1];
        s.render(&mut out, 0);
        assert!((out[0] - 0.25).abs() < 1e-3, "got {}", out[0]);
    }

    #[test]
    fn render_updates_heartbeat_even_when_inactive() {
        let s = shared(1, 4);
        s.active.store(false, Ordering::Release);
        std::thread::sleep(Duration::from_millis(30));
        assert!(s.heartbeat_age_ms() >= 20);
        let mut out = [0i16; 1];
        s.render(&mut out, 0);
        assert!(s.heartbeat_age_ms() < 20);
    }

    fn backend_error(text: &str) -> cpal::StreamError {
        cpal::StreamError::BackendSpecific {
            err: cpal::BackendSpecificError {
                description: text.to_string(),
            },
        }
    }

    #[test]
    fn classifies_fatal_stream_errors() {
        assert!(is_fatal_stream_error(&cpal::StreamError::DeviceNotAvailable));
        assert!(is_fatal_stream_error(&backend_error(
            "ALSA function 'snd_pcm_poll_descriptors_revents' failed with error 'ENODEV: No such device'"
        )));
        assert!(is_fatal_stream_error(&backend_error("... 'EBADFD: File descriptor in bad state'")));
        assert!(!is_fatal_stream_error(&backend_error("... 'EPIPE: Broken pipe'")));
        assert!(!is_fatal_stream_error(&backend_error("something transient")));
    }

    #[test]
    fn error_burst_reports_device_lost_once() {
        let (tx, rx) = mpsc::channel();
        let mut handler = error_handler(tx, 7);
        for _ in 0..(ERROR_BURST_LIMIT + 10) {
            handler(backend_error("transient"));
        }
        let lost: Vec<_> = rx.try_iter().collect();
        assert_eq!(lost.len(), 1);
        assert!(matches!(lost[0], Command::DeviceLost(7)));
    }

    #[test]
    fn single_fatal_error_reports_immediately() {
        let (tx, rx) = mpsc::channel();
        let mut handler = error_handler(tx, 1);
        handler(backend_error("'ENODEV: No such device'"));
        assert!(matches!(rx.try_recv(), Ok(Command::DeviceLost(1))));
    }

    #[test]
    fn device_rank_orders_pipewire_pulse_default() {
        if cfg!(target_os = "linux") {
            assert!(device_rank("pipewire") < device_rank("pulse"));
            assert!(device_rank("pulse") < device_rank("default"));
            assert!(device_rank("default") < device_rank("sysdefault:CARD=PCH"));
            assert_eq!(device_rank("hw:CARD=PCH,DEV=0"), None);
            assert_eq!(device_rank("null"), None);
        }
    }

    #[test]
    fn buffer_policy_avoids_tiny_fixed_buffers_on_linux() {
        let supported = SupportedStreamConfig::new(
            2,
            SampleRate(48000),
            SupportedBufferSize::Range { min: 64, max: 8192 },
            SampleFormat::I16,
        );
        let default_only = buffer_size_attempts(&supported, None);
        if cfg!(target_os = "linux") {
            assert!(matches!(default_only.as_slice(), [BufferSize::Default]));
        } else {
            assert!(matches!(default_only[0], BufferSize::Fixed(1024)));
        }
        let explicit = buffer_size_attempts(&supported, Some(100_000));
        assert!(matches!(explicit[0], BufferSize::Fixed(8192))); // clamped to the range
        assert!(matches!(explicit.last(), Some(BufferSize::Default)));
    }
}