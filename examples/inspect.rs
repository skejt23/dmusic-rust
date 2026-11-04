//! Inspect one supported asset without preparing playback or accessing dependencies.
use dmusic::formats::{BandInstrument, TrackEvent};
use dmusic::{BandFile, DlsFile, SegmentFile, StyleFile};
use std::collections::BTreeSet;

fn band_dependencies(instruments: &[BandInstrument], files: &mut BTreeSet<String>) {
    for instrument in instruments {
        if instrument.options & 3 == 0 {
            continue;
        }
        let fallback = if instrument.options & (1 << 8) != 0 {
            Some("gm.dls")
        } else if instrument.options & (1 << 9) != 0 {
            Some("gs.dls")
        } else if instrument.options & (1 << 10) != 0 {
            Some("xg.dls")
        } else {
            None
        };
        if let Some(name) = fallback.or_else(|| {
            instrument
                .reference
                .as_ref()
                .and_then(|reference| reference.file.as_deref())
        }) {
            files.insert(name.to_owned());
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = std::path::PathBuf::from(args.next().ok_or("usage: inspect FILE [--dependencies]")?);
    let dependencies_only = args.next().is_some_and(|arg| arg == "--dependencies");
    let bytes = std::fs::read(&path)?;
    let mut dependencies = BTreeSet::new();
    match path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("sgt") => {
            let file = SegmentFile::parse(&bytes)?;
            for event in file.tracks.iter().flat_map(|track| &track.events) {
                match event {
                    TrackEvent::Style { reference, .. } => {
                        if let Some(name) = &reference.file {
                            dependencies.insert(name.clone());
                        }
                    }
                    TrackEvent::Band { band, .. } => {
                        band_dependencies(&band.instruments, &mut dependencies)
                    }
                    _ => (),
                }
            }
            if !dependencies_only {
                println!(
                    "segment name={:?} ticks={} repeats={} tracks={}",
                    file.metadata.name,
                    file.header.length,
                    file.header.repeats,
                    file.tracks.len()
                );
            }
        }
        Some("sty") => {
            let file = StyleFile::parse(&bytes)?;
            for band in &file.bands {
                band_dependencies(&band.instruments, &mut dependencies);
            }
            if !dependencies_only {
                println!(
                    "style name={:?} tempo={} bands={} parts={} patterns={}",
                    file.metadata.name,
                    file.tempo,
                    file.bands.len(),
                    file.parts.len(),
                    file.patterns.len()
                );
            }
        }
        Some("bnd") => {
            let file = BandFile::parse(&bytes)?;
            band_dependencies(&file.instruments, &mut dependencies);
            if !dependencies_only {
                println!(
                    "band name={:?} instruments={}",
                    file.metadata.name,
                    file.instruments.len()
                );
            }
        }
        Some("dls") => {
            let file = DlsFile::parse(&bytes)?;
            if !dependencies_only {
                let samples = file.waves.iter().try_fold(0usize, |sum, wave| {
                    wave.decoded_sample_count().map(|count| sum + count)
                })?;
                println!(
                    "DLS name={:?} instruments={} waves={} decoded_samples={}",
                    file.metadata.name,
                    file.instruments.len(),
                    file.waves.len(),
                    samples
                );
            }
        }
        _ => return Err("expected .sgt, .sty, .bnd, or .dls".into()),
    }
    for name in dependencies {
        println!("{name}");
    }
    Ok(())
}
