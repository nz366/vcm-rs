# vcm-rs - chromium based media player library (Rust port of vcm)

# Build the library and vcmplay in release mode.
default: build

build:
    cargo build --release --offline

# Build with the SDL audio sink instead of the default cpal sink.
build-sdl:
    cargo build --release --offline --features sdl-audio

# Run the integration suite; pass a clip path to test another file.
test clip="": build
    if [ -n "{{clip}}" ]; then export VCM_TEST_CLIP="{{clip}}"; fi; cargo test --offline --release --test vcm_tests -- --test-threads=1

# Run benchmarks; pass a clip path or filter args.
bench *args:
    cargo bench --offline --bench vcm_bench -- {{args}}

# Run benchmarks with the SDL audio sink instead of the default cpal sink.
bench-sdl *args:
    cargo bench --offline --features sdl-audio --bench vcm_bench -- {{args}}

# Run benchmarks and update benchmarks/latest.{md,json} + history.jsonl.
bench-update *args:
    ./benchmarks/update.sh {{args}}

# Play a media file: just run path/to/clip.mp4 [vcmplay flags...]
# Examples:
#   just run ~/Downloads/clip.mp4            (video + audio)
#   just run clip.mp4 --hud                  (live perf overlay)
#   just run clip.mp4 --no-audio --volume 0.5
#   just run clip.mp4 --frames 30 --capture /tmp/f
run file *args: build
    ./target/release/vcmplay "{{file}}" {{args}}

fmt:
    cargo fmt --all

# Remove build outputs.
clean:
    rm -rf target
