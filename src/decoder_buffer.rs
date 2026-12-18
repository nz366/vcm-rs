//! One compressed unit, the pull-side analogue of `media::DecoderBuffer`.

use crate::timestamp::{kNoTimestamp, Timestamp};

#[derive(Clone, Debug, Default)]
pub struct DecoderBuffer {
    pub data: Vec<u8>,
    pub timestamp: Timestamp,
    pub duration: Timestamp,
    pub is_key_frame: bool,
    pub end_of_stream: bool,
}

impl DecoderBuffer {
    pub fn new() -> Self {
        Self {
            data: Vec::new(),
            timestamp: kNoTimestamp,
            duration: 0,
            is_key_frame: false,
            end_of_stream: false,
        }
    }

    pub fn size(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}
