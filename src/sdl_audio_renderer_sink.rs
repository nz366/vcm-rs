//! SDL2 AudioRendererSink: an SPSC ring consumed by the device callback, with
//! the playback position exposed the way media::AudioClock does.
//!
//! Only compiled with the `sdl-audio` feature; cpal is the default sink.

use std::os::raw::{c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::audio_buffer::AudioBuffer;
use crate::audio_renderer_sink::{AudioParameters, AudioRendererSink};
use crate::ffi;
use crate::timestamp::Timestamp;

const kMinPrefillFrames: i32 = 512;
const kDeviceChunkFrames: i32 = 1024;

// SDL subsystem ownership is process-wide. A sink created while another sink
// has initialized audio must keep that initialization alive after the first
// sink is dropped.
static AUDIO_SUBSYSTEM: OnceLock<Mutex<(usize, bool)>> = OnceLock::new();

fn audio_subsystem_state() -> &'static Mutex<(usize, bool)> {
    AUDIO_SUBSYSTEM.get_or_init(|| Mutex::new((0, false)))
}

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
}

impl Default for Options {
    fn default() -> Self {
        Self {
            buffer_frames: 16384,
            volume: 1.0,
            start_paused: false,
        }
    }
}

pub struct SdlAudioRendererSink {
    device: ffi::SDL_AudioDeviceID,
    holds_audio_subsystem: bool,
    user_paused: bool,

    rate: i32,
    channels: i32,
    capacity_frames: i32,
    volume_bits: AtomicU32,

    ring: Vec<i16>,
    write_frames: AtomicU64,
    read_frames: AtomicU64,
    played_frames: AtomicU64,
    underrun_frames: AtomicI64,
    playing: AtomicBool,

    base_timestamp: Timestamp,
    anchor_ts: Timestamp,
    anchor_played: i64,

    resampled: Vec<i16>,
    mixed: Vec<i16>,
    converted: Vec<i16>,
    previous_frame: Vec<i16>,
    have_previous_frame: bool,
    resample_phase: f64,
}

impl SdlAudioRendererSink {
    pub fn create(options: &Options, error: &mut String) -> Option<Box<SdlAudioRendererSink>> {
        let mut sink = Box::new(SdlAudioRendererSink {
            device: 0,
            holds_audio_subsystem: false,
            user_paused: options.start_paused,
            rate: 0,
            channels: 0,
            capacity_frames: options.buffer_frames.max(1024),
            volume_bits: AtomicU32::new(options.volume.clamp(0.0, 1.0).to_bits()),
            ring: Vec::new(),
            write_frames: AtomicU64::new(0),
            read_frames: AtomicU64::new(0),
            played_frames: AtomicU64::new(0),
            underrun_frames: AtomicI64::new(0),
            playing: AtomicBool::new(false),
            base_timestamp: 0,
            anchor_ts: 0,
            anchor_played: 0,
            resampled: Vec::new(),
            mixed: Vec::new(),
            converted: Vec::new(),
            previous_frame: Vec::new(),
            have_previous_frame: false,
            resample_phase: 0.0,
        });

        let mut state = audio_subsystem_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.0 == 0 {
            unsafe {
                if ffi::SDL_WasInit(ffi::SDL_INIT_AUDIO) == 0 {
                    if ffi::SDL_InitSubSystem(ffi::SDL_INIT_AUDIO) != 0 {
                        *error = format!("SDL_InitSubSystem(AUDIO): {}", sdl_error());
                        return None;
                    }
                    state.1 = true;
                } else {
                    state.1 = false;
                }
            }
        }
        state.0 += 1;
        sink.holds_audio_subsystem = true;
        drop(state);
        Some(sink)
    }

    fn start_playback(&mut self) {
        if self.device == 0 {
            return;
        }
        // Keep the paused anchor. `Initialize`, `flush` and
        // `set_base_timestamp` have already placed it at the right position;
        // resetting it to `base_timestamp` here would rewind the clock on every
        // pause/resume and make video wait for audio to catch up again.
        if !self.playing.load(Ordering::Relaxed) {
            self.anchor_played = self.played_frames.load(Ordering::Relaxed) as i64;
            self.playing.store(true, Ordering::Relaxed);
        }
        unsafe { ffi::SDL_PauseAudioDevice(self.device, 0) };
    }

    fn push_frames(&mut self, samples: &[i16], frames: i32) {
        copy_to_ring(
            &mut self.ring,
            &self.write_frames,
            self.channels as usize,
            samples,
            frames as usize,
        );
    }

    /// Converts `input` to the device layout, reusing scratch buffers, and
    /// returns the resulting frame count.
    fn convert(&mut self, input: &[i16], frames: i32, in_channels: i32, in_rate: i32) -> usize {
        self.converted.clear();
        if frames <= 0 {
            return 0;
        }
        let device_channels = self.channels;
        let channels = device_channels as usize;
        if in_channels != device_channels {
            let mixed_len = frames as usize * channels;
            self.mixed.clear();
            self.mixed.reserve(mixed_len);
            // SAFETY: every element is overwritten by the mixing loop below.
            unsafe { self.mixed.set_len(mixed_len) };
            for i in 0..frames as usize {
                let src = &input[i * in_channels as usize..(i + 1) * in_channels as usize];
                let dst = &mut self.mixed[i * channels..(i + 1) * channels];
                if device_channels == 1 {
                    let sum: i32 = src.iter().map(|&s| s as i32).sum();
                    dst[0] = (sum / in_channels) as i16;
                } else if in_channels == 1 {
                    dst.fill(src[0]);
                } else {
                    for c in 0..channels {
                        dst[c] = if c < in_channels as usize { src[c] } else { 0 };
                    }
                }
            }
        }
        let source: &[i16] = if in_channels != device_channels {
            &self.mixed
        } else {
            input
        };

        let source_len = frames as usize * channels;
        if in_rate == self.rate || in_rate <= 0 {
            self.converted.extend_from_slice(&source[..source_len]);
            return frames as usize;
        }

        let step = in_rate as f64 / self.rate as f64;
        let extended_frames = frames as usize + 1;
        let resampled_len = extended_frames * channels;
        self.resampled.clear();
        self.resampled.reserve(resampled_len);
        // SAFETY: the copies and source slice below overwrite every element.
        unsafe { self.resampled.set_len(resampled_len) };
        if self.have_previous_frame {
            self.resampled[..channels].copy_from_slice(&self.previous_frame[..channels]);
        } else {
            self.resampled[..channels].copy_from_slice(&source[..channels]);
        }
        self.resampled[channels..channels + source_len]
            .copy_from_slice(&source[..source_len]);

        // Upper bound on output frames for this chunk, to keep the scratch
        // buffer from growing one push at a time.
        let output_bound = ((frames as f64 - self.resample_phase).max(0.0) / step).ceil() as usize
            + 1;
        self.converted.reserve(output_bound * channels);
        let mut position = self.resample_phase;
        while position < frames as f64 {
            let index = position as usize;
            let fraction = position - index as f64;
            let a = &self.resampled[index * channels..(index + 1) * channels];
            let b = &self.resampled[(index + 1) * channels..(index + 2) * channels];
            for c in 0..channels {
                let value = a[c] as f64 + (b[c] as f64 - a[c] as f64) * fraction;
                self.converted.push(value as i16);
            }
            position += step;
        }
        self.resample_phase = position - frames as f64;

        if self.previous_frame.len() < channels {
            self.previous_frame.resize(channels, 0);
        }
        self.previous_frame[..channels]
            .copy_from_slice(&source[source_len - channels..source_len]);
        self.have_previous_frame = true;
        self.converted.len() / channels
    }

    fn render_callback(&self, stream: *mut u8, length: c_int) {
        let channels = self.channels as usize;
        let frames_requested = length as usize / (channels * std::mem::size_of::<i16>());
        let out = stream as *mut i16;
        let capacity = self.capacity_frames as usize;

        let read = self.read_frames.load(Ordering::Acquire);
        let written = self.write_frames.load(Ordering::Acquire);
        let available = (written - read) as usize;
        let copy = frames_requested.min(available);

        let ring = self.ring.as_ptr();
        let mut index = (read as usize % capacity) * channels;
        unsafe {
            // Copy contiguous runs; the ring usually has no wrap at all.
            let mut done = 0usize;
            while done < copy {
                let frames_to_end = (capacity * channels - index) / channels;
                let chunk = (copy - done).min(frames_to_end);
                let samples = chunk * channels;
                ptr::copy_nonoverlapping(ring.add(index), out.add(done * channels), samples);
                done += chunk;
                index += samples;
                if index >= capacity * channels {
                    index = 0;
                }
            }
            self.read_frames
                .store(read + copy as u64, Ordering::Release);

            if copy < frames_requested {
                let silence = frames_requested - copy;
                ptr::write_bytes(out.add(copy * channels), 0, silence * channels);
                self.underrun_frames
                    .fetch_add(silence as i64, Ordering::Relaxed);
            }

            let volume = f32::from_bits(self.volume_bits.load(Ordering::Relaxed));
            if volume != 1.0 {
                let gain = (volume * 256.0) as i32;
                let total = frames_requested * channels;
                for i in 0..total {
                    *out.add(i) = ((*out.add(i) as i32 * gain) >> 8) as i16;
                }
            }
        }
        self.played_frames
            .fetch_add(frames_requested as u64, Ordering::Relaxed);
    }
}

impl AudioRendererSink for SdlAudioRendererSink {
    fn initialize(&mut self, params: &AudioParameters, error: &mut String) -> bool {
        if params.sample_rate <= 0 || params.channel_count <= 0 {
            *error = "audio renderer: invalid stream params".to_string();
            return false;
        }
        unsafe {
            if self.device != 0 {
                ffi::SDL_CloseAudioDevice(self.device);
                self.device = 0;
            }

            let mut want: ffi::SDL_AudioSpec = std::mem::zeroed();
            let mut have: ffi::SDL_AudioSpec = std::mem::zeroed();
            want.freq = params.sample_rate;
            want.format = ffi::AUDIO_S16SYS as u16;
            want.channels = params.channel_count.min(8) as u8;
            want.samples = kDeviceChunkFrames as u16;
            want.callback = Some(sdl_audio_callback);
            want.userdata = self as *mut SdlAudioRendererSink as *mut c_void;

            self.device = ffi::SDL_OpenAudioDevice(ptr::null(), 0, &want, &mut have, 0);
            if self.device == 0 {
                self.device = ffi::SDL_OpenAudioDevice(
                    ptr::null(),
                    0,
                    &want,
                    &mut have,
                    (ffi::SDL_AUDIO_ALLOW_FREQUENCY_CHANGE | ffi::SDL_AUDIO_ALLOW_CHANNELS_CHANGE)
                        as c_int,
                );
            }
            if self.device == 0 {
                *error = format!("SDL_OpenAudioDevice: {}", sdl_error());
                return false;
            }
            if have.format != ffi::AUDIO_S16SYS as u16 {
                *error = "SDL audio device did not accept S16".to_string();
                ffi::SDL_CloseAudioDevice(self.device);
                self.device = 0;
                return false;
            }

            self.rate = have.freq;
            self.channels = have.channels as i32;
            self.ring
                .resize(self.capacity_frames as usize * self.channels as usize, 0);
            self.ring.fill(0);
            self.write_frames.store(0, Ordering::Relaxed);
            self.read_frames.store(0, Ordering::Relaxed);
            self.played_frames.store(0, Ordering::Relaxed);
            self.underrun_frames.store(0, Ordering::Relaxed);
            self.playing.store(false, Ordering::Relaxed);
            self.anchor_played = 0;
            self.anchor_ts = self.base_timestamp;
            self.have_previous_frame = false;
            self.resample_phase = 0.0;
            self.previous_frame.clear();
            ffi::SDL_PauseAudioDevice(self.device, 1);
        }
        true
    }

    fn sample_rate(&self) -> i32 {
        self.rate
    }

    fn channel_count(&self) -> i32 {
        self.channels
    }

    fn buffered_frames(&self) -> i32 {
        let written = self.write_frames.load(Ordering::Acquire);
        let read = self.read_frames.load(Ordering::Acquire);
        (written - read) as i32
    }

    fn capacity_frames(&self) -> i32 {
        self.capacity_frames
    }

    fn write(&mut self, buffer: &AudioBuffer, error: &mut String) -> bool {
        if self.device == 0 {
            *error = "audio renderer: device is not configured".to_string();
            return false;
        }
        if buffer.empty() {
            return true;
        }
        let native = buffer.channel_count == self.channels
            && (buffer.sample_rate == self.rate || buffer.sample_rate <= 0);
        let frames = if native {
            buffer.frame_count().max(0) as usize
        } else {
            self.convert(
                &buffer.samples,
                buffer.frame_count(),
                buffer.channel_count,
                buffer.sample_rate,
            )
        };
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

        if native {
            self.push_frames(&buffer.samples, frames as i32);
        } else {
            copy_to_ring(
                &mut self.ring,
                &self.write_frames,
                self.channels as usize,
                &self.converted,
                frames,
            );
        }
        if !self.playing.load(Ordering::Relaxed)
            && !self.user_paused
            && self.buffered_frames() >= kMinPrefillFrames.min(self.capacity_frames / 4)
        {
            self.start_playback();
        }
        true
    }

    fn set_base_timestamp(&mut self, timestamp: Timestamp) {
        self.base_timestamp = timestamp;
        if !self.playing.load(Ordering::Relaxed) {
            self.anchor_ts = timestamp;
            self.anchor_played = self.played_frames.load(Ordering::Relaxed) as i64;
        }
    }

    fn current_media_time(&self) -> Timestamp {
        if !self.playing.load(Ordering::Relaxed) {
            return self.anchor_ts;
        }
        let played = self.played_frames.load(Ordering::Relaxed) as i64;
        self.anchor_ts + frames_to_microseconds(played - self.anchor_played, self.rate)
    }

    fn playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    fn start(&mut self) {
        self.user_paused = false;
        if self.device != 0 && self.buffered_frames() > 0 {
            self.start_playback();
        }
    }

    fn stop(&mut self) {
        self.user_paused = true;
        if self.playing.load(Ordering::Relaxed) {
            self.anchor_ts = self.current_media_time();
            self.anchor_played = self.played_frames.load(Ordering::Relaxed) as i64;
            self.playing.store(false, Ordering::Relaxed);
        }
        if self.device != 0 {
            unsafe { ffi::SDL_PauseAudioDevice(self.device, 1) };
        }
    }

    fn flush(&mut self) {
        if self.device != 0 {
            unsafe { ffi::SDL_PauseAudioDevice(self.device, 1) };
        }
        self.write_frames.store(0, Ordering::Relaxed);
        self.read_frames.store(0, Ordering::Relaxed);
        self.played_frames.store(0, Ordering::Relaxed);
        self.anchor_played = 0;
        self.anchor_ts = self.base_timestamp;
        self.playing.store(false, Ordering::Relaxed);
        self.have_previous_frame = false;
        self.resample_phase = 0.0;
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    fn underrun_frames(&self) -> i64 {
        self.underrun_frames.load(Ordering::Relaxed)
    }
}

impl Drop for SdlAudioRendererSink {
    fn drop(&mut self) {
        unsafe {
            if self.device != 0 {
                ffi::SDL_CloseAudioDevice(self.device);
            }
        }
        if self.holds_audio_subsystem {
            let mut state = audio_subsystem_state()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.0 -= 1;
            if state.0 == 0 {
                if state.1 {
                    unsafe { ffi::SDL_QuitSubSystem(ffi::SDL_INIT_AUDIO) };
                }
                state.1 = false;
            }
        }
    }
}

fn copy_to_ring(
    ring: &mut [i16],
    write_frames: &AtomicU64,
    channels: usize,
    samples: &[i16],
    frames: usize,
) {
    if frames == 0 || channels == 0 {
        return;
    }
    let written = write_frames.load(Ordering::Relaxed);
    let capacity = ring.len() / channels;
    let mut index = (written as usize % capacity) * channels;
    let mut remaining = frames;
    let mut source = &samples[..frames * channels];
    while remaining > 0 {
        let frames_to_end = (ring.len() - index) / channels;
        let chunk = remaining.min(frames_to_end);
        let samples_count = chunk * channels;
        ring[index..index + samples_count].copy_from_slice(&source[..samples_count]);
        source = &source[samples_count..];
        index += samples_count;
        if index >= ring.len() {
            index = 0;
        }
        remaining -= chunk;
    }
    write_frames.store(written + frames as u64, Ordering::Release);
}

unsafe extern "C" fn sdl_audio_callback(userdata: *mut c_void, stream: *mut u8, length: c_int) {
    let sink = &*(userdata as *const SdlAudioRendererSink);
    sink.render_callback(stream, length);
}

fn sdl_error() -> String {
    unsafe {
        let error = ffi::SDL_GetError();
        if error.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(error)
                .to_string_lossy()
                .into_owned()
        }
    }
}
