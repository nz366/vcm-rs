//! Small formatting helpers shared by the C++ port and the player.

use std::ffi::CStr;
use std::os::raw::c_char;

use crate::ffi;
use crate::timestamp::{kMicrosecondsPerSecond, kNoTimestamp, Timestamp};

pub fn av_error_string(error: i32) -> String {
    let mut buffer = [0 as c_char; 128];
    let text = unsafe {
        if ffi::av_strerror(error, buffer.as_mut_ptr(), buffer.len()) < 0 {
            format!("error {error}")
        } else {
            CStr::from_ptr(buffer.as_ptr())
                .to_string_lossy()
                .into_owned()
        }
    };
    format!("{text} ({error})")
}

pub fn timestamp_to_string(timestamp: Timestamp) -> String {
    if timestamp == kNoTimestamp {
        return "none".to_string();
    }
    let negative = timestamp < 0;
    let magnitude = if negative { -timestamp } else { timestamp };
    format!(
        "{}{}.{:06}s",
        if negative { "-" } else { "" },
        magnitude / kMicrosecondsPerSecond,
        magnitude % kMicrosecondsPerSecond
    )
}
