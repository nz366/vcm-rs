//! Measures BGRA conversion throughput on one decoded frame.
//!
//! ```sh
//! cargo run --release --example bench_bgra -- clip.mp4 [iterations]
//! ```

use std::time::Instant;

use vcm::decoder_buffer::DecoderBuffer;
use vcm::decoder_result::ReceiveResult;
use vcm::demuxer::{create_demuxer, Demuxer, DemuxerStream};
use vcm::video_decoder::create_video_decoder;
use vcm::video_frame::{VideoFrame, VideoFrameConverter};

unsafe fn video_stream(demuxer: &mut Box<dyn Demuxer>) -> &mut dyn DemuxerStream {
    &mut *demuxer.video_stream().expect("clip has no video stream")
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let Some(path) = arguments.next() else {
        eprintln!("usage: bench_bgra <clip> [iterations]");
        return;
    };
    let iterations: usize = arguments
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(200);

    let mut error = String::new();
    let mut demuxer = create_demuxer(&path, &mut error).expect("create_demuxer");
    let config = unsafe { video_stream(&mut demuxer) }
        .video_decoder_config()
        .expect("video config")
        .clone();
    let mut decoder = create_video_decoder(&config, &mut error).expect("create_video_decoder");

    let mut frame = VideoFrame::new();
    loop {
        match decoder.receive_frame(&mut frame, &mut error) {
            ReceiveResult::Frame => break,
            ReceiveResult::NeedInput => {
                let mut buffer = DecoderBuffer::new();
                assert!(
                    unsafe { video_stream(&mut demuxer) }.read(&mut buffer, &mut error),
                    "read: {error}"
                );
                assert!(decoder.decode(&buffer, &mut error), "decode: {error}");
            }
            other => panic!("no frame: {other:?} {error}"),
        }
    }

    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let mut pixels = vec![0u8; width * height * 4];
    let mut converter = VideoFrameConverter::new();
    assert!(
        converter.convert_to_bgra(&frame, &mut pixels, &mut error),
        "{error}"
    );

    let start = Instant::now();
    for _ in 0..iterations {
        assert!(
            converter.convert_to_bgra(&frame, &mut pixels, &mut error),
            "{error}"
        );
    }
    let elapsed = start.elapsed();
    println!(
        "{width}x{height} {} {}: {:.3} ms/frame ({:.1} fps)",
        frame.format().as_str(),
        frame.bit_depth(),
        elapsed.as_secs_f64() * 1000.0 / iterations as f64,
        iterations as f64 / elapsed.as_secs_f64(),
    );
}
