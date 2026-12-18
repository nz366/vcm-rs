//! Microsecond timestamps on the stream timeline, as in Chromium `media::`.

pub type Timestamp = i64;

pub const kNoTimestamp: Timestamp = i64::MIN;
pub const kMicrosecondsPerSecond: Timestamp = 1_000_000;

#[inline]
pub fn seconds_to_timestamp(seconds: f64) -> Timestamp {
    (seconds * kMicrosecondsPerSecond as f64) as Timestamp
}

#[inline]
pub fn timestamp_to_seconds(timestamp: Timestamp) -> f64 {
    timestamp as f64 / kMicrosecondsPerSecond as f64
}
