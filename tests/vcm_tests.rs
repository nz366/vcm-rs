//! End-to-end port checks: demux, decode, convert, and the pull loop.
//!
//! Set `VCM_TEST_CLIP` to use another file, `VCM_AUDIO_ONLY` for the audio
//! decoder checks. SDL runs with the dummy drivers unless the caller overrides
//! them.

use std::sync::Once;
use std::time::Duration;

use vcm::audio_buffer::AudioBuffer;
use vcm::audio_decoder::create_audio_decoder;
use vcm::audio_renderer_sink::{AudioParameters, AudioRendererSink};
use vcm::decoder_buffer::DecoderBuffer;
use vcm::decoder_result::ReceiveResult;
use vcm::demuxer::{create_demuxer, Demuxer, DemuxerStream, DemuxerStreamType};
use vcm::logging::timestamp_to_string;
use vcm::pull_renderer::{VCMRenderer, VCMRendererOptions};
#[cfg(feature = "sdl-audio")]
use vcm::sdl_audio_renderer_sink::{Options as AudioOptions, SdlAudioRendererSink as AudioSink};
#[cfg(not(feature = "sdl-audio"))]
use vcm::cpal_audio_renderer_sink::{CpalAudioRendererSink as AudioSink, Options as AudioOptions};
use vcm::sdl_video_renderer_sink::{Options as VideoOptions, SdlVideoRendererSink};
use vcm::timestamp::{kNoTimestamp, seconds_to_timestamp, timestamp_to_seconds};
use vcm::video_decoder::create_video_decoder;
use vcm::video_frame::{PixelFormat, VideoFrame, VideoFrameConverter};

const DEFAULT_CLIP: &str = "/home/user/Downloads/2026-FIFA-World-SnapYT.App.mp4";

fn init_sdl() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        std::env::set_var("SDL_VIDEODRIVER", "dummy");
        std::env::set_var("SDL_AUDIODRIVER", "dummy");
        std::env::set_var("SDL_RENDER_DRIVER", "software");
    });
}

fn clip_path() -> String {
    std::env::var("VCM_TEST_CLIP").unwrap_or_else(|_| DEFAULT_CLIP.to_string())
}

fn audio_only_path() -> Option<String> {
    std::env::var("VCM_AUDIO_ONLY").ok()
}

fn open_demuxer() -> Box<dyn Demuxer> {
    let mut error = String::new();
    let demuxer = create_demuxer(&clip_path(), &mut error)
        .unwrap_or_else(|| panic!("create_demuxer: {error}"));
    demuxer
}

unsafe fn video_stream(demuxer: &mut Box<dyn Demuxer>) -> &mut dyn DemuxerStream {
    &mut *demuxer.video_stream().expect("clip has no video stream")
}

unsafe fn audio_stream(demuxer: &mut Box<dyn Demuxer>) -> &mut dyn DemuxerStream {
    &mut *demuxer.audio_stream().expect("clip has no audio stream")
}

#[test]
fn timestamps_round_trip() {
    assert_eq!(seconds_to_timestamp(1.5), 1_500_000);
    assert_eq!(timestamp_to_seconds(2_000_000), 2.0);
    assert_eq!(timestamp_to_string(kNoTimestamp), "none");
    assert_eq!(timestamp_to_string(1_500_000), "1.500000s");
    assert_eq!(timestamp_to_string(-1_500_000), "-1.500000s");
}

#[test]
fn demuxer_reports_streams_and_duration() {
    let mut demuxer = open_demuxer();
    assert!(demuxer.duration() > 0, "duration must be known");

    let video = unsafe { video_stream(&mut demuxer) };
    assert_eq!(video.stream_type(), DemuxerStreamType::Video);
    let config = video.video_decoder_config().expect("video config");
    assert!(!config.codec_name.is_empty());
    assert!(config.coded_width > 0 && config.coded_height > 0);
    assert!(config.frame_rate > 0.0);
    assert!(video.audio_decoder_config().is_none());
    assert!(video.frame_duration() > 0);

    let audio = unsafe { audio_stream(&mut demuxer) };
    assert_eq!(audio.stream_type(), DemuxerStreamType::Audio);
    let config = audio.audio_decoder_config().expect("audio config");
    assert!(config.sample_rate > 0);
    assert!(config.channels > 0);
    assert!(!config.codec_name.is_empty());
    assert!(audio.video_decoder_config().is_none());
}

#[test]
fn video_stream_pulls_compressed_packets() {
    let mut demuxer = open_demuxer();
    let duration = demuxer.duration();
    let video = unsafe { video_stream(&mut demuxer) };
    let mut buffer = DecoderBuffer::new();
    let mut error = String::new();
    assert!(video.read(&mut buffer, &mut error), "read: {error}");
    assert!(!buffer.data.is_empty());
    assert!(buffer.timestamp != kNoTimestamp);
    assert!(buffer.is_key_frame, "the first video packet is a keyframe");

    // Packets are in decode order, so PTS may step backwards around B-frames.
    for _ in 0..5 {
        assert!(video.read(&mut buffer, &mut error), "read: {error}");
        assert!(!buffer.data.is_empty());
        assert!(buffer.timestamp != kNoTimestamp);
        assert!(buffer.timestamp < duration);
    }
}

#[test]
fn demuxer_seek_lands_on_a_keyframe_before_target() {
    let mut demuxer = open_demuxer();
    let target = seconds_to_timestamp(5.0);
    let mut error = String::new();
    assert!(demuxer.seek(target, &mut error), "seek: {error}");

    let video = unsafe { video_stream(&mut demuxer) };
    let mut buffer = DecoderBuffer::new();
    assert!(video.read(&mut buffer, &mut error), "read: {error}");
    assert!(
        buffer.is_key_frame,
        "first packet after seek must be a keyframe"
    );
    assert!(buffer.timestamp <= target);
    assert!(buffer.timestamp > target - seconds_to_timestamp(5.0));
}

#[test]
fn video_decoder_decodes_frames() {
    let mut demuxer = open_demuxer();
    let config = unsafe { video_stream(&mut demuxer) }
        .video_decoder_config()
        .unwrap()
        .clone();
    let mut error = String::new();
    let mut decoder = create_video_decoder(&config, &mut error)
        .unwrap_or_else(|| panic!("create_video_decoder: {error}"));

    let mut frames = Vec::new();
    let mut last_timestamp = kNoTimestamp;
    while frames.len() < 3 {
        let mut decoded = VideoFrame::new();
        match decoder.receive_frame(&mut decoded, &mut error) {
            ReceiveResult::Frame => {
                assert_eq!(decoded.width(), config.coded_width);
                assert_eq!(decoded.height(), config.coded_height);
                assert_ne!(decoded.format(), PixelFormat::Unknown);
                assert!(decoded.num_planes() >= 1);
                assert!(!decoded.plane_data(0).is_null());
                if last_timestamp != kNoTimestamp {
                    assert!(decoded.timestamp() >= last_timestamp);
                }
                last_timestamp = decoded.timestamp();
                frames.push(decoded);
            }
            ReceiveResult::NeedInput => {
                let mut buffer = DecoderBuffer::new();
                let read = unsafe { video_stream(&mut demuxer) }.read(&mut buffer, &mut error);
                assert!(read, "read: {error}");
                assert!(decoder.decode(&buffer, &mut error), "decode: {error}");
            }
            ReceiveResult::Eof => panic!("unexpected EOS"),
            ReceiveResult::Error => panic!("decode error: {error}"),
        }
    }
    assert!(frames[0].timestamp() != kNoTimestamp);
}

#[test]
fn converter_honours_size_and_format() {
    let mut demuxer = open_demuxer();
    let config = unsafe { video_stream(&mut demuxer) }
        .video_decoder_config()
        .unwrap()
        .clone();
    let mut error = String::new();
    let mut decoder = create_video_decoder(&config, &mut error).unwrap();

    let mut source = VideoFrame::new();
    loop {
        match decoder.receive_frame(&mut source, &mut error) {
            ReceiveResult::Frame => break,
            ReceiveResult::NeedInput => {
                let mut buffer = DecoderBuffer::new();
                assert!(unsafe { video_stream(&mut demuxer) }.read(&mut buffer, &mut error));
                assert!(decoder.decode(&buffer, &mut error));
            }
            _ => panic!("no frame: {error}"),
        }
    }

    let mut converter = VideoFrameConverter::new();
    let mut rgba = VideoFrame::new();
    assert!(
        converter.convert(&source, PixelFormat::RGBA, &mut rgba, &mut error),
        "{error}"
    );
    assert_eq!(rgba.width(), source.width());
    assert_eq!(rgba.height(), source.height());
    assert_eq!(rgba.format(), PixelFormat::RGBA);
    assert_eq!(rgba.num_planes(), 1);
    assert_eq!(rgba.timestamp(), source.timestamp());
    assert!(!rgba.plane_data(0).is_null());

    let mut nv12 = VideoFrame::new();
    assert!(
        converter.convert(&source, PixelFormat::NV12, &mut nv12, &mut error),
        "{error}"
    );
    assert_eq!(nv12.format(), PixelFormat::NV12);
    assert_eq!(nv12.num_planes(), 2);
    assert!(!nv12.plane_data(1).is_null());
}

#[test]
fn audio_decoder_produces_interleaved_pcm() {
    let path = audio_only_path().unwrap_or_else(clip_path);
    let mut error = String::new();
    let mut demuxer =
        create_demuxer(&path, &mut error).unwrap_or_else(|| panic!("create_demuxer: {error}"));
    let config = unsafe { audio_stream(&mut demuxer) }
        .audio_decoder_config()
        .unwrap()
        .clone();
    let mut decoder = create_audio_decoder(&config, &mut error)
        .unwrap_or_else(|| panic!("create_audio_decoder: {error}"));

    let mut pcm = AudioBuffer::new();
    loop {
        match decoder.receive_frame(&mut pcm, &mut error) {
            ReceiveResult::Frame => break,
            ReceiveResult::NeedInput => {
                let mut buffer = DecoderBuffer::new();
                let read = unsafe { audio_stream(&mut demuxer) }.read(&mut buffer, &mut error);
                assert!(read, "read: {error}");
                assert!(decoder.decode(&buffer, &mut error), "decode: {error}");
            }
            _ => panic!("no audio frame: {error}"),
        }
    }
    assert!(!pcm.empty());
    assert_eq!(pcm.channel_count, config.channels);
    assert_eq!(pcm.sample_rate, config.sample_rate);
    assert!(pcm.frame_count() > 0);
    assert!(pcm.duration > 0);
    assert!(pcm.timestamp != kNoTimestamp);
    assert_eq!(pcm.samples.len() % pcm.channel_count as usize, 0);
}

fn make_video_sink(
    collect_perf: bool,
) -> Box<dyn vcm::video_renderer_sink::VideoRendererSink> {
    init_sdl();
    let options = VideoOptions {
        window_width: 640,
        window_height: 360,
        hidden: true,
        vsync: false,
        resizable: false,
        collect_perf,
        ..VideoOptions::default()
    };
    let mut error = String::new();
    SdlVideoRendererSink::create(&options, &mut error)
        .unwrap_or_else(|| panic!("SdlVideoRendererSink: {error}"))
}

fn make_audio_sink() -> Box<dyn AudioRendererSink> {
    init_sdl();
    let mut error = String::new();
    AudioSink::create(&AudioOptions::default(), &mut error)
        .unwrap_or_else(|| panic!("AudioRendererSink: {error}"))
}

#[test]
fn renderer_steps_forward_backward_and_seeks() {
    init_sdl();
    let mut player = VCMRenderer::new();
    let mut error = String::new();
    let options = VCMRendererOptions {
        enable_audio: false,
        ..VCMRendererOptions::default()
    };
    assert!(
        player.initialize(
            &clip_path(),
            Some(make_video_sink(false)),
            None,
            &options,
            &mut error
        ),
        "initialize: {error}"
    );
    assert!(player.has_video());

    let mut timestamps = Vec::new();
    for _ in 0..5 {
        assert!(player.step_frame(&mut error), "step: {error}");
        timestamps.push(player.media_time());
    }
    assert_eq!(player.rendered_frames(), 5);
    for window in timestamps.windows(2) {
        assert!(window[1] > window[0]);
    }

    let before = player.media_time();
    assert!(player.step_frame_backward(&mut error), "step back: {error}");
    assert!(
        player.media_time() < before,
        "backward step must move earlier"
    );
    assert!(player.media_time() >= 0);

    assert!(
        player.seek(seconds_to_timestamp(2.0), &mut error),
        "seek: {error}"
    );
    assert!(player.step_frame(&mut error), "step after seek: {error}");
    assert!(player.media_time() >= seconds_to_timestamp(1.9));
}

#[test]
fn renderer_plays_audio_and_video() {
    init_sdl();
    let mut player = VCMRenderer::new();
    let mut error = String::new();
    let options = VCMRendererOptions {
        audio_buffer_seconds: 0.20,
        ..VCMRendererOptions::default()
    };
    assert!(
        player.initialize(
            &clip_path(),
            Some(make_video_sink(false)),
            Some(make_audio_sink()),
            &options,
            &mut error,
        ),
        "initialize: {error}"
    );
    assert!(player.has_audio());
    assert!(player.run(0.5, &mut error), "run: {error}");
    assert!(player.rendered_frames() > 10);
    assert!(player.decoded_audio_frames() > 0);
    assert!(player.audio_time() > seconds_to_timestamp(0.3));
    assert!(player.audio_time() < seconds_to_timestamp(1.5));
}

#[test]
fn pause_does_not_rewind_the_audio_clock() {
    init_sdl();
    let mut sink = make_audio_sink();
    let params = AudioParameters {
        sample_rate: 48_000,
        channel_count: 2,
    };
    let mut error = String::new();
    assert!(sink.initialize(&params, &mut error), "{error}");

    // Enough PCM to keep the dummy device fed for the measurement window.
    let frames = 8_000usize;
    let buffer = AudioBuffer {
        timestamp: 0,
        duration: (frames as i64 * 1_000_000) / 48_000,
        sample_rate: 48_000,
        channel_count: 2,
        samples: vec![0; frames * 2],
    };
    assert!(sink.write(&buffer, &mut error), "{error}");
    sink.start();
    std::thread::sleep(Duration::from_millis(100));
    let before_pause = sink.current_media_time();
    assert!(before_pause > 0);

    sink.stop();
    let paused = sink.current_media_time();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        sink.current_media_time(),
        paused,
        "clock must freeze while paused"
    );

    sink.start();
    let after_resume = sink.current_media_time();
    assert!(
        after_resume + 20_000 >= paused,
        "resume rewound the clock: {paused} -> {after_resume}"
    );
    sink.stop();
}
#[test]
fn sink_converts_rate_and_layout() {
    init_sdl();
    let mut sink = make_audio_sink();
    let params = AudioParameters {
        sample_rate: 48_000,
        channel_count: 2,
    };
    let mut error = String::new();
    assert!(sink.initialize(&params, &mut error), "{error}");
    assert!(sink.sample_rate() > 0);
    assert!(sink.channel_count() > 0);
    assert_eq!(sink.buffered_frames(), 0);
    assert!(sink.capacity_frames() >= 1024);

    let mut buffer = AudioBuffer {
        timestamp: 0,
        duration: 10_000,
        sample_rate: 44_100,
        channel_count: 1,
        samples: vec![1_000; 441],
    };
    assert!(sink.write(&buffer, &mut error), "{error}");
    assert!(sink.buffered_frames() > 0);
    sink.start();
    std::thread::sleep(Duration::from_millis(20));
    assert!(sink.current_media_time() >= 0);
    sink.stop();
    sink.flush();
    assert_eq!(sink.buffered_frames(), 0);
    buffer.samples.clear();
    assert!(sink.write(&buffer, &mut error));
}

fn perf_test_clip() -> String {
    let explicit = clip_path();
    if std::path::Path::new(&explicit).exists() {
        return explicit;
    }
    let generated = std::env::temp_dir().join("vcm_perf_test_clip.mp4");
    if !generated.exists() {
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-ac",
                "2",
                generated.to_str().unwrap(),
            ])
            .status()
            .expect("ffmpeg must be available to generate synthetic clip");
        assert!(status.success(), "ffmpeg failed generating test clip");
    }
    generated.to_string_lossy().into_owned()
}

#[test]
fn renderer_collects_and_resets_perf_metrics() {
    init_sdl();
    let clip = perf_test_clip();
    let mut player = VCMRenderer::new();
    let mut error = String::new();
    let options = VCMRendererOptions {
        audio_buffer_seconds: 0.20,
        collect_perf: true,
        ..VCMRendererOptions::default()
    };
    assert!(
        player.initialize(
            &clip,
            Some(make_video_sink(true)),
            Some(make_audio_sink()),
            &options,
            &mut error,
        ),
        "initialize: {error}"
    );
    assert!(player.run(0.35, &mut error), "run: {error}");

    let metrics = player.perf_metrics();
    assert!(metrics.init_time > Duration::ZERO);
    assert!(metrics.wall_time > Duration::ZERO);
    assert!(metrics.rendered_frames > 0);
    assert!(metrics.decoded_frames >= metrics.rendered_frames);
    assert!(metrics.decoded_audio_frames > 0);
    assert!(metrics.video_packets > 0);
    assert!(metrics.video_bytes > 0);
    assert!(metrics.audio_packets > 0);
    assert!(metrics.audio_bytes > 0);
    assert_eq!(metrics.video_decode.count(), metrics.decoded_frames as u64);
    assert_eq!(metrics.video_render.count(), metrics.rendered_frames as u64);
    assert!(metrics.advance.count() >= metrics.rendered_frames as u64);
    assert!(metrics.audio_write.count() > 0);
    assert!(metrics.av_drift.count() > 0);

    let sink_perf = metrics.video_sink.as_ref().expect("video sink perf stats");
    assert_eq!(sink_perf.upload.count(), metrics.rendered_frames as u64);
    assert_eq!(sink_perf.present.count(), metrics.rendered_frames as u64);
    assert_eq!(
        sink_perf.direct_yuv_frames + sink_perf.converted_frames,
        metrics.rendered_frames as u64
    );

    let res = metrics.resources.as_ref().expect("resource usage stats");
    assert!(res.peak_rss_bytes > 0);
    assert!(res.cpu_percent() >= 0.0);

    let report = metrics.format_report();
    assert!(report.contains("VCM Performance Metrics"));
    assert!(report.contains("video_decode"));
    assert!(report.contains("resources:"));
    let json = metrics.to_json();
    assert!(json.contains("\"rendered_frames\""));
    assert!(json.contains("\"video_sink\""));
    assert!(json.contains("\"resources\""));

    // Resetting clears stage counters while keeping init_time.
    player.reset_perf_metrics();
    let reset = player.perf_metrics();
    assert_eq!(reset.init_time, metrics.init_time);
    assert_eq!(reset.rendered_frames, 0);
    assert_eq!(reset.decoded_frames, 0);
    assert!(reset.video_decode.is_empty());
    assert!(reset.video_render.is_empty());
    assert_eq!(reset.video_packets, 0);
    assert!(reset.resources.is_none());
    let reset_sink = reset.video_sink.expect("video sink perf stats");
    assert!(reset_sink.upload.is_empty());
    assert_eq!(reset_sink.direct_yuv_frames, 0);
}

#[test]
fn renderer_perf_collection_is_opt_in() {
    init_sdl();
    let mut player = VCMRenderer::new();
    let mut error = String::new();
    let options = VCMRendererOptions {
        enable_audio: false,
        ..VCMRendererOptions::default()
    };
    assert!(!options.collect_perf);
    assert!(
        player.initialize(
            &clip_path(),
            Some(make_video_sink(false)),
            None,
            &options,
            &mut error,
        ),
        "initialize: {error}"
    );
    for _ in 0..3 {
        assert!(player.step_frame(&mut error), "step: {error}");
    }

    let metrics = player.perf_metrics();
    assert!(metrics.rendered_frames > 0);
    assert!(metrics.decoded_frames > 0);
    assert!(metrics.video_packets > 0);
    assert!(metrics.video_bytes > 0);
    assert_eq!(metrics.init_time, Duration::ZERO);
    assert!(metrics.advance.is_empty());
    assert!(metrics.video_demux.is_empty());
    assert!(metrics.video_decode.is_empty());
    assert!(metrics.video_render.is_empty());
    assert!(metrics.frame_interval.is_empty());
    assert!(metrics.resources.is_none());
    let sink = metrics.video_sink.expect("sink snapshot");
    assert!(sink.convert.is_empty());
    assert!(sink.upload.is_empty());
    assert!(sink.present.is_empty());
    assert_eq!(sink.direct_yuv_frames, 0);
    assert_eq!(sink.converted_frames, 0);
}
