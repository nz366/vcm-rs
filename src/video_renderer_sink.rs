//! `media::VideoRendererSink`, inverted: the caller owns the clock and pushes
//! one frame at a time instead of the sink pulling through a RenderCallback.

use crate::perf::SinkPerfStats;
use crate::video_frame::VideoFrame;

pub trait VideoRendererSink {
    fn initialize(&mut self, coded_width: i32, coded_height: i32, error: &mut String) -> bool;
    fn render(&mut self, frame: &VideoFrame, error: &mut String) -> bool;

    fn perf_stats(&self) -> Option<SinkPerfStats> {
        None
    }

    fn reset_perf_stats(&mut self) {}
}
