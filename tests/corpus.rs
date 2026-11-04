//! Explicit opt-in check against the user's local game installation.
use dmusic::{DirectoryResolver, Loader, Performance, Timing};
use std::path::PathBuf;

#[test]
#[ignore = "requires DMUSIC_CORPUS; renders every local segment for twenty seconds"]
fn all_real_segments_render_finite_audio() {
    let root = PathBuf::from(std::env::var_os("DMUSIC_CORPUS").expect("set DMUSIC_CORPUS"));
    let mut directories = vec![root];
    let mut index = 0;
    while index < directories.len() {
        let mut children = std::fs::read_dir(&directories[index])
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir() && !path.is_symlink())
            .collect::<Vec<_>>();
        children.sort();
        directories.extend(children);
        index += 1;
        assert!(directories.len() <= 4096, "corpus directory limit");
    }
    let mut complete = 0;
    let mut total_nonzero = 0u64;
    for directory in &directories {
        let mut loader = Loader::new();
        loader.add_resolver(DirectoryResolver::new(directory));
        for fallback in &directories {
            if fallback != directory {
                loader.add_resolver(DirectoryResolver::new(fallback));
            }
        }
        let mut segments = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("sgt"))
            })
            .collect::<Vec<_>>();
        segments.sort();
        for path in segments {
            let name = path.file_name().unwrap().to_str().unwrap();
            let segment = loader
                .load_segment(name)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let mut performance = Performance::builder()
                .sample_rate(48_000)
                .seed(42)
                .build()
                .unwrap();
            performance.play(segment, Timing::Instant).unwrap();
            let mut buffer = [0.0f32; 512];
            let mut remaining = 48_000 * 20usize;
            let mut peak = 0.0f32;
            let mut nonzero = 0u64;
            while remaining > 0 {
                let frames = remaining.min(256);
                performance
                    .render(&mut buffer[..frames * 2])
                    .unwrap_or_else(|error| {
                        panic!("{name}, frame {}: {error}", 48_000 * 20 - remaining)
                    });
                for sample in &buffer[..frames * 2] {
                    assert!(sample.is_finite(), "{name}");
                    peak = peak.max(sample.abs());
                    nonzero += u64::from(*sample != 0.0);
                }
                remaining -= frames;
            }
            assert_eq!(performance.position().0, 960_000, "{name}");
            println!(
                "{name}: frames=960000 peak={peak:.7} nonzero={nonzero} diagnostics={:?}",
                performance.diagnostics()
            );
            total_nonzero += nonzero;
            complete += 1;
        }
    }
    assert!(complete > 0);
    assert!(total_nonzero > 0);
    println!("rendered finite output for {complete} real segments, 20 seconds each");
}
