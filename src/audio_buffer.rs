//! Decoded PCM, the pull-side analogue of `media::AudioBuffer`.

use crate::timestamp::{kNoTimestamp, Timestamp};

#[derive(Clone, Debug, Default)]
pub struct AudioBuffer {
    pub timestamp: Timestamp,
    pub duration: Timestamp,
    pub sample_rate: i32,
    pub channel_count: i32,
    /// Interleaved signed 16-bit samples.
    pub samples: Vec<i16>,
}

impl AudioBuffer {
    pub fn new() -> Self {
        Self {
            timestamp: kNoTimestamp,
            duration: 0,
            sample_rate: 0,
            channel_count: 0,
            samples: Vec::new(),
        }
    }

    pub fn frame_count(&self) -> i32 {
        if self.channel_count > 0 {
            (self.samples.len() / self.channel_count as usize) as i32
        } else {
            0
        }
    }

    pub fn empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn end_timestamp(&self) -> Timestamp {
        if self.timestamp == kNoTimestamp {
            kNoTimestamp
        } else {
            self.timestamp + self.duration
        }
    }
}
