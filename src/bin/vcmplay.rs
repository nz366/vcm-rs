//! vcmplay: demo player driving vcm with an SDL window and SDL audio.

use std::fs::File;
use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use vcm::logging::timestamp_to_string;
use vcm::pull_renderer::{VCMRenderer, VCMRendererOptions};
#[cfg(feature = "sdl-audio")]
use vcm::sdl_audio_renderer_sink::{Options as AudioOptions, SdlAudioRendererSink as AudioSink};
#[cfg(not(feature = "sdl-audio"))]
use vcm::cpal_audio_renderer_sink::{CpalAudioRendererSink as AudioSink, Options as AudioOptions};
use vcm::sdl_video_renderer_sink::{Options as VideoOptions, SdlVideoRendererSink};
use vcm::timestamp::seconds_to_timestamp;

struct Arguments {
    path: String,
    width: i32,
    height: i32,
    start: f64,
    duration: f64,
    frames: i32,
    capture_prefix: String,
    capture_every: i32,
    hidden: bool,
    vsync: bool,
    accurate_color: bool,
    audio: bool,
    volume: f32,
    perf: bool,
    perf_json: String,
    hud: bool,
}

impl Default for Arguments {
    fn default() -> Self {
        Self {
            path: String::new(),
            width: 1280,
            height: 720,
            start: 0.0,
            duration: -1.0,
            frames: -1,
            capture_prefix: String::new(),
            capture_every: 1,
            hidden: false,
            vsync: true,
            accurate_color: false,
            audio: true,
            volume: 1.0,
            perf: false,
            perf_json: String::new(),
            hud: false,
        }
    }
}

fn print_usage() {
    println!(
        "usage: vcmplay <media> [options]\n\
  --width N            window width (default 1280)\n\
  --height N           window height (default 720)\n\
  --start SECONDS      start position\n\
  --duration SECONDS   stop after this long\n\
  --frames N           render N frames and exit (no UI loop, audio off)\n\
  --capture PREFIX     write PREFIX-<n>.ppm for rendered frames\n\
  --capture-every N    capture every Nth frame (default 1)\n\
  --hidden             create a hidden window\n\
  --accurate-color     convert YUV->RGB on the CPU (correct BT.709/BT.2020)\n\
  --no-audio           play video only\n\
  --volume V           audio volume 0..1 (default 1)\n\
  --no-vsync           disable vertical sync\n\
  --perf               print detailed per-stage performance metrics at exit\n\
  --perf-json PATH     write performance metrics JSON to PATH (or - for stdout)\n\
  --hud                show live performance metrics overlay (toggle with i)\n\
                       metrics are collected only when --perf, --perf-json or\n\
                       --hud is given; the i key does not enable collection\n\
keys: space pause, left/right seek 5s, ,/. step frame, f fullscreen, i stats, q quit"
    );
}

fn parse_arguments() -> Option<Arguments> {
    let mut arguments = Arguments::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => return None,
            "--hidden" => arguments.hidden = true,
            "--no-vsync" => arguments.vsync = false,
            "--no-audio" => arguments.audio = false,
            "--accurate-color" => arguments.accurate_color = true,
            "--perf" => arguments.perf = true,
            "--perf-json" => arguments.perf_json = args.next()?,
            "--hud" => arguments.hud = true,
            "--width" => arguments.width = args.next()?.parse().ok()?,
            "--height" => arguments.height = args.next()?.parse().ok()?,
            "--start" => arguments.start = args.next()?.parse().ok()?,
            "--duration" => arguments.duration = args.next()?.parse().ok()?,
            "--frames" => arguments.frames = args.next()?.parse().ok()?,
            "--capture" => arguments.capture_prefix = args.next()?,
            "--capture-every" => arguments.capture_every = args.next()?.parse().ok()?,
            "--volume" => arguments.volume = args.next()?.parse().ok()?,
            _ if arg.starts_with('-') => {
                eprintln!("unknown option: {arg}");
                return None;
            }
            _ => arguments.path = arg,
        }
    }
    (!arguments.path.is_empty()).then_some(arguments)
}

fn print_summary(player: &VCMRenderer, captures: i32, arguments: &Arguments) {
    println!(
        "rendered {} frames, decoded {}, dropped {}, skipped {}, audio {} frames, underrun {}, drift {:.1} ms, video at {}, audio at {}, {} captures",
        player.rendered_frames(),
        player.decoded_frames(),
        player.dropped_frames(),
        player.skipped_frames(),
        player.decoded_audio_frames(),
        player.audio_underruns(),
        player.av_drift() as f64 / 1000.0,
        timestamp_to_string(player.media_time()),
        timestamp_to_string(player.audio_time()),
        captures
    );
    if arguments.perf || !arguments.perf_json.is_empty() {
        let metrics = player.perf_metrics();
        if arguments.perf {
            print!("{}", metrics.format_report());
        }
        if !arguments.perf_json.is_empty() {
            let json = metrics.to_json();
            if arguments.perf_json == "-" {
                print!("{json}");
            } else if let Err(err) = std::fs::write(&arguments.perf_json, &json) {
                eprintln!("vcmplay: failed to write {}: {err}", arguments.perf_json);
            }
        }
    }
}

fn update_hud(
    player: &VCMRenderer,
    sdl_renderer: *mut SdlVideoRendererSink,
    visible: bool,
    force: bool,
    last_update: &mut Option<Instant>,
) {
    if !visible {
        if last_update.is_some() {
            unsafe { (*sdl_renderer).set_overlay_text("") };
            *last_update = None;
        }
        return;
    }
    let now = Instant::now();
    if !force {
        if let Some(last) = *last_update {
            if now.duration_since(last) < Duration::from_millis(250) {
                return;
            }
        }
    }
    *last_update = Some(now);
    let text = player.perf_metrics().format_hud();
    unsafe { (*sdl_renderer).set_overlay_text(&text) };
}

fn write_ppm(path: &str, rgb: &[u8], width: i32, height: i32) -> bool {
    let Ok(mut file) = File::create(path) else {
        eprintln!("cannot write {path}");
        return false;
    };
    if write!(file, "P6\n{width} {height}\n255\n").is_err() {
        return false;
    }
    file.write_all(rgb).is_ok()
}

fn main() -> ExitCode {
    let Some(arguments) = parse_arguments() else {
        print_usage();
        return ExitCode::from(if std::env::args().len() > 1 { 1 } else { 0 });
    };

    let collect_perf = arguments.perf || !arguments.perf_json.is_empty() || arguments.hud;
    let options = VCMRendererOptions {
        start_timestamp: seconds_to_timestamp(arguments.start),
        // Frame-stepping mode never plays audio.
        enable_audio: arguments.audio && arguments.frames < 0,
        collect_perf,
        ..VCMRendererOptions::default()
    };

    let mut error = String::new();
    let video_options = VideoOptions {
        title: arguments.path.clone(),
        window_width: arguments.width,
        window_height: arguments.height,
        vsync: arguments.vsync,
        hidden: arguments.hidden,
        accurate_color: arguments.accurate_color,
        collect_perf,
        ..VideoOptions::default()
    };
    let Some(mut sdl) = SdlVideoRendererSink::create(&video_options, &mut error) else {
        eprintln!("vcmplay: {error}");
        return ExitCode::FAILURE;
    };
    let sdl_renderer: *mut SdlVideoRendererSink = &mut *sdl;
    if !arguments.capture_prefix.is_empty() {
        unsafe { (*sdl_renderer).set_capture_enabled(true) };
    }

    let mut audio: Option<Box<dyn vcm::audio_renderer_sink::AudioRendererSink>> = None;
    if arguments.audio {
        let audio_options = AudioOptions {
            volume: arguments.volume,
            ..AudioOptions::default()
        };
        match AudioSink::create(&audio_options, &mut error) {
            Some(sink) => audio = Some(sink),
            None => {
                eprintln!("vcmplay: audio disabled: {error}");
                error.clear();
            }
        }
    }

    let mut player = VCMRenderer::new();
    if !player.initialize(&arguments.path, Some(sdl), audio, &options, &mut error) {
        eprintln!("vcmplay: {error}");
        return ExitCode::FAILURE;
    }

    match player.video_decoder_config() {
        Some(info) => print!(
            "{}: {} {}x{} @ {:.3} fps",
            arguments.path, info.codec_name, info.coded_width, info.coded_height, info.frame_rate
        ),
        None => print!("{}: no video", arguments.path),
    }
    match player.audio_decoder_config() {
        Some(info) => print!(
            ", audio {} {} Hz {} ch",
            info.codec_name, info.sample_rate, info.channels
        ),
        None => print!(", no audio"),
    }
    println!(", duration {}", timestamp_to_string(player.duration()));

    let mut captures = 0;
    let mut index = 0;
    let capture_frame = |frame_index: i32, captures: &mut i32| {
        if arguments.capture_prefix.is_empty() {
            return;
        }
        if arguments.capture_every > 1 && frame_index % arguments.capture_every != 0 {
            return;
        }
        let mut rgb = Vec::new();
        let mut width = 0;
        let mut height = 0;
        let mut capture_error = String::new();
        let taken = unsafe {
            (*sdl_renderer).take_captured_rgb24(
                &mut rgb,
                &mut width,
                &mut height,
                &mut capture_error,
            )
        };
        if !taken {
            eprintln!("capture failed: {capture_error}");
            return;
        }
        let name = format!("{}-{:05}.ppm", arguments.capture_prefix, frame_index);
        if write_ppm(&name, &rgb, width, height) {
            *captures += 1;
        }
    };

    if arguments.frames >= 0 {
        for i in 0..arguments.frames {
            if arguments.hud {
                let text = player.perf_metrics().format_hud();
                unsafe { (*sdl_renderer).set_overlay_text(&text) };
            }
            if !player.step_frame(&mut error) {
                if !error.is_empty() {
                    eprintln!("vcmplay: {error}");
                }
                break;
            }
            capture_frame(i, &mut captures);
        }
        print_summary(&player, captures, &arguments);
        return ExitCode::SUCCESS;
    }

    let started = Instant::now();
    let mut quit = false;
    let mut fullscreen = false;
    let mut hud_visible = arguments.hud;
    let mut hud_last_update: Option<Instant> = None;
    while !quit && !player.eof() {
        while let Some(key) = unsafe { (*sdl_renderer).poll_key() } {
            match key {
                key if key == vcm_key::ESCAPE || key == vcm_key::Q => quit = true,
                key if key == vcm_key::SPACE => {
                    if player.playing() {
                        player.stop();
                    } else {
                        player.start();
                    }
                }
                key if key == vcm_key::PERIOD => {
                    if !player.playing() {
                        player.step_frame(&mut error);
                        capture_frame(index, &mut captures);
                        index += 1;
                    }
                }
                key if key == vcm_key::COMMA => {
                    if !player.playing() {
                        if !player.step_frame_backward(&mut error) && !error.is_empty() {
                            eprintln!("step back: {error}");
                        }
                        capture_frame(index, &mut captures);
                        index += 1;
                    }
                }
                key if key == vcm_key::LEFT || key == vcm_key::RIGHT => {
                    let delta = if key == vcm_key::RIGHT {
                        5_000_000
                    } else {
                        -5_000_000
                    };
                    let target = (player.media_time() + delta).max(0);
                    if !player.seek(target, &mut error) {
                        eprintln!("seek: {error}");
                    }
                }
                key if key == vcm_key::F => {
                    fullscreen = !fullscreen;
                    unsafe { (*sdl_renderer).set_fullscreen(fullscreen) };
                }
                key if key == vcm_key::I => {
                    hud_visible = !hud_visible;
                    update_hud(
                        &player,
                        sdl_renderer,
                        hud_visible,
                        true,
                        &mut hud_last_update,
                    );
                }
                _ => {}
            }
        }
        if unsafe { (*sdl_renderer).quit_requested() } {
            quit = true;
            continue;
        }
        update_hud(
            &player,
            sdl_renderer,
            hud_visible,
            false,
            &mut hud_last_update,
        );

        if !player.playing() {
            std::thread::sleep(std::time::Duration::from_millis(10));
            continue;
        }
        if !player.advance(&mut error) {
            if !error.is_empty() {
                eprintln!("vcmplay: {error}");
                break;
            }
            break; // end of stream
        }
        capture_frame(index, &mut captures);
        index += 1;

        if arguments.duration >= 0.0 && started.elapsed().as_secs_f64() >= arguments.duration {
            break;
        }
    }

    print_summary(&player, captures, &arguments);
    ExitCode::SUCCESS
}

mod vcm_key {
    pub const ESCAPE: i32 = 27;
    pub const SPACE: i32 = 32;
    pub const COMMA: i32 = 44;
    pub const PERIOD: i32 = 46;
    pub const Q: i32 = 113;
    pub const F: i32 = 102;
    pub const I: i32 = 105;
    pub const LEFT: i32 = 1_073_741_812;
    pub const RIGHT: i32 = 1_073_741_815;
}
