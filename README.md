# dmusic

A Rust library for loading and rendering style-based DirectMusic music. It reads
segments, styles, bands and DLS instruments, composes the musical events and
synthesizes PCM. It has no external dependencies, no audio device and no
background thread.

This is a Rust port of [GothicKit/dmusic](https://github.com/GothicKit/dmusic)
(revision `b73b270`). Its behavior is checked against the original Windows
DirectMusic.

## Example

```rust,no_run
use dmusic::{DirectoryResolver, Loader, Performance, Timing};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut loader = Loader::new();
    loader.add_resolver(DirectoryResolver::new("music"));
    let segment = loader.load_segment("example.sgt")?;

    let mut performance = Performance::builder()
        .sample_rate(48_000)
        .seed(42)
        .build()?;
    performance.play(segment, Timing::Measure)?;

    // Interleaved stereo: 512 frames, 1024 f32 values.
    let mut pcm = [0.0_f32; 512 * 2];
    performance.render(&mut pcm)?;
    Ok(())
}
```

The host owns the output buffers and decides when to render. Rendering advances
audio time; wall-clock time does not.

## Build

Requires Rust 1.99 or newer.

```text
cargo test
cargo run --example inspect -- path/to/score.sgt
cargo run --example render -- path/to/music score.sgt output.wav 10
```

## License

MIT Modern Variant; see [LICENSE.md](LICENSE.md).
