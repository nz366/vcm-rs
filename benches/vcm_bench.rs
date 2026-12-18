//! Self-contained benchmark suite for `vcm-rs`.
//!
//! Run with:
//! ```sh
//! cargo bench --offline --bench vcm_bench
//! cargo bench --offline --bench vcm_bench -- decode          # filter by substring
//! VCM_BENCH_CLIP=/path/to/clip.mp4 cargo bench --offline
//! ```
//!
//! When `VCM_BENCH_CLIP` / `--clip` is not specified, a deterministic
//! 1280x720@60 H.264 + 48kHz AAC synthetic clip is generated in the system
//! temp directory via `ffmpeg`.

use std::hint::black_box;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Once;
use std::time::{Duration, Instant};

use vcm::audio_buffer::AudioBuffer;
use vcm::audio_decoder::create_audio_decoder;
use vcm::audio_renderer_sink::{AudioParameters, AudioRendererSink};
use vcm::decoder_buffer::DecoderBuffer;
use vcm::decoder_result::ReceiveResult;
use vcm::demuxer::{
    create_demuxer, AudioDecoderConfig, Demuxer, DemuxerStream, VideoDecoderConfig,
};
use vcm::perf::{PerfMetrics, ResourceSnapshot, ResourceUsage, TimingStats};
use vcm::pull_renderer::{VCMRenderer, VCMRendererOptions};
#[cfg(feature = "sdl-audio")]
use vcm::sdl_audio_renderer_sink::{Options as AudioOptions, SdlAudioRendererSink as AudioSink};
#[cfg(not(feature = "sdl-audio"))]
use vcm::cpal_audio_renderer_sink::{CpalAudioRendererSink as AudioSink, Options as AudioOptions};
use vcm::sdl_video_renderer_sink::{Options as VideoOptions, SdlVideoRendererSink};
use vcm::timestamp::{seconds_to_timestamp, Timestamp};
use vcm::video_decoder::create_video_decoder;
use vcm::video_frame::{PixelFormat, VideoFrame, VideoFrameConverter};
use vcm::video_renderer_sink::VideoRendererSink;

struct BenchConfig {
    clip: Option<String>,
    filter: Option<String>,
    iters_override: Option<usize>,
    list_only: bool,
    json: bool,
}

struct BenchResult {
    name: &'static str,
    samples: u64,
    stats: TimingStats,
    throughput: String,
    notes: String,
}

struct ResourceBenchResult {
    name: &'static str,
    frames: i32,
    usage: ResourceUsage,
    notes: String,
}

fn parse_args() -> BenchConfig {
    let mut cfg = BenchConfig {
        clip: std::env::var("VCM_BENCH_CLIP").ok(),
        filter: None,
        iters_override: None,
        list_only: false,
        json: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bench" => {}
            "--list" => cfg.list_only = true,
            "--json" => cfg.json = true,
            "--clip" => cfg.clip = args.next(),
            "--filter" => cfg.filter = args.next(),
            "--iters" => {
                cfg.iters_override = args.next().and_then(|s| s.parse().ok());
            }
            _ if arg.starts_with('-') => {
                eprintln!("unknown bench flag: {arg}");
                std::process::exit(1);
            }
            _ => {
                if cfg.filter.is_none() {
                    cfg.filter = Some(arg);
                }
            }
        }
    }
    cfg
}

fn init_dummy_sdl() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        std::env::set_var("SDL_VIDEODRIVER", "dummy");
        std::env::set_var("SDL_AUDIODRIVER", "dummy");
        std::env::set_var("SDL_RENDER_DRIVER", "software");
    });
}

fn ensure_bench_clip(explicit: Option<&str>) -> String {
    if let Some(path) = explicit {
        return path.to_string();
    }
    let path: PathBuf = std::env::temp_dir().join("vcm_bench_720p60_3s.mp4");
    if path.exists() {
        return path.to_string_lossy().into_owned();
    }
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=60",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "3",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "30",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ac",
            "2",
            path.to_str().expect("utf8 temp path"),
        ])
        .status();
    match status {
        Ok(s) if s.success() => path.to_string_lossy().into_owned(),
        Ok(s) => panic!("ffmpeg exited with {s} while generating benchmark clip"),
        Err(err) => panic!(
            "failed to run ffmpeg to generate synthetic clip ({err}); pass --clip or set VCM_BENCH_CLIP"
        ),
    }
}

unsafe fn video_stream(demuxer: &mut Box<dyn Demuxer>) -> &mut dyn DemuxerStream {
    &mut *demuxer.video_stream().expect("clip has no video stream")
}

unsafe fn audio_stream(demuxer: &mut Box<dyn Demuxer>) -> &mut dyn DemuxerStream {
    &mut *demuxer.audio_stream().expect("clip has no audio stream")
}

fn load_video_packets(path: &str) -> (VideoDecoderConfig, Vec<DecoderBuffer>, Timestamp) {
    let mut error = String::new();
    let mut demuxer = create_demuxer(path, &mut error).unwrap_or_else(|| panic!("{error}"));
    let duration = demuxer.duration();
    let config = unsafe { video_stream(&mut demuxer) }
        .video_decoder_config()
        .expect("video config")
        .clone();
    let mut packets = Vec::new();
    loop {
        let mut buf = DecoderBuffer::new();
        if !unsafe { video_stream(&mut demuxer) }.read(&mut buf, &mut error) {
            assert!(error.is_empty(), "demux video: {error}");
            break;
        }
        packets.push(buf);
    }
    (config, packets, duration)
}

fn load_audio_packets(path: &str) -> Option<(AudioDecoderConfig, Vec<DecoderBuffer>)> {
    let mut error = String::new();
    let mut demuxer = create_demuxer(path, &mut error).unwrap_or_else(|| panic!("{error}"));
    let ptr = demuxer.audio_stream()?;
    let config = unsafe { &*ptr }.audio_decoder_config()?.clone();
    let mut packets = Vec::new();
    loop {
        let mut buf = DecoderBuffer::new();
        if !unsafe { audio_stream(&mut demuxer) }.read(&mut buf, &mut error) {
            assert!(error.is_empty(), "demux audio: {error}");
            break;
        }
        packets.push(buf);
    }
    Some((config, packets))
}

fn decode_first_i420_frame(path: &str) -> VideoFrame {
    let mut error = String::new();
    let mut demuxer = create_demuxer(path, &mut error).unwrap_or_else(|| panic!("{error}"));
    let config = unsafe { video_stream(&mut demuxer) }
        .video_decoder_config()
        .expect("video config")
        .clone();
    let mut decoder =
        create_video_decoder(&config, &mut error).unwrap_or_else(|| panic!("{error}"));
    let mut frame = VideoFrame::new();
    loop {
        match decoder.receive_frame(&mut frame, &mut error) {
            ReceiveResult::Frame => break,
            ReceiveResult::NeedInput => {
                let mut buf = DecoderBuffer::new();
                assert!(unsafe { video_stream(&mut demuxer) }.read(&mut buf, &mut error));
                assert!(decoder.decode(&buf, &mut error));
            }
            other => panic!("unexpected receive result {other:?}: {error}"),
        }
    }
    if frame.format() == PixelFormat::I420 {
        return frame;
    }
    let mut converter = VideoFrameConverter::new();
    let mut i420 = VideoFrame::new();
    assert!(
        converter.convert(&frame, PixelFormat::I420, &mut i420, &mut error),
        "{error}"
    );
    i420
}

fn run_micro<F>(
    name: &'static str,
    warmup: usize,
    iters: usize,
    mut f: F,
    throughput_fn: impl FnOnce(&TimingStats) -> String,
) -> BenchResult
where
    F: FnMut(),
{
    for _ in 0..warmup {
        f();
    }
    let mut stats = TimingStats::new();
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        stats.record(t0.elapsed());
    }
    let throughput = throughput_fn(&stats);
    BenchResult {
        name,
        samples: stats.count(),
        stats,
        throughput,
        notes: String::new(),
    }
}

fn bench_demux_video(path: &str, iters: usize) -> BenchResult {
    let mut stats = TimingStats::new();
    let mut total_packets = 0u64;
    let mut total_bytes = 0u64;
    for pass in 0..(iters + 1) {
        let mut error = String::new();
        let mut demuxer = create_demuxer(path, &mut error).unwrap_or_else(|| panic!("{error}"));
        let stream = unsafe { video_stream(&mut demuxer) };
        let mut buf = DecoderBuffer::new();
        let mut pkts = 0u64;
        let mut bytes = 0u64;
        let t0 = Instant::now();
        while stream.read(&mut buf, &mut error) {
            pkts += 1;
            bytes += buf.size() as u64;
            black_box(buf.timestamp);
        }
        let elapsed = t0.elapsed();
        assert!(error.is_empty(), "demux error: {error}");
        if pass > 0 {
            stats.record(elapsed);
            total_packets += pkts;
            total_bytes += bytes;
        }
    }
    let secs = stats.total_secs_f64();
    let mib_s = (total_bytes as f64 / (1024.0 * 1024.0)) / secs;
    let pkt_s = total_packets as f64 / secs;
    BenchResult {
        name: "demux/video_packets",
        samples: stats.count(),
        stats,
        throughput: format!("{pkt_s:.0} pkts/s ({mib_s:.1} MiB/s)"),
        notes: format!("{} pkts/pass", total_packets / iters.max(1) as u64),
    }
}

fn bench_demux_audio(path: &str, iters: usize) -> Option<BenchResult> {
    let mut stats = TimingStats::new();
    let mut total_packets = 0u64;
    let mut total_bytes = 0u64;
    for pass in 0..(iters + 1) {
        let mut error = String::new();
        let mut demuxer = create_demuxer(path, &mut error).unwrap_or_else(|| panic!("{error}"));
        let ptr = demuxer.audio_stream()?;
        let stream = unsafe { &mut *ptr };
        let mut buf = DecoderBuffer::new();
        let mut pkts = 0u64;
        let mut bytes = 0u64;
        let t0 = Instant::now();
        while stream.read(&mut buf, &mut error) {
            pkts += 1;
            bytes += buf.size() as u64;
            black_box(buf.timestamp);
        }
        let elapsed = t0.elapsed();
        assert!(error.is_empty(), "demux audio error: {error}");
        if pass > 0 {
            stats.record(elapsed);
            total_packets += pkts;
            total_bytes += bytes;
        }
    }
    let secs = stats.total_secs_f64();
    let mib_s = (total_bytes as f64 / (1024.0 * 1024.0)) / secs;
    let pkt_s = total_packets as f64 / secs;
    Some(BenchResult {
        name: "demux/audio_packets",
        samples: stats.count(),
        stats,
        throughput: format!("{pkt_s:.0} pkts/s ({mib_s:.1} MiB/s)"),
        notes: format!("{} pkts/pass", total_packets / iters.max(1) as u64),
    })
}

fn bench_decode_video(path: &str, passes: usize) -> BenchResult {
    let (config, packets, _) = load_video_packets(path);
    let mut stats = TimingStats::new();
    let mut total_frames = 0u64;
    let pixels_per_frame = (config.coded_width as f64 * config.coded_height as f64) / 1_000_000.0;

    for pass in 0..(passes + 1) {
        let mut error = String::new();
        let mut decoder =
            create_video_decoder(&config, &mut error).unwrap_or_else(|| panic!("{error}"));
        let mut frame = VideoFrame::new();
        let mut pkt_idx = 0usize;
        let mut eof_sent = false;
        let mut pass_frames = 0u64;
        let mut frame_timer = Instant::now();

        loop {
            match decoder.receive_frame(&mut frame, &mut error) {
                ReceiveResult::Frame => {
                    let elapsed = frame_timer.elapsed();
                    black_box(frame.plane_data(0));
                    if pass > 0 {
                        stats.record(elapsed);
                        total_frames += 1;
                    }
                    pass_frames += 1;
                    frame_timer = Instant::now();
                }
                ReceiveResult::NeedInput => {
                    if pkt_idx < packets.len() {
                        assert!(decoder.decode(&packets[pkt_idx], &mut error), "{error}");
                        pkt_idx += 1;
                    } else if !eof_sent {
                        assert!(decoder.flush(&mut error), "{error}");
                        eof_sent = true;
                    } else {
                        break;
                    }
                }
                ReceiveResult::Eof => break,
                ReceiveResult::Error => panic!("decode error: {error}"),
            }
        }
        assert!(pass_frames > 0, "decoded zero video frames");
    }

    let fps = stats.rate_per_sec();
    let mp_s = fps * pixels_per_frame;
    BenchResult {
        name: "decode/video",
        samples: total_frames,
        stats,
        throughput: format!("{fps:.1} fps ({mp_s:.1} MP/s)"),
        notes: format!(
            "{} {}x{}",
            config.codec_name, config.coded_width, config.coded_height
        ),
    }
}

fn bench_decode_audio(path: &str, passes: usize) -> Option<BenchResult> {
    let (config, packets) = load_audio_packets(path)?;
    let mut stats = TimingStats::new();
    let mut total_pcm_samples = 0u64;
    let mut total_audio_us = 0i64;

    for pass in 0..(passes + 1) {
        let mut error = String::new();
        let mut decoder =
            create_audio_decoder(&config, &mut error).unwrap_or_else(|| panic!("{error}"));
        let mut buf = AudioBuffer::new();
        let mut pkt_idx = 0usize;
        let mut eof_sent = false;
        let mut frame_timer = Instant::now();

        loop {
            match decoder.receive_frame(&mut buf, &mut error) {
                ReceiveResult::Frame => {
                    let elapsed = frame_timer.elapsed();
                    black_box(buf.samples.len());
                    if pass > 0 {
                        stats.record(elapsed);
                        total_pcm_samples += buf.samples.len() as u64;
                        total_audio_us += buf.duration;
                    }
                    frame_timer = Instant::now();
                }
                ReceiveResult::NeedInput => {
                    if pkt_idx < packets.len() {
                        assert!(decoder.decode(&packets[pkt_idx], &mut error), "{error}");
                        pkt_idx += 1;
                    } else if !eof_sent {
                        assert!(decoder.flush(&mut error), "{error}");
                        eof_sent = true;
                    } else {
                        break;
                    }
                }
                ReceiveResult::Eof => break,
                ReceiveResult::Error => panic!("audio decode error: {error}"),
            }
        }
    }

    let secs = stats.total_secs_f64();
    let realtime_x = (total_audio_us as f64 / 1_000_000.0) / secs;
    let m_samples_s = (total_pcm_samples as f64 / 1_000_000.0) / secs;
    Some(BenchResult {
        name: "decode/audio",
        samples: stats.count(),
        stats,
        throughput: format!("{realtime_x:.1}x realtime ({m_samples_s:.2} MS/s)"),
        notes: format!(
            "{} {} Hz {} ch",
            config.codec_name, config.sample_rate, config.channels
        ),
    })
}

fn bench_convert_bgra(frame: &VideoFrame, iters: usize) -> BenchResult {
    let mut converter = VideoFrameConverter::new();
    let bytes = frame.width() as usize * frame.height() as usize * 4;
    let mut pixels = vec![0u8; bytes];
    let mut error = String::new();
    run_micro(
        "convert/i420_to_bgra",
        10,
        iters,
        || {
            assert!(
                converter.convert_to_bgra(frame, &mut pixels, &mut error),
                "{error}"
            );
            black_box(pixels[0]);
        },
        |stats| {
            let fps = stats.rate_per_sec();
            let gib_s = (bytes as f64 * fps) / (1024.0 * 1024.0 * 1024.0);
            format!("{fps:.1} fps ({gib_s:.2} GiB/s)")
        },
    )
}

fn bench_convert_bgra_vec(frame: &VideoFrame, iters: usize) -> BenchResult {
    let mut converter = VideoFrameConverter::new();
    let bytes = frame.width() as usize * frame.height() as usize * 4;
    let mut error = String::new();
    run_micro(
        "convert/i420_to_bgra_vec",
        10,
        iters,
        || {
            let buf = converter
                .convert_to_bgra_vec(frame, &mut error)
                .unwrap_or_else(|| panic!("{error}"));
            black_box(buf[0]);
        },
        |stats| {
            let fps = stats.rate_per_sec();
            let gib_s = (bytes as f64 * fps) / (1024.0 * 1024.0 * 1024.0);
            format!("{fps:.1} fps ({gib_s:.2} GiB/s)")
        },
    )
}

fn bench_convert_pixel_format(
    name: &'static str,
    frame: &VideoFrame,
    dst_format: PixelFormat,
    iters: usize,
) -> BenchResult {
    let mut converter = VideoFrameConverter::new();
    let mut out = VideoFrame::new();
    let mut error = String::new();
    run_micro(
        name,
        10,
        iters,
        || {
            assert!(
                converter.convert(frame, dst_format, &mut out, &mut error),
                "{error}"
            );
            black_box(out.plane_data(0));
        },
        |stats| format!("{:.1} fps", stats.rate_per_sec()),
    )
}

fn bench_sdl_video_sink(
    name: &'static str,
    frame: &VideoFrame,
    accurate_color: bool,
    iters: usize,
) -> BenchResult {
    init_dummy_sdl();
    let mut error = String::new();
    let options = VideoOptions {
        window_width: frame.width(),
        window_height: frame.height(),
        hidden: true,
        vsync: false,
        resizable: false,
        accurate_color,
        collect_perf: true,
        ..VideoOptions::default()
    };
    let mut sink = SdlVideoRendererSink::create(&options, &mut error).expect("sdl video sink");
    assert!(
        sink.initialize(frame.width(), frame.height(), &mut error),
        "{error}"
    );
    for _ in 0..5 {
        assert!(sink.render(frame, &mut error), "{error}");
    }
    sink.reset_perf_stats();

    let mut stats = TimingStats::new();
    for _ in 0..iters {
        let t0 = Instant::now();
        assert!(sink.render(frame, &mut error), "{error}");
        stats.record(t0.elapsed());
    }
    let sink_perf = sink.perf_stats().unwrap();
    let fps = stats.rate_per_sec();
    BenchResult {
        name,
        samples: stats.count(),
        stats,
        throughput: format!("{fps:.1} fps"),
        notes: format!(
            "convert={:.3}ms upload={:.3}ms present={:.3}ms",
            sink_perf.convert.mean_ms(),
            sink_perf.upload.mean_ms(),
            sink_perf.present.mean_ms(),
        ),
    }
}

fn bench_audio_sink(
    name: &'static str,
    in_rate: i32,
    in_channels: i32,
    iters: usize,
) -> BenchResult {
    init_dummy_sdl();
    let mut error = String::new();
    let mut sink = AudioSink::create(&AudioOptions::default(), &mut error).expect("audio sink");
    let params = AudioParameters {
        sample_rate: 48_000,
        channel_count: 2,
    };
    assert!(sink.initialize(&params, &mut error), "{error}");

    let frames = 1024usize;
    let buf = AudioBuffer {
        timestamp: 0,
        duration: (frames as i64 * 1_000_000) / in_rate as i64,
        sample_rate: in_rate,
        channel_count: in_channels,
        samples: vec![512i16; frames * in_channels as usize],
    };

    for _ in 0..10 {
        if !sink.write(&buf, &mut error) {
            sink.flush();
        }
    }
    sink.flush();

    let mut stats = TimingStats::new();
    for _ in 0..iters {
        if sink.buffered_frames() + (frames as i32 * 2) > sink.capacity_frames() {
            sink.flush();
        }
        let t0 = Instant::now();
        assert!(sink.write(&buf, &mut error), "{error}");
        stats.record(t0.elapsed());
    }
    let fps = stats.rate_per_sec();
    let ms_samples = (frames as f64 * in_channels as f64 * fps) / 1_000_000.0;
    BenchResult {
        name,
        samples: stats.count(),
        stats,
        throughput: format!("{fps:.0} writes/s ({ms_samples:.1} MS/s)"),
        notes: format!(
            "{in_rate}Hz/{in_channels}ch -> {}Hz/{}ch",
            sink.sample_rate(),
            sink.channel_count()
        ),
    }
}

fn bench_renderer_step_frames(path: &str, max_frames: usize) -> (BenchResult, PerfMetrics) {
    init_dummy_sdl();
    let mut error = String::new();
    let video_sink = SdlVideoRendererSink::create(
        &VideoOptions {
            window_width: 1280,
            window_height: 720,
            hidden: true,
            vsync: false,
            resizable: false,
            collect_perf: true,
            ..VideoOptions::default()
        },
        &mut error,
    )
    .expect("sdl video sink");

    let mut player = VCMRenderer::new();
    let opts = VCMRendererOptions {
        enable_audio: false,
        collect_perf: true,
        ..VCMRendererOptions::default()
    };
    assert!(
        player.initialize(path, Some(video_sink), None, &opts, &mut error),
        "{error}"
    );
    // Warm up 5 frames, then reset perf metrics so decoder threads & textures are primed.
    for _ in 0..5 {
        if !player.step_frame(&mut error) {
            break;
        }
    }
    player.reset_perf_metrics();

    let mut count = 0usize;
    while count < max_frames {
        if !player.step_frame(&mut error) {
            assert!(error.is_empty(), "step_frame: {error}");
            break;
        }
        count += 1;
    }
    let metrics = player.perf_metrics();
    let fps = metrics.advance.rate_per_sec();
    let notes = format!(
        "demux={:.3}ms dec={:.3}ms ren={:.3}ms",
        metrics.video_demux.mean_ms(),
        metrics.video_decode.mean_ms(),
        metrics.video_render.mean_ms(),
    );
    let result = BenchResult {
        name: "renderer/step_frames",
        samples: metrics.advance.count(),
        stats: metrics.advance.clone(),
        throughput: format!("{fps:.1} fps"),
        notes,
    };
    (result, metrics)
}

fn bench_renderer_seek_and_step(path: &str, iters: usize) -> BenchResult {
    init_dummy_sdl();
    let mut error = String::new();
    let video_sink = SdlVideoRendererSink::create(
        &VideoOptions {
            window_width: 1280,
            window_height: 720,
            hidden: true,
            vsync: false,
            resizable: false,
            ..VideoOptions::default()
        },
        &mut error,
    )
    .expect("sdl video sink");

    let mut player = VCMRenderer::new();
    let opts = VCMRendererOptions {
        enable_audio: false,
        ..VCMRendererOptions::default()
    };
    assert!(
        player.initialize(path, Some(video_sink), None, &opts, &mut error),
        "{error}"
    );
    let duration = player.duration().max(seconds_to_timestamp(1.0));
    let targets = [
        (duration / 5).max(100_000),
        (duration * 2 / 5).max(200_000),
        (duration * 3 / 5).max(300_000),
        (duration * 4 / 5).max(400_000),
    ];

    // Warmup
    assert!(player.seek(targets[0], &mut error), "{error}");
    assert!(player.step_frame(&mut error), "{error}");

    let mut stats = TimingStats::new();
    for i in 0..iters {
        let target = targets[i % targets.len()];
        let t0 = Instant::now();
        assert!(player.seek(target, &mut error), "{error}");
        assert!(player.step_frame(&mut error), "{error}");
        stats.record(t0.elapsed());
    }
    let seeks_s = stats.rate_per_sec();
    BenchResult {
        name: "renderer/seek_and_step",
        samples: stats.count(),
        stats,
        throughput: format!("{seeks_s:.1} seeks/s"),
        notes: "seek + keyframe preroll to first target frame".to_string(),
    }
}

fn bench_renderer_playback_av(path: &str, seconds: f64) -> BenchResult {
    init_dummy_sdl();
    let mut error = String::new();
    let video_sink = SdlVideoRendererSink::create(
        &VideoOptions {
            window_width: 1280,
            window_height: 720,
            hidden: true,
            vsync: false,
            resizable: false,
            collect_perf: true,
            ..VideoOptions::default()
        },
        &mut error,
    )
    .expect("sdl video sink");
    let audio_sink = AudioSink::create(&AudioOptions::default(), &mut error).expect("audio sink");

    let mut player = VCMRenderer::new();
    let opts = VCMRendererOptions {
        collect_perf: true,
        ..VCMRendererOptions::default()
    };
    assert!(
        player.initialize(path, Some(video_sink), Some(audio_sink), &opts, &mut error),
        "{error}"
    );
    assert!(player.run(seconds, &mut error), "{error}");
    let metrics = player.perf_metrics();
    let fps = metrics.effective_fps();
    let notes = format!(
        "sink={} rendered={} dropped={} underruns={} drift_abs={:.2}ms",
        audio_backend_name(),
        metrics.rendered_frames,
        metrics.dropped_frames,
        metrics.audio_underruns,
        metrics.av_drift.mean_abs_ms(),
    );
    BenchResult {
        name: "renderer/playback_av",
        samples: metrics.advance.count(),
        stats: metrics.advance,
        throughput: format!("{fps:.1} fps"),
        notes,
    }
}

fn audio_backend_name() -> &'static str {
    if cfg!(feature = "sdl-audio") {
        "sdl"
    } else {
        "cpal"
    }
}

fn should_run(filter: Option<&str>, name: &str) -> bool {
    match filter {
        Some(f) => name.contains(f),
        None => true,
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn run_resource_worker(mode: &str, clip: &str) {
    init_dummy_sdl();
    let mut error = String::new();
    let start_res = ResourceSnapshot::capture();
    let t0 = Instant::now();

    let (frames, extra_note) = match mode {
        "playback_av_1s" => {
            let video_sink = SdlVideoRendererSink::create(
                &VideoOptions {
                    window_width: 1280,
                    window_height: 720,
                    hidden: true,
                    vsync: false,
                    resizable: false,
                    ..VideoOptions::default()
                },
                &mut error,
            )
            .expect("sdl video sink");
            let audio_sink =
                AudioSink::create(&AudioOptions::default(), &mut error).expect("audio sink");
            let mut player = VCMRenderer::new();
            assert!(
                player.initialize(
                    clip,
                    Some(video_sink),
                    Some(audio_sink),
                    &VCMRendererOptions::default(),
                    &mut error,
                ),
                "{error}"
            );
            assert!(player.run(1.0, &mut error), "{error}");
            let note = format!(
                "dropped={} underruns={}",
                player.dropped_frames(),
                player.audio_underruns()
            );
            (player.rendered_frames(), note)
        }
        "step_120_yuv" | "step_120_accurate_color" => {
            let accurate_color = mode == "step_120_accurate_color";
            let video_sink = SdlVideoRendererSink::create(
                &VideoOptions {
                    window_width: 1280,
                    window_height: 720,
                    hidden: true,
                    vsync: false,
                    resizable: false,
                    accurate_color,
                    ..VideoOptions::default()
                },
                &mut error,
            )
            .expect("sdl video sink");
            let mut player = VCMRenderer::new();
            let opts = VCMRendererOptions {
                enable_audio: false,
                ..VCMRendererOptions::default()
            };
            assert!(
                player.initialize(clip, Some(video_sink), None, &opts, &mut error),
                "{error}"
            );
            for _ in 0..120 {
                if !player.step_frame(&mut error) {
                    assert!(error.is_empty(), "{error}");
                    break;
                }
            }
            let note = if accurate_color {
                "swscale RGBA upload"
            } else {
                "direct YUV upload"
            }
            .to_string();
            (player.rendered_frames(), note)
        }
        other => panic!("unknown resource worker mode: {other}"),
    };

    let wall = t0.elapsed();
    let end_res = ResourceSnapshot::capture();
    let usage = ResourceUsage::between(&start_res, &end_res, wall);

    println!(
        "RESOURCE|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        usage.wall_time.as_nanos(),
        usage.user_cpu.as_nanos(),
        usage.sys_cpu.as_nanos(),
        usage.rss_bytes,
        usage.peak_rss_bytes,
        usage.rss_delta_bytes,
        usage.minor_faults,
        usage.major_faults,
        usage.voluntary_ctxt_switches,
        usage.involuntary_ctxt_switches,
        usage.threads,
        frames,
        extra_note,
    );
}

fn bench_resource_isolated(
    name: &'static str,
    mode: &'static str,
    clip: &str,
) -> ResourceBenchResult {
    let exe = std::env::current_exe().expect("current_exe");
    let output = Command::new(exe)
        .args(["--internal-resource-worker", mode, clip])
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn resource worker for {mode}: {e}"));
    assert!(
        output.status.success(),
        "resource worker {mode} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .find(|l| l.starts_with("RESOURCE|"))
        .unwrap_or_else(|| panic!("missing RESOURCE line from {mode}: {stdout}"));
    let parts: Vec<&str> = line.split('|').collect();
    assert_eq!(parts.len(), 14, "malformed RESOURCE line: {line}");
    let wall_time = Duration::from_nanos(parts[1].parse().unwrap());
    let user_cpu = Duration::from_nanos(parts[2].parse().unwrap());
    let sys_cpu = Duration::from_nanos(parts[3].parse().unwrap());
    let usage = ResourceUsage {
        wall_time,
        user_cpu,
        sys_cpu,
        rss_bytes: parts[4].parse().unwrap(),
        peak_rss_bytes: parts[5].parse().unwrap(),
        rss_delta_bytes: parts[6].parse().unwrap(),
        minor_faults: parts[7].parse().unwrap(),
        major_faults: parts[8].parse().unwrap(),
        voluntary_ctxt_switches: parts[9].parse().unwrap(),
        involuntary_ctxt_switches: parts[10].parse().unwrap(),
        threads: parts[11].parse().unwrap(),
    };
    let frames: i32 = parts[12].parse().unwrap();
    let notes = parts[13].to_string();
    ResourceBenchResult {
        name,
        frames,
        usage,
        notes,
    }
}

fn print_results(
    clip: &str,
    results: &[BenchResult],
    resource_results: &[ResourceBenchResult],
    step_metrics: Option<&PerfMetrics>,
    json: bool,
) {
    if json {
        println!("{{");
        println!("  \"clip\": \"{}\",", json_escape(clip));
        println!("  \"benchmarks\": [");
        for (i, r) in results.iter().enumerate() {
            let comma = if i + 1 < results.len() { "," } else { "" };
            println!(
                "    {{\"name\": \"{}\", \"samples\": {}, \"min_ms\": {:.6}, \"mean_ms\": {:.6}, \"p50_ms\": {:.6}, \"p95_ms\": {:.6}, \"max_ms\": {:.6}, \"stddev_ms\": {:.6}, \"throughput\": \"{}\", \"notes\": \"{}\"}}{}",
                json_escape(r.name),
                r.samples,
                r.stats.min_ms(),
                r.stats.mean_ms(),
                r.stats.p50_ms(),
                r.stats.p95_ms(),
                r.stats.max_ms(),
                r.stats.stddev_ms(),
                json_escape(&r.throughput),
                json_escape(&r.notes),
                comma,
            );
        }
        println!("  ],");
        println!("  \"resource_usage\": [");
        for (i, r) in resource_results.iter().enumerate() {
            let comma = if i + 1 < resource_results.len() {
                ","
            } else {
                ""
            };
            println!(
                "    {{\"name\": \"{}\", \"frames\": {}, \"wall_ms\": {:.3}, \"cpu_percent\": {:.3}, \"user_cpu_ms\": {:.3}, \"sys_cpu_ms\": {:.3}, \"rss_mib\": {:.3}, \"peak_rss_mib\": {:.3}, \"rss_delta_mib\": {:.3}, \"threads\": {}, \"minor_faults\": {}, \"major_faults\": {}, \"voluntary_ctxt_switches\": {}, \"involuntary_ctxt_switches\": {}, \"notes\": \"{}\"}}{}",
                json_escape(r.name),
                r.frames,
                r.usage.wall_time.as_secs_f64() * 1000.0,
                r.usage.cpu_percent(),
                r.usage.user_cpu.as_secs_f64() * 1000.0,
                r.usage.sys_cpu.as_secs_f64() * 1000.0,
                r.usage.rss_mib(),
                r.usage.peak_rss_mib(),
                r.usage.rss_delta_mib(),
                r.usage.threads,
                r.usage.minor_faults,
                r.usage.major_faults,
                r.usage.voluntary_ctxt_switches,
                r.usage.involuntary_ctxt_switches,
                json_escape(&r.notes),
                comma,
            );
        }
        if let Some(metrics) = step_metrics {
            println!("  ],");
            println!("  \"step_perf_metrics\": {}", metrics.to_json().trim());
        } else {
            println!("  ]");
        }
        println!("}}");
        return;
    }

    if !results.is_empty() {
        println!(
            "{:<28} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9}  {:<28} {}",
            "benchmark",
            "samples",
            "mean_ms",
            "p50_ms",
            "p95_ms",
            "max_ms",
            "std_ms",
            "throughput",
            "notes"
        );
        println!("{}", "-".repeat(132));
        for r in results {
            println!(
                "{:<28} {:>8} {:>9.3} {:>9.3} {:>9.3} {:>9.3} {:>9.3}  {:<28} {}",
                r.name,
                r.samples,
                r.stats.mean_ms(),
                r.stats.p50_ms(),
                r.stats.p95_ms(),
                r.stats.max_ms(),
                r.stats.stddev_ms(),
                r.throughput,
                r.notes,
            );
        }
    }

    if !resource_results.is_empty() {
        if !results.is_empty() {
            println!();
        }
        println!(
            "{:<30} {:>6} {:>8} {:>7} {:>9} {:>9} {:>10} {:>10} {:>7} {:>11} {}",
            "resource benchmark",
            "frames",
            "wall_ms",
            "cpu%",
            "user_ms",
            "sys_ms",
            "peak_MiB",
            "delta_MiB",
            "threads",
            "ctx_v/iv",
            "notes"
        );
        println!("{}", "-".repeat(132));
        for r in resource_results {
            println!(
                "{:<30} {:>6} {:>8.1} {:>6.1}% {:>9.2} {:>9.2} {:>10.2} {:>+10.2} {:>7} {:>6}/{:<4} {}",
                r.name,
                r.frames,
                r.usage.wall_time.as_secs_f64() * 1000.0,
                r.usage.cpu_percent(),
                r.usage.user_cpu.as_secs_f64() * 1000.0,
                r.usage.sys_cpu.as_secs_f64() * 1000.0,
                r.usage.peak_rss_mib(),
                r.usage.rss_delta_mib(),
                r.usage.threads,
                r.usage.voluntary_ctxt_switches,
                r.usage.involuntary_ctxt_switches,
                r.notes,
            );
        }
    }
}

fn main() {
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.len() == 4 && raw_args[1] == "--internal-resource-worker" {
        run_resource_worker(&raw_args[2], &raw_args[3]);
        return;
    }

    let cfg = parse_args();
    let all_names = [
        "demux/video_packets",
        "demux/audio_packets",
        "decode/video",
        "decode/audio",
        "convert/i420_to_bgra",
        "convert/i420_to_bgra_vec",
        "convert/i420_to_rgba",
        "convert/i420_to_nv12",
        "sink/sdl_video_yuv",
        "sink/sdl_video_accurate_color",
        "sink/sdl_audio_write_native",
        "sink/sdl_audio_write_resample",
        "sink/cpal_audio_write_native",
        "sink/cpal_audio_write_resample",
        "renderer/step_frames",
        "renderer/seek_and_step",
        "renderer/playback_av",
        "resource/playback_av_1s",
        "resource/step_120_yuv",
        "resource/step_120_accurate_color",
    ];

    if cfg.list_only {
        for name in all_names {
            println!("{name}");
        }
        return;
    }

    let clip = ensure_bench_clip(cfg.clip.as_deref());
    let filter = cfg.filter.as_deref();
    let iters_micro = cfg.iters_override.unwrap_or(100);
    let iters_pass = cfg.iters_override.unwrap_or(3).min(10).max(1);

    if !cfg.json {
        println!("vcm_bench clip: {clip}");
    }

    let mut results = Vec::new();
    let mut resource_results = Vec::new();
    let mut step_metrics: Option<PerfMetrics> = None;

    if should_run(filter, "demux/video_packets") {
        results.push(bench_demux_video(&clip, iters_pass));
    }
    if should_run(filter, "demux/audio_packets") {
        if let Some(res) = bench_demux_audio(&clip, iters_pass) {
            results.push(res);
        }
    }
    if should_run(filter, "decode/video") {
        results.push(bench_decode_video(&clip, iters_pass));
    }
    if should_run(filter, "decode/audio") {
        if let Some(res) = bench_decode_audio(&clip, iters_pass) {
            results.push(res);
        }
    }

    let need_frame = [
        "convert/i420_to_bgra",
        "convert/i420_to_bgra_vec",
        "convert/i420_to_rgba",
        "convert/i420_to_nv12",
        "sink/sdl_video_yuv",
        "sink/sdl_video_accurate_color",
    ]
    .iter()
    .any(|name| should_run(filter, name));

    if need_frame {
        let frame = decode_first_i420_frame(&clip);
        if should_run(filter, "convert/i420_to_bgra") {
            results.push(bench_convert_bgra(&frame, iters_micro));
        }
        if should_run(filter, "convert/i420_to_bgra_vec") {
            results.push(bench_convert_bgra_vec(&frame, iters_micro));
        }
        if should_run(filter, "convert/i420_to_rgba") {
            results.push(bench_convert_pixel_format(
                "convert/i420_to_rgba",
                &frame,
                PixelFormat::RGBA,
                iters_micro,
            ));
        }
        if should_run(filter, "convert/i420_to_nv12") {
            results.push(bench_convert_pixel_format(
                "convert/i420_to_nv12",
                &frame,
                PixelFormat::NV12,
                iters_micro,
            ));
        }
        if should_run(filter, "sink/sdl_video_yuv") {
            results.push(bench_sdl_video_sink(
                "sink/sdl_video_yuv",
                &frame,
                false,
                iters_micro,
            ));
        }
        if should_run(filter, "sink/sdl_video_accurate_color") {
            results.push(bench_sdl_video_sink(
                "sink/sdl_video_accurate_color",
                &frame,
                true,
                iters_micro,
            ));
        }
    }

    #[cfg(feature = "sdl-audio")]
    let audio_native_name = "sink/sdl_audio_write_native";
    #[cfg(not(feature = "sdl-audio"))]
    let audio_native_name = "sink/cpal_audio_write_native";
    #[cfg(feature = "sdl-audio")]
    let audio_resample_name = "sink/sdl_audio_write_resample";
    #[cfg(not(feature = "sdl-audio"))]
    let audio_resample_name = "sink/cpal_audio_write_resample";

    if should_run(filter, audio_native_name) {
        results.push(bench_audio_sink(
            audio_native_name,
            48_000,
            2,
            iters_micro * 5,
        ));
    }
    if should_run(filter, audio_resample_name) {
        results.push(bench_audio_sink(
            audio_resample_name,
            44_100,
            1,
            iters_micro * 5,
        ));
    }
    if should_run(filter, "renderer/step_frames") {
        let (res, metrics) = bench_renderer_step_frames(&clip, cfg.iters_override.unwrap_or(120));
        results.push(res);
        step_metrics = Some(metrics);
    }
    if should_run(filter, "renderer/seek_and_step") {
        results.push(bench_renderer_seek_and_step(
            &clip,
            cfg.iters_override.unwrap_or(12),
        ));
    }
    if should_run(filter, "renderer/playback_av") {
        results.push(bench_renderer_playback_av(&clip, 0.5));
    }
    if should_run(filter, "resource/playback_av_1s") {
        resource_results.push(bench_resource_isolated(
            "resource/playback_av_1s",
            "playback_av_1s",
            &clip,
        ));
    }
    if should_run(filter, "resource/step_120_yuv") {
        resource_results.push(bench_resource_isolated(
            "resource/step_120_yuv",
            "step_120_yuv",
            &clip,
        ));
    }
    if should_run(filter, "resource/step_120_accurate_color") {
        resource_results.push(bench_resource_isolated(
            "resource/step_120_accurate_color",
            "step_120_accurate_color",
            &clip,
        ));
    }

    print_results(
        &clip,
        &results,
        &resource_results,
        step_metrics.as_ref(),
        cfg.json,
    );
    if !cfg.json {
        if let Some(metrics) = &step_metrics {
            println!("\n{}", metrics.format_report());
        }
    }
    // Keep Duration imported without warning if unused in some filter paths.
    let _ = Duration::ZERO;
}
