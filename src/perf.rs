//! Lightweight, zero-allocation performance metrics and latency statistics.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::ffi;
use crate::logging::timestamp_to_string;
use crate::timestamp::{kNoTimestamp, Timestamp};

const HIST_SUB_BITS: u32 = 2;
const HIST_SUB_BUCKETS: usize = 1 << HIST_SUB_BITS; // 4
const HIST_MAX_BIT: u32 = 36; // covers up to ~137s in nanoseconds
const HIST_BUCKETS: usize =
    HIST_SUB_BUCKETS + ((HIST_MAX_BIT - HIST_SUB_BITS) as usize + 1) * HIST_SUB_BUCKETS;

/// Running duration statistics with exact min/max/mean/stddev (Welford) and a
/// fixed-size log2 sub-bucket histogram for zero-allocation percentiles.
#[derive(Clone, Debug)]
pub struct TimingStats {
    count: u64,
    total_ns: u128,
    min_ns: u64,
    max_ns: u64,
    last_ns: u64,
    mean_ns: f64,
    m2_ns: f64,
    buckets: [u64; HIST_BUCKETS],
}

impl Default for TimingStats {
    fn default() -> Self {
        Self::new()
    }
}

impl TimingStats {
    pub const fn new() -> Self {
        Self {
            count: 0,
            total_ns: 0,
            min_ns: u64::MAX,
            max_ns: 0,
            last_ns: 0,
            mean_ns: 0.0,
            m2_ns: 0.0,
            buckets: [0; HIST_BUCKETS],
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    #[inline]
    pub fn record(&mut self, duration: Duration) {
        let ns = duration.as_nanos().min(u64::MAX as u128) as u64;
        self.record_ns(ns);
    }

    #[inline]
    pub fn record_ns(&mut self, ns: u64) {
        self.count += 1;
        self.total_ns += ns as u128;
        if ns < self.min_ns {
            self.min_ns = ns;
        }
        if ns > self.max_ns {
            self.max_ns = ns;
        }
        self.last_ns = ns;

        let n = self.count as f64;
        let x = ns as f64;
        let delta = x - self.mean_ns;
        self.mean_ns += delta / n;
        let delta2 = x - self.mean_ns;
        self.m2_ns += delta * delta2;

        let bucket = Self::bucket_for(ns);
        self.buckets[bucket] += 1;
    }

    #[inline]
    fn bucket_for(ns: u64) -> usize {
        if ns < HIST_SUB_BUCKETS as u64 {
            return ns as usize;
        }
        let bit = 63 - ns.leading_zeros();
        if bit > HIST_MAX_BIT {
            return HIST_BUCKETS - 1;
        }
        let shift = bit - HIST_SUB_BITS;
        let sub = ((ns >> shift) as usize) & (HIST_SUB_BUCKETS - 1);
        HIST_SUB_BUCKETS + (bit - HIST_SUB_BITS) as usize * HIST_SUB_BUCKETS + sub
    }

    fn bucket_bounds(idx: usize) -> (u64, u64) {
        if idx < HIST_SUB_BUCKETS {
            let v = idx as u64;
            return (v, v);
        }
        let rel = idx - HIST_SUB_BUCKETS;
        let bit = (rel / HIST_SUB_BUCKETS) as u32 + HIST_SUB_BITS;
        let sub = (rel % HIST_SUB_BUCKETS) as u64;
        let shift = bit - HIST_SUB_BITS;
        let step = 1u64 << shift;
        let low = (1u64 << bit) | (sub << shift);
        let high = low + step - 1;
        (low, high)
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn total(&self) -> Duration {
        let clamped = self.total_ns.min(u64::MAX as u128) as u64;
        Duration::from_nanos(clamped)
    }

    pub fn total_secs_f64(&self) -> f64 {
        self.total_ns as f64 / 1_000_000_000.0
    }

    pub fn min(&self) -> Duration {
        if self.count == 0 {
            Duration::ZERO
        } else {
            Duration::from_nanos(self.min_ns)
        }
    }

    pub fn max(&self) -> Duration {
        Duration::from_nanos(self.max_ns)
    }

    pub fn last(&self) -> Duration {
        Duration::from_nanos(self.last_ns)
    }

    pub fn mean(&self) -> Duration {
        if self.count == 0 {
            Duration::ZERO
        } else {
            Duration::from_nanos(self.mean_ns.round() as u64)
        }
    }

    pub fn stddev(&self) -> Duration {
        if self.count < 2 {
            Duration::ZERO
        } else {
            let var = (self.m2_ns / (self.count - 1) as f64).max(0.0);
            Duration::from_nanos(var.sqrt().round() as u64)
        }
    }

    pub fn percentile(&self, p: f64) -> Duration {
        if self.count == 0 {
            return Duration::ZERO;
        }
        let p = p.clamp(0.0, 1.0);
        if p <= 0.0 {
            return self.min();
        }
        if p >= 1.0 {
            return self.max();
        }
        let target = p * self.count as f64;
        let mut cumulative = 0u64;
        for (idx, &bucket_count) in self.buckets.iter().enumerate() {
            if bucket_count == 0 {
                continue;
            }
            let next = cumulative + bucket_count;
            if next as f64 >= target {
                let (low, high) = Self::bucket_bounds(idx);
                let low = low.max(self.min_ns);
                let high = high.min(self.max_ns).max(low);
                let frac = ((target - cumulative as f64) / bucket_count as f64).clamp(0.0, 1.0);
                let est = low as f64 + (high - low) as f64 * frac;
                return Duration::from_nanos(est.round() as u64);
            }
            cumulative = next;
        }
        self.max()
    }

    pub fn min_ms(&self) -> f64 {
        self.min().as_secs_f64() * 1000.0
    }

    pub fn max_ms(&self) -> f64 {
        self.max().as_secs_f64() * 1000.0
    }

    pub fn mean_ms(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.mean_ns / 1_000_000.0
        }
    }

    pub fn mean_us(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.mean_ns / 1_000.0
        }
    }

    pub fn stddev_ms(&self) -> f64 {
        self.stddev().as_secs_f64() * 1000.0
    }

    pub fn p50_ms(&self) -> f64 {
        self.percentile(0.50).as_secs_f64() * 1000.0
    }

    pub fn p95_ms(&self) -> f64 {
        self.percentile(0.95).as_secs_f64() * 1000.0
    }

    pub fn p99_ms(&self) -> f64 {
        self.percentile(0.99).as_secs_f64() * 1000.0
    }

    pub fn rate_per_sec(&self) -> f64 {
        let secs = self.total_secs_f64();
        if secs > 0.0 {
            self.count as f64 / secs
        } else {
            0.0
        }
    }
}

/// Signed A/V drift tracking (in microseconds on the media timeline).
#[derive(Clone, Debug)]
pub struct DriftStats {
    count: u64,
    min_us: Timestamp,
    max_us: Timestamp,
    last_us: Timestamp,
    sum_us: i128,
    sum_abs_us: u128,
}

impl Default for DriftStats {
    fn default() -> Self {
        Self::new()
    }
}

impl DriftStats {
    pub const fn new() -> Self {
        Self {
            count: 0,
            min_us: i64::MAX,
            max_us: i64::MIN,
            last_us: 0,
            sum_us: 0,
            sum_abs_us: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    #[inline]
    pub fn record(&mut self, drift_us: Timestamp) {
        self.count += 1;
        if drift_us < self.min_us {
            self.min_us = drift_us;
        }
        if drift_us > self.max_us {
            self.max_us = drift_us;
        }
        self.last_us = drift_us;
        self.sum_us += drift_us as i128;
        self.sum_abs_us += drift_us.unsigned_abs() as u128;
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn last_ms(&self) -> f64 {
        self.last_us as f64 / 1000.0
    }

    pub fn min_ms(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.min_us as f64 / 1000.0
        }
    }

    pub fn max_ms(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.max_us as f64 / 1000.0
        }
    }

    pub fn mean_ms(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            (self.sum_us as f64 / self.count as f64) / 1000.0
        }
    }

    pub fn mean_abs_ms(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            (self.sum_abs_us as f64 / self.count as f64) / 1000.0
        }
    }
}

/// Breakdown of work inside a `VideoRendererSink`.
#[derive(Clone, Debug, Default)]
pub struct SinkPerfStats {
    pub convert: TimingStats,
    pub upload: TimingStats,
    pub present: TimingStats,
    pub readback: TimingStats,
    pub direct_yuv_frames: u64,
    pub converted_frames: u64,
}

impl SinkPerfStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }
}

/// Identifies which renderer stage is being timed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerfStage {
    Advance,
    VideoDemux,
    VideoDecode,
    VideoRender,
    AudioDemux,
    AudioDecode,
    AudioWrite,
    PacingWait,
    FrameInterval,
    Seek,
}

/// A running measurement started by a [`PerfRecorder`].
///
/// When collection is disabled the timer is `disabled()`: starting and reading
/// it never touches the clock and always yields zero.
#[derive(Clone, Copy, Debug)]
pub struct PerfTimer(Option<Instant>);

impl PerfTimer {
    pub const fn disabled() -> Self {
        Self(None)
    }

    pub fn start() -> Self {
        Self(Some(Instant::now()))
    }

    pub fn elapsed(&self) -> Duration {
        self.0
            .map_or(Duration::ZERO, |start| start.elapsed())
    }
}

/// Receives stage timings and provides snapshots of them.
///
/// A renderer selects one implementation at initialization: the no-op recorder
/// reads no clocks and updates no statistics, while the collecting recorder
/// maintains a [`PerfMetrics`] value.
pub trait PerfRecorder {
    fn is_enabled(&self) -> bool;

    /// Starts a timed operation when collection is enabled.
    fn start_timer(&self) -> PerfTimer;

    /// Runs `work` and records its elapsed time under `stage`.
    fn measure(&mut self, stage: PerfStage, work: &mut dyn FnMut());

    /// Runs `work` and adds its elapsed time to an accumulator for a stage
    /// whose work is split across several calls before one sample is recorded.
    fn measure_accumulate(&mut self, accum: &mut Duration, work: &mut dyn FnMut());

    /// Records a previously accumulated duration as one sample.
    fn record_accumulated(&mut self, stage: PerfStage, elapsed: Duration);

    /// Records elapsed time from a timer started with [`Self::start_timer`].
    fn record_elapsed(&mut self, stage: PerfStage, timer: &PerfTimer);

    /// Records the interval since the previous frame, then stores the current
    /// instant in `last`.
    fn record_frame_interval(&mut self, last: &mut Option<Instant>);

    /// Records signed A/V drift for the current frame.
    fn record_av_drift(&mut self, drift_us: Timestamp);

    /// Records how long renderer initialization took.
    fn set_init_time(&mut self, elapsed: Duration);

    /// Returns the accumulated metrics. With collection disabled the stage
    /// statistics are empty.
    fn snapshot(&self) -> PerfMetrics;

    /// Clears accumulated timings while preserving initialization time.
    fn reset(&mut self);
}

/// Recorder used when performance collection is disabled.
pub struct NoopPerfRecorder;

impl NoopPerfRecorder {
    pub const fn new() -> Self {
        Self
    }
}

impl Default for NoopPerfRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl PerfRecorder for NoopPerfRecorder {
    fn is_enabled(&self) -> bool {
        false
    }

    fn start_timer(&self) -> PerfTimer {
        PerfTimer::disabled()
    }

    fn measure(&mut self, _stage: PerfStage, work: &mut dyn FnMut()) {
        work();
    }

    fn measure_accumulate(&mut self, _accum: &mut Duration, work: &mut dyn FnMut()) {
        work();
    }

    fn record_accumulated(&mut self, _stage: PerfStage, _elapsed: Duration) {}

    fn record_elapsed(&mut self, _stage: PerfStage, _timer: &PerfTimer) {}

    fn record_frame_interval(&mut self, _last: &mut Option<Instant>) {}

    fn record_av_drift(&mut self, _drift_us: Timestamp) {}

    fn set_init_time(&mut self, _elapsed: Duration) {}

    fn snapshot(&self) -> PerfMetrics {
        PerfMetrics::new()
    }

    fn reset(&mut self) {}
}

/// Recorder that measures work and maintains [`PerfMetrics`].
pub struct CollectingPerfRecorder {
    metrics: PerfMetrics,
}

impl CollectingPerfRecorder {
    pub fn new() -> Self {
        Self {
            metrics: PerfMetrics::new(),
        }
    }

    fn stage_mut(&mut self, stage: PerfStage) -> &mut TimingStats {
        match stage {
            PerfStage::Advance => &mut self.metrics.advance,
            PerfStage::VideoDemux => &mut self.metrics.video_demux,
            PerfStage::VideoDecode => &mut self.metrics.video_decode,
            PerfStage::VideoRender => &mut self.metrics.video_render,
            PerfStage::AudioDemux => &mut self.metrics.audio_demux,
            PerfStage::AudioDecode => &mut self.metrics.audio_decode,
            PerfStage::AudioWrite => &mut self.metrics.audio_write,
            PerfStage::PacingWait => &mut self.metrics.pacing_wait,
            PerfStage::FrameInterval => &mut self.metrics.frame_interval,
            PerfStage::Seek => &mut self.metrics.seek,
        }
    }
}

impl Default for CollectingPerfRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl PerfRecorder for CollectingPerfRecorder {
    fn is_enabled(&self) -> bool {
        true
    }

    fn start_timer(&self) -> PerfTimer {
        PerfTimer::start()
    }

    fn measure(&mut self, stage: PerfStage, work: &mut dyn FnMut()) {
        let start = Instant::now();
        work();
        self.stage_mut(stage).record(start.elapsed());
    }

    fn measure_accumulate(&mut self, accum: &mut Duration, work: &mut dyn FnMut()) {
        let start = Instant::now();
        work();
        *accum += start.elapsed();
    }

    fn record_accumulated(&mut self, stage: PerfStage, elapsed: Duration) {
        self.stage_mut(stage).record(elapsed);
    }

    fn record_elapsed(&mut self, stage: PerfStage, timer: &PerfTimer) {
        self.stage_mut(stage).record(timer.elapsed());
    }

    fn record_frame_interval(&mut self, last: &mut Option<Instant>) {
        let now = Instant::now();
        if let Some(prev) = *last {
            self.metrics.frame_interval.record(now.duration_since(prev));
        }
        *last = Some(now);
    }

    fn record_av_drift(&mut self, drift_us: Timestamp) {
        self.metrics.av_drift.record(drift_us);
    }

    fn set_init_time(&mut self, elapsed: Duration) {
        self.metrics.init_time = elapsed;
    }

    fn snapshot(&self) -> PerfMetrics {
        self.metrics.clone()
    }

    fn reset(&mut self) {
        let init_time = self.metrics.init_time;
        self.metrics = PerfMetrics::new();
        self.metrics.init_time = init_time;
    }
}

/// Selects whether a `VideoRendererSink` records its internal timings.
pub trait SinkPerfRecorder {
    fn start_timer(&self) -> PerfTimer;
    fn record_convert(&mut self, timer: &PerfTimer);
    fn record_upload(&mut self, timer: &PerfTimer);
    fn record_present(&mut self, timer: &PerfTimer);
    fn record_readback(&mut self, timer: &PerfTimer);
    fn record_direct_yuv(&mut self);
    fn record_converted(&mut self);
    fn snapshot(&self) -> Option<SinkPerfStats>;
    fn reset(&mut self);
}

/// Sink recorder used when performance collection is disabled.
pub struct NoopSinkPerfRecorder;

impl NoopSinkPerfRecorder {
    pub const fn new() -> Self {
        Self
    }
}

impl Default for NoopSinkPerfRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl SinkPerfRecorder for NoopSinkPerfRecorder {
    fn start_timer(&self) -> PerfTimer {
        PerfTimer::disabled()
    }

    fn record_convert(&mut self, _timer: &PerfTimer) {}

    fn record_upload(&mut self, _timer: &PerfTimer) {}

    fn record_present(&mut self, _timer: &PerfTimer) {}

    fn record_readback(&mut self, _timer: &PerfTimer) {}

    fn record_direct_yuv(&mut self) {}

    fn record_converted(&mut self) {}

    fn snapshot(&self) -> Option<SinkPerfStats> {
        Some(SinkPerfStats::new())
    }

    fn reset(&mut self) {}
}

/// Sink recorder that measures work and maintains [`SinkPerfStats`].
pub struct CollectingSinkPerfRecorder {
    stats: SinkPerfStats,
}

impl CollectingSinkPerfRecorder {
    pub fn new() -> Self {
        Self {
            stats: SinkPerfStats::new(),
        }
    }
}

impl Default for CollectingSinkPerfRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl SinkPerfRecorder for CollectingSinkPerfRecorder {
    fn start_timer(&self) -> PerfTimer {
        PerfTimer::start()
    }

    fn record_convert(&mut self, timer: &PerfTimer) {
        self.stats.convert.record(timer.elapsed());
    }

    fn record_upload(&mut self, timer: &PerfTimer) {
        self.stats.upload.record(timer.elapsed());
    }

    fn record_present(&mut self, timer: &PerfTimer) {
        self.stats.present.record(timer.elapsed());
    }

    fn record_readback(&mut self, timer: &PerfTimer) {
        self.stats.readback.record(timer.elapsed());
    }

    fn record_direct_yuv(&mut self) {
        self.stats.direct_yuv_frames += 1;
    }

    fn record_converted(&mut self) {
        self.stats.converted_frames += 1;
    }

    fn snapshot(&self) -> Option<SinkPerfStats> {
        Some(self.stats.clone())
    }

    fn reset(&mut self) {
        self.stats.reset();
    }
}

/// Point-in-time OS resource usage snapshot for the current process.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceSnapshot {
    pub user_cpu: Duration,
    pub sys_cpu: Duration,
    pub rss_bytes: u64,
    pub peak_rss_bytes: u64,
    pub minor_faults: u64,
    pub major_faults: u64,
    pub voluntary_ctxt_switches: u64,
    pub involuntary_ctxt_switches: u64,
    pub threads: u32,
}

impl ResourceSnapshot {
    pub fn capture() -> Self {
        let mut snap = Self::default();
        #[cfg(unix)]
        unsafe {
            let mut usage: ffi::rusage = std::mem::zeroed();
            if ffi::getrusage(ffi::RUSAGE_SELF as ffi::c_int, &mut usage) == 0 {
                snap.user_cpu = timeval_to_duration(usage.ru_utime);
                snap.sys_cpu = timeval_to_duration(usage.ru_stime);
            }
        }
        #[cfg(target_os = "linux")]
        {
            if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
                for line in status.lines() {
                    if let Some(val) = line.strip_prefix("VmRSS:") {
                        if let Some(kib) = parse_proc_u64(val) {
                            snap.rss_bytes = kib.saturating_mul(1024);
                        }
                    } else if let Some(val) = line.strip_prefix("VmHWM:") {
                        if let Some(kib) = parse_proc_u64(val) {
                            snap.peak_rss_bytes = snap.peak_rss_bytes.max(kib.saturating_mul(1024));
                        }
                    } else if let Some(val) = line.strip_prefix("Threads:") {
                        if let Some(threads) = parse_proc_u64(val) {
                            snap.threads = threads as u32;
                        }
                    } else if let Some(val) = line.strip_prefix("voluntary_ctxt_switches:") {
                        if let Some(v) = parse_proc_u64(val) {
                            snap.voluntary_ctxt_switches = v;
                        }
                    } else if let Some(val) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
                        if let Some(v) = parse_proc_u64(val) {
                            snap.involuntary_ctxt_switches = v;
                        }
                    }
                }
            }
            if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
                if let Some(after_comm) = stat.rfind(')') {
                    let fields: Vec<&str> = stat[after_comm + 1..].split_whitespace().collect();
                    // Fields after "(comm)": state(0), ppid(1), pgrp(2), session(3), tty(4),
                    // tpgid(5), flags(6), minflt(7), cminflt(8), majflt(9), cmajflt(10).
                    if let Some(minflt) = fields.get(7).and_then(|s| s.parse::<u64>().ok()) {
                        snap.minor_faults = minflt;
                    }
                    if let Some(majflt) = fields.get(9).and_then(|s| s.parse::<u64>().ok()) {
                        snap.major_faults = majflt;
                    }
                }
            }
        }
        if snap.rss_bytes == 0 {
            snap.rss_bytes = snap.peak_rss_bytes;
        }
        snap
    }

    pub fn total_cpu(&self) -> Duration {
        self.user_cpu + self.sys_cpu
    }
}

#[cfg(unix)]
fn timeval_to_duration(tv: ffi::timeval) -> Duration {
    let secs = tv.tv_sec.max(0) as u64;
    let micros = tv.tv_usec.max(0) as u32;
    Duration::new(secs, micros.saturating_mul(1000))
}

#[cfg(target_os = "linux")]
fn parse_proc_u64(value: &str) -> Option<u64> {
    value.split_whitespace().next()?.parse::<u64>().ok()
}

fn format_hud_clock(ts: Timestamp) -> String {
    if ts == kNoTimestamp || ts < 0 {
        return "--:--".to_string();
    }
    let tenths = (ts as f64 / 100_000.0).round() as u64;
    format!("{:02}:{:02}.{}", tenths / 600, (tenths / 10) % 60, tenths % 10)
}

/// Process resource delta between two `ResourceSnapshot` measurements.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceUsage {
    pub wall_time: Duration,
    pub user_cpu: Duration,
    pub sys_cpu: Duration,
    pub rss_bytes: u64,
    pub peak_rss_bytes: u64,
    pub rss_delta_bytes: i64,
    pub minor_faults: u64,
    pub major_faults: u64,
    pub voluntary_ctxt_switches: u64,
    pub involuntary_ctxt_switches: u64,
    pub threads: u32,
}

impl ResourceUsage {
    pub fn between(start: &ResourceSnapshot, end: &ResourceSnapshot, wall_time: Duration) -> Self {
        Self {
            wall_time,
            user_cpu: end.user_cpu.saturating_sub(start.user_cpu),
            sys_cpu: end.sys_cpu.saturating_sub(start.sys_cpu),
            rss_bytes: end.rss_bytes,
            peak_rss_bytes: end.peak_rss_bytes,
            rss_delta_bytes: end.rss_bytes as i64 - start.rss_bytes as i64,
            minor_faults: end.minor_faults.saturating_sub(start.minor_faults),
            major_faults: end.major_faults.saturating_sub(start.major_faults),
            voluntary_ctxt_switches: end
                .voluntary_ctxt_switches
                .saturating_sub(start.voluntary_ctxt_switches),
            involuntary_ctxt_switches: end
                .involuntary_ctxt_switches
                .saturating_sub(start.involuntary_ctxt_switches),
            threads: end.threads,
        }
    }

    pub fn total_cpu(&self) -> Duration {
        self.user_cpu + self.sys_cpu
    }

    pub fn cpu_percent(&self) -> f64 {
        let wall = self.wall_time.as_secs_f64();
        if wall > 0.0 {
            (self.total_cpu().as_secs_f64() / wall) * 100.0
        } else {
            0.0
        }
    }

    pub fn rss_mib(&self) -> f64 {
        self.rss_bytes as f64 / (1024.0 * 1024.0)
    }

    pub fn peak_rss_mib(&self) -> f64 {
        self.peak_rss_bytes as f64 / (1024.0 * 1024.0)
    }

    pub fn rss_delta_mib(&self) -> f64 {
        self.rss_delta_bytes as f64 / (1024.0 * 1024.0)
    }

    pub fn total_ctxt_switches(&self) -> u64 {
        self.voluntary_ctxt_switches + self.involuntary_ctxt_switches
    }
}

/// Comprehensive performance snapshot from `VCMRenderer`.
#[derive(Clone, Debug, Default)]
pub struct PerfMetrics {
    pub wall_time: Duration,
    pub init_time: Duration,

    pub rendered_frames: i32,
    pub decoded_frames: i32,
    pub dropped_frames: i32,
    pub skipped_frames: i32,
    pub decoded_audio_frames: i32,
    pub audio_underruns: i64,

    pub video_packets: u64,
    pub video_bytes: u64,
    pub audio_packets: u64,
    pub audio_bytes: u64,

    pub media_duration: Timestamp,
    pub media_time: Timestamp,
    pub audio_time: Timestamp,

    pub advance: TimingStats,
    pub video_demux: TimingStats,
    pub video_decode: TimingStats,
    pub video_render: TimingStats,
    pub audio_demux: TimingStats,
    pub audio_decode: TimingStats,
    pub audio_write: TimingStats,
    pub pacing_wait: TimingStats,
    pub frame_interval: TimingStats,
    pub seek: TimingStats,

    pub av_drift: DriftStats,
    pub video_sink: Option<SinkPerfStats>,
    pub resources: Option<ResourceUsage>,
}

impl PerfMetrics {
    pub fn new() -> Self {
        Self {
            media_time: kNoTimestamp,
            audio_time: kNoTimestamp,
            ..Self::default()
        }
    }

    pub fn effective_fps(&self) -> f64 {
        let secs = self.wall_time.as_secs_f64();
        if secs > 0.0 && self.rendered_frames > 0 {
            self.rendered_frames as f64 / secs
        } else {
            0.0
        }
    }

    pub fn decode_fps(&self) -> f64 {
        self.video_decode.rate_per_sec()
    }

    pub fn drop_rate(&self) -> f64 {
        let total = self.rendered_frames.max(0) as u64 + self.dropped_frames.max(0) as u64;
        if total == 0 {
            0.0
        } else {
            self.dropped_frames.max(0) as f64 / total as f64
        }
    }

    pub fn video_bitrate_kbps(&self) -> f64 {
        if self.media_time > 0 {
            (self.video_bytes as f64 * 8.0) / (self.media_time as f64 / 1000.0)
        } else {
            0.0
        }
    }

    pub fn audio_bitrate_kbps(&self) -> f64 {
        if self.audio_time > 0 && self.audio_time != kNoTimestamp {
            (self.audio_bytes as f64 * 8.0) / (self.audio_time as f64 / 1000.0)
        } else if self.media_time > 0 {
            (self.audio_bytes as f64 * 8.0) / (self.media_time as f64 / 1000.0)
        } else {
            0.0
        }
    }

    /// Compact multi-line snapshot intended for an on-screen overlay.
    /// Kept to plain ASCII uppercase-friendly text so the built-in bitmap font
    /// in the SDL sink can draw it without any font dependency.
    pub fn format_hud(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "VCM PERF");
        let _ = writeln!(
            out,
            "FPS {:.1}  DECODE {:.1}  DROP {:.1}%",
            self.effective_fps(),
            self.decode_fps(),
            self.drop_rate() * 100.0,
        );
        let _ = writeln!(
            out,
            "FRAMES {} RENDER  {} DEC  {} DROP  {} SKIP",
            self.rendered_frames,
            self.decoded_frames,
            self.dropped_frames,
            self.skipped_frames,
        );
        let _ = writeln!(
            out,
            "TIME {} / {}  AUDIO {}",
            format_hud_clock(self.media_time),
            format_hud_clock(self.media_duration),
            format_hud_clock(self.audio_time),
        );
        let _ = writeln!(
            out,
            "AV DRIFT {:+.1} MS  MEAN {:+.1}  ABS {:.1}  MAX {:.1}",
            self.av_drift.last_ms(),
            self.av_drift.mean_ms(),
            self.av_drift.mean_abs_ms(),
            self.av_drift.max_ms(),
        );
        let _ = writeln!(
            out,
            "UNDERRUNS {}  AUDIO FRAMES {}",
            self.audio_underruns, self.decoded_audio_frames,
        );
        let _ = writeln!(out, "STAGE MEAN/P99 MS");
        let _ = writeln!(
            out,
            " ADV {:.2}/{:.2}  VDEMUX {:.2}/{:.2}  VDEC {:.2}/{:.2}",
            self.advance.mean_ms(),
            self.advance.p99_ms(),
            self.video_demux.mean_ms(),
            self.video_demux.p99_ms(),
            self.video_decode.mean_ms(),
            self.video_decode.p99_ms(),
        );
        let _ = writeln!(
            out,
            " VRENDER {:.2}/{:.2}  ADEMUX {:.2}/{:.2}  ADEC {:.2}/{:.2}",
            self.video_render.mean_ms(),
            self.video_render.p99_ms(),
            self.audio_demux.mean_ms(),
            self.audio_demux.p99_ms(),
            self.audio_decode.mean_ms(),
            self.audio_decode.p99_ms(),
        );
        let _ = writeln!(
            out,
            " AWRITE {:.2}/{:.2}  PACE {:.2}/{:.2}",
            self.audio_write.mean_ms(),
            self.audio_write.p99_ms(),
            self.pacing_wait.mean_ms(),
            self.pacing_wait.p99_ms(),
        );
        if let Some(sink) = &self.video_sink {
            let _ = writeln!(
                out,
                " SINK CONV {:.2}/{:.2}  UPLOAD {:.2}/{:.2}  PRESENT {:.2}/{:.2}",
                sink.convert.mean_ms(),
                sink.convert.p99_ms(),
                sink.upload.mean_ms(),
                sink.upload.p99_ms(),
                sink.present.mean_ms(),
                sink.present.p99_ms(),
            );
        }
        if let Some(res) = &self.resources {
            let _ = writeln!(
                out,
                "CPU {:.1}%  RSS {:.1} MB  PEAK {:.1} MB  THREADS {}",
                res.cpu_percent(),
                res.rss_mib(),
                res.peak_rss_mib(),
                res.threads,
            );
        }
        out
    }

    pub fn format_report(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "=== VCM Performance Metrics ===");
        let _ = writeln!(
            out,
            "wall_time: {:.3} s | init_time: {:.3} ms | effective_fps: {:.2} | drop_rate: {:.2}%",
            self.wall_time.as_secs_f64(),
            self.init_time.as_secs_f64() * 1000.0,
            self.effective_fps(),
            self.drop_rate() * 100.0,
        );
        let _ = writeln!(
            out,
            "frames: rendered={}, decoded={}, dropped={}, skipped={}, audio_frames={}, underruns={}",
            self.rendered_frames,
            self.decoded_frames,
            self.dropped_frames,
            self.skipped_frames,
            self.decoded_audio_frames,
            self.audio_underruns,
        );
        let _ = writeln!(
            out,
            "timeline: video={}, audio={}, duration={}",
            timestamp_to_string(self.media_time),
            timestamp_to_string(self.audio_time),
            timestamp_to_string(self.media_duration),
        );
        let _ = writeln!(
            out,
            "demux: video={} pkts ({:.2} MiB, {:.1} kbps) | audio={} pkts ({:.2} MiB, {:.1} kbps)",
            self.video_packets,
            self.video_bytes as f64 / (1024.0 * 1024.0),
            self.video_bitrate_kbps(),
            self.audio_packets,
            self.audio_bytes as f64 / (1024.0 * 1024.0),
            self.audio_bitrate_kbps(),
        );
        if self.av_drift.count() > 0 {
            let _ = writeln!(
                out,
                "av_drift: last={:.2} ms, mean={:.2} ms, mean_abs={:.2} ms, min={:.2} ms, max={:.2} ms",
                self.av_drift.last_ms(),
                self.av_drift.mean_ms(),
                self.av_drift.mean_abs_ms(),
                self.av_drift.min_ms(),
                self.av_drift.max_ms(),
            );
        }
        let _ = writeln!(
            out,
            "{:<16} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
            "stage", "count", "total_ms", "mean_ms", "p50_ms", "p95_ms", "p99_ms", "max_ms"
        );
        let stages: [(&str, &TimingStats); 10] = [
            ("advance", &self.advance),
            ("video_demux", &self.video_demux),
            ("video_decode", &self.video_decode),
            ("video_render", &self.video_render),
            ("audio_demux", &self.audio_demux),
            ("audio_decode", &self.audio_decode),
            ("audio_write", &self.audio_write),
            ("pacing_wait", &self.pacing_wait),
            ("frame_interval", &self.frame_interval),
            ("seek", &self.seek),
        ];
        for (name, stats) in stages {
            if stats.is_empty() {
                continue;
            }
            Self::write_stage_row(&mut out, name, stats);
        }
        if let Some(sink) = &self.video_sink {
            let _ = writeln!(
                out,
                "video_sink: direct_yuv={}, converted={}",
                sink.direct_yuv_frames, sink.converted_frames
            );
            for (name, stats) in [
                ("  sink.convert", &sink.convert),
                ("  sink.upload", &sink.upload),
                ("  sink.present", &sink.present),
                ("  sink.readback", &sink.readback),
            ] {
                if !stats.is_empty() {
                    Self::write_stage_row(&mut out, name, stats);
                }
            }
        }
        if let Some(res) = &self.resources {
            let _ = writeln!(
                out,
                "resources: cpu={:.1}% (user {:.2} ms, sys {:.2} ms) | rss={:.2} MiB (peak {:.2} MiB, delta {:+.2} MiB) | threads={} | ctx_sw={}/{} | faults={}/{}",
                res.cpu_percent(),
                res.user_cpu.as_secs_f64() * 1000.0,
                res.sys_cpu.as_secs_f64() * 1000.0,
                res.rss_mib(),
                res.peak_rss_mib(),
                res.rss_delta_mib(),
                res.threads,
                res.voluntary_ctxt_switches,
                res.involuntary_ctxt_switches,
                res.minor_faults,
                res.major_faults,
            );
        }
        out
    }

    fn write_stage_row(out: &mut String, name: &str, stats: &TimingStats) {
        let _ = writeln!(
            out,
            "{:<16} {:>8} {:>10.3} {:>10.3} {:>10.3} {:>10.3} {:>10.3} {:>10.3}",
            name,
            stats.count(),
            stats.total_secs_f64() * 1000.0,
            stats.mean_ms(),
            stats.p50_ms(),
            stats.p95_ms(),
            stats.p99_ms(),
            stats.max_ms(),
        );
    }

    pub fn to_json(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "{{");
        let _ = writeln!(
            out,
            "  \"wall_time_s\": {:.6},",
            self.wall_time.as_secs_f64()
        );
        let _ = writeln!(
            out,
            "  \"init_time_ms\": {:.6},",
            self.init_time.as_secs_f64() * 1000.0
        );
        let _ = writeln!(out, "  \"effective_fps\": {:.4},", self.effective_fps());
        let _ = writeln!(out, "  \"decode_fps\": {:.4},", self.decode_fps());
        let _ = writeln!(out, "  \"drop_rate\": {:.6},", self.drop_rate());
        let _ = writeln!(out, "  \"rendered_frames\": {},", self.rendered_frames);
        let _ = writeln!(out, "  \"decoded_frames\": {},", self.decoded_frames);
        let _ = writeln!(out, "  \"dropped_frames\": {},", self.dropped_frames);
        let _ = writeln!(out, "  \"skipped_frames\": {},", self.skipped_frames);
        let _ = writeln!(
            out,
            "  \"decoded_audio_frames\": {},",
            self.decoded_audio_frames
        );
        let _ = writeln!(out, "  \"audio_underruns\": {},", self.audio_underruns);
        let _ = writeln!(out, "  \"video_packets\": {},", self.video_packets);
        let _ = writeln!(out, "  \"video_bytes\": {},", self.video_bytes);
        let _ = writeln!(out, "  \"audio_packets\": {},", self.audio_packets);
        let _ = writeln!(out, "  \"audio_bytes\": {},", self.audio_bytes);
        let _ = writeln!(out, "  \"media_duration_us\": {},", self.media_duration);
        if self.media_time == kNoTimestamp {
            let _ = writeln!(out, "  \"media_time_us\": null,");
        } else {
            let _ = writeln!(out, "  \"media_time_us\": {},", self.media_time);
        }
        if self.audio_time == kNoTimestamp {
            let _ = writeln!(out, "  \"audio_time_us\": null,");
        } else {
            let _ = writeln!(out, "  \"audio_time_us\": {},", self.audio_time);
        }
        let _ = writeln!(out, "  \"av_drift\": {{");
        let _ = writeln!(out, "    \"count\": {},", self.av_drift.count());
        let _ = writeln!(out, "    \"last_ms\": {:.4},", self.av_drift.last_ms());
        let _ = writeln!(out, "    \"mean_ms\": {:.4},", self.av_drift.mean_ms());
        let _ = writeln!(
            out,
            "    \"mean_abs_ms\": {:.4},",
            self.av_drift.mean_abs_ms()
        );
        let _ = writeln!(out, "    \"min_ms\": {:.4},", self.av_drift.min_ms());
        let _ = writeln!(out, "    \"max_ms\": {:.4}", self.av_drift.max_ms());
        let _ = writeln!(out, "  }},");
        let _ = writeln!(out, "  \"stages\": {{");
        let stages: [(&str, &TimingStats); 10] = [
            ("advance", &self.advance),
            ("video_demux", &self.video_demux),
            ("video_decode", &self.video_decode),
            ("video_render", &self.video_render),
            ("audio_demux", &self.audio_demux),
            ("audio_decode", &self.audio_decode),
            ("audio_write", &self.audio_write),
            ("pacing_wait", &self.pacing_wait),
            ("frame_interval", &self.frame_interval),
            ("seek", &self.seek),
        ];
        for (i, (name, stats)) in stages.iter().enumerate() {
            let comma = if i + 1 < stages.len() { "," } else { "" };
            Self::write_stage_json(&mut out, name, stats, comma);
        }
        let _ = write!(out, "  }}");
        if let Some(sink) = &self.video_sink {
            let _ = writeln!(out, ",");
            let _ = writeln!(out, "  \"video_sink\": {{");
            let _ = writeln!(
                out,
                "    \"direct_yuv_frames\": {},",
                sink.direct_yuv_frames
            );
            let _ = writeln!(out, "    \"converted_frames\": {},", sink.converted_frames);
            Self::write_stage_json(&mut out, "convert", &sink.convert, ",");
            Self::write_stage_json(&mut out, "upload", &sink.upload, ",");
            Self::write_stage_json(&mut out, "present", &sink.present, ",");
            Self::write_stage_json(&mut out, "readback", &sink.readback, "");
            let _ = write!(out, "  }}");
        }
        if let Some(res) = &self.resources {
            let _ = writeln!(out, ",");
            let _ = writeln!(out, "  \"resources\": {{");
            let _ = writeln!(out, "    \"cpu_percent\": {:.3},", res.cpu_percent());
            let _ = writeln!(
                out,
                "    \"user_cpu_ms\": {:.6},",
                res.user_cpu.as_secs_f64() * 1000.0
            );
            let _ = writeln!(
                out,
                "    \"sys_cpu_ms\": {:.6},",
                res.sys_cpu.as_secs_f64() * 1000.0
            );
            let _ = writeln!(out, "    \"rss_bytes\": {},", res.rss_bytes);
            let _ = writeln!(out, "    \"peak_rss_bytes\": {},", res.peak_rss_bytes);
            let _ = writeln!(out, "    \"rss_delta_bytes\": {},", res.rss_delta_bytes);
            let _ = writeln!(out, "    \"threads\": {},", res.threads);
            let _ = writeln!(out, "    \"minor_faults\": {},", res.minor_faults);
            let _ = writeln!(out, "    \"major_faults\": {},", res.major_faults);
            let _ = writeln!(
                out,
                "    \"voluntary_ctxt_switches\": {},",
                res.voluntary_ctxt_switches
            );
            let _ = writeln!(
                out,
                "    \"involuntary_ctxt_switches\": {}",
                res.involuntary_ctxt_switches
            );
            let _ = write!(out, "  }}");
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "}}");
        out
    }

    fn write_stage_json(out: &mut String, name: &str, stats: &TimingStats, trailing_comma: &str) {
        let _ = writeln!(
            out,
            "    \"{}\": {{\"count\": {}, \"total_ms\": {:.6}, \"min_ms\": {:.6}, \"mean_ms\": {:.6}, \"p50_ms\": {:.6}, \"p95_ms\": {:.6}, \"p99_ms\": {:.6}, \"max_ms\": {:.6}, \"stddev_ms\": {:.6}}}{}",
            name,
            stats.count(),
            stats.total_secs_f64() * 1000.0,
            stats.min_ms(),
            stats.mean_ms(),
            stats.p50_ms(),
            stats.p95_ms(),
            stats.p99_ms(),
            stats.max_ms(),
            stats.stddev_ms(),
            trailing_comma,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_stats_summary_and_percentiles() {
        let mut stats = TimingStats::new();
        assert!(stats.is_empty());
        assert_eq!(stats.mean(), Duration::ZERO);

        for us in 1..=100 {
            stats.record(Duration::from_micros(us * 100));
        }
        assert_eq!(stats.count(), 100);
        assert_eq!(stats.min(), Duration::from_micros(100));
        assert_eq!(stats.max(), Duration::from_micros(10_000));
        assert_eq!(stats.last(), Duration::from_micros(10_000));
        assert!((stats.mean_ms() - 5.05).abs() < 0.001);
        assert!(stats.stddev_ms() > 2.5 && stats.stddev_ms() < 3.2);

        let p50 = stats.p50_ms();
        let p95 = stats.p95_ms();
        let p99 = stats.p99_ms();
        assert!(p50 >= 4.0 && p50 <= 6.0, "p50={p50}");
        assert!(p95 >= 8.5 && p95 <= 10.0, "p95={p95}");
        assert!(p99 >= 9.0 && p99 <= 10.0, "p99={p99}");
        assert!(p50 <= p95 && p95 <= p99);

        stats.reset();
        assert!(stats.is_empty());
        assert_eq!(stats.max(), Duration::ZERO);
    }

    #[test]
    fn drift_stats_tracks_signed_and_abs() {
        let mut drift = DriftStats::new();
        drift.record(-10_000);
        drift.record(20_000);
        assert_eq!(drift.count(), 2);
        assert_eq!(drift.min_ms(), -10.0);
        assert_eq!(drift.max_ms(), 20.0);
        assert_eq!(drift.last_ms(), 20.0);
        assert_eq!(drift.mean_ms(), 5.0);
        assert_eq!(drift.mean_abs_ms(), 15.0);
    }

    #[test]
    fn perf_metrics_formats_report_and_json() {
        let mut metrics = PerfMetrics::new();
        metrics.wall_time = Duration::from_secs(2);
        metrics.rendered_frames = 120;
        metrics.decoded_frames = 122;
        metrics.dropped_frames = 2;
        metrics.video_packets = 122;
        metrics.video_bytes = 500_000;
        metrics.media_time = 2_000_000;
        metrics.audio_time = 2_000_000;
        metrics.video_decode.record(Duration::from_millis(4));
        metrics.av_drift.record(1_500);

        assert!((metrics.effective_fps() - 60.0).abs() < 0.01);
        assert!((metrics.video_bitrate_kbps() - 2000.0).abs() < 0.01);
        let report = metrics.format_report();
        assert!(report.contains("effective_fps: 60.00"));
        assert!(report.contains("video_decode"));
        let json = metrics.to_json();
        assert!(json.contains("\"rendered_frames\": 120"));
        assert!(json.contains("\"video_decode\""));
        let hud = metrics.format_hud();
        assert!(hud.starts_with("VCM PERF\n"));
        assert!(hud.contains("FPS 60.0"));
        assert!(hud.contains("AV DRIFT +1.5 MS"));
        assert!(hud.contains("STAGE MEAN/P99 MS"));
    }

    #[test]
    fn resource_snapshot_captures_memory_and_cpu() {
        let start = ResourceSnapshot::capture();
        let mut sink = 0u64;
        for i in 0..100_000u64 {
            sink = sink.wrapping_add(i.wrapping_mul(3));
        }
        std::hint::black_box(sink);
        let end = ResourceSnapshot::capture();
        let delta = ResourceUsage::between(&start, &end, Duration::from_millis(10));
        assert!(end.peak_rss_bytes > 0);
        assert!(delta.peak_rss_bytes >= end.rss_bytes);
        #[cfg(target_os = "linux")]
        assert!(delta.threads >= 1);
    }
}
