//! `media::AudioRendererSink`, inverted: the caller pushes PCM into the sink.

use crate::audio_buffer::AudioBuffer;
use crate::timestamp::Timestamp;

/// A subset of `media::AudioParameters`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioParameters {
    pub sample_rate: i32,
    pub channel_count: i32,
}

pub trait AudioRendererSink {
    fn initialize(&mut self, params: &AudioParameters, error: &mut String) -> bool;

    fn sample_rate(&self) -> i32;
    fn channel_count(&self) -> i32;

    fn buffered_frames(&self) -> i32;
    fn capacity_frames(&self) -> i32;

    /// Pushes decoded PCM; false means the ring is full or the device failed.
    fn write(&mut self, buffer: &AudioBuffer, error: &mut String) -> bool;

    /// Timestamp of the first frame, used to anchor the clock.
    fn set_base_timestamp(&mut self, timestamp: Timestamp);

    /// `media::AudioClock::CurrentMediaTime()`: anchor plus frames played.
    fn current_media_time(&self) -> Timestamp;

    fn playing(&self) -> bool;

    fn start(&mut self);
    fn stop(&mut self);
    fn flush(&mut self);
    fn set_volume(&mut self, volume: f32);

    /// Frames the device had to fill with silence because the queue ran dry.
    fn underrun_frames(&self) -> i64;
}
