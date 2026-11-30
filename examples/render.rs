//! Render an authorized local segment to IEEE-float WAV or raw f32le PCM.
use dmusic::{DirectoryResolver, Loader, Performance, Timing, TraceKind};
use std::{
    error::Error,
    fs::{self, File},
    io::{BufWriter, Write},
    path::PathBuf,
};

fn main() -> Result<(), Box<dyn Error>> {
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    if arguments.len() < 3 || arguments.len() > 6 {
        return Err("usage: render MUSIC_DIRECTORY SEGMENT OUTPUT.wav [SECONDS] [SAMPLE_RATE] [BLOCK_FRAMES]; .f32le writes raw PCM; DMUSIC_TRACE optionally names a new trace file; DMUSIC_VOICES optionally sets the port's voice count (default 32)".into());
    }
    let root = PathBuf::from(&arguments[0]);
    let output = PathBuf::from(&arguments[2]);
    let seconds: f64 = arguments.get(3).map_or(Ok(10.0), |value| value.parse())?;
    let rate: u32 = arguments.get(4).map_or(Ok(48_000), |value| value.parse())?;
    let block: usize = arguments.get(5).map_or(Ok(256), |value| value.parse())?;
    if !seconds.is_finite() || seconds <= 0.0 || rate == 0 || !(1..=65_536).contains(&block) {
        return Err("duration, sample rate, and block size must be positive and bounded".into());
    }
    let frame_count = (seconds * f64::from(rate)).round();
    if frame_count < 1.0 || frame_count > f64::from((u32::MAX - 36) / 8) {
        return Err("output exceeds WAV size limit".into());
    }
    let frame_count = frame_count as u64;
    let mut directories = vec![root];
    let mut index = 0;
    while index < directories.len() {
        let mut children = fs::read_dir(&directories[index])?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?;
        children.retain(|path| path.is_dir() && !path.is_symlink());
        children.sort();
        directories.extend(children);
        index += 1;
        if directories.len() > 4096 {
            return Err("music directory nesting exceeds example limit".into());
        }
    }
    let mut loader = Loader::new();
    for directory in directories {
        loader.add_resolver(DirectoryResolver::new(directory));
    }
    let segment = loader.load_segment(&arguments[1])?;
    println!(
        "Loaded {:?}: {} ticks, {} diagnostics, {} cached assets",
        segment.name(),
        segment.length_ticks(),
        segment.diagnostics().len(),
        loader.cached_asset_count()
    );
    let trace_path = std::env::var_os("DMUSIC_TRACE");
    let mut builder = Performance::builder().sample_rate(rate).seed(0);
    if std::env::var("DMUSIC_SCRIPTED_RNG").as_deref() == Ok("1") {
        let script = [0, 1, 0x8000_0000, u32::MAX, 2, 7, 0x1234_5678, 42];
        builder =
            builder.scripted_rng(script.into_iter().cycle().take(131_072).collect::<Vec<_>>());
    }
    if trace_path.is_some() {
        builder = builder.trace_capacity(1_000_000);
    }
    if let Ok(voices) = std::env::var("DMUSIC_VOICES") {
        builder = builder.voices(voices.parse()?);
    }
    let mut performance = builder.build()?;
    performance.play(segment, Timing::Instant)?;
    let mut file = BufWriter::new(File::create(&output)?);
    let raw = output
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("f32le"));
    if !raw {
        let bytes = (frame_count * 8) as u32;
        file.write_all(b"RIFF")?;
        file.write_all(&(bytes + 36).to_le_bytes())?;
        file.write_all(b"WAVEfmt ")?;
        file.write_all(&16u32.to_le_bytes())?;
        file.write_all(&3u16.to_le_bytes())?;
        file.write_all(&2u16.to_le_bytes())?;
        file.write_all(&rate.to_le_bytes())?;
        file.write_all(&(rate * 8).to_le_bytes())?;
        file.write_all(&8u16.to_le_bytes())?;
        file.write_all(&32u16.to_le_bytes())?;
        file.write_all(b"data")?;
        file.write_all(&bytes.to_le_bytes())?;
    }
    let mut buffer = vec![0.0f32; block * 2];
    let mut remaining = frame_count;
    let mut peak = 0.0f32;
    let mut squares = 0.0f64;
    while remaining > 0 {
        let count = (remaining.min(block as u64) as usize) * 2;
        performance.render(&mut buffer[..count])?;
        for value in &buffer[..count] {
            if !value.is_finite() {
                return Err("renderer emitted a nonfinite sample".into());
            }
            peak = peak.max(value.abs());
            squares += f64::from(*value) * f64::from(*value);
            file.write_all(&value.to_le_bytes())?;
        }
        remaining -= count as u64 / 2;
    }
    file.flush()?;
    if let Some(path) = trace_path {
        // Refuse an existing trace target, including an alias of the output.
        // Opening with create_new prevents truncating the completed PCM file.
        let mut trace = BufWriter::new(File::options().write(true).create_new(true).open(path)?);
        for event in performance.trace() {
            let detail = match &event.kind {
                TraceKind::NoteOn {
                    channel,
                    note,
                    velocity,
                } => format!(
                    "\"kind\":\"event\",\"type\":0,\"on\":true,\"channel\":{channel},\"note\":{note},\"velocity\":{velocity}"
                ),
                TraceKind::NoteOff { channel, note } => {
                    format!(
                        "\"kind\":\"event\",\"type\":0,\"on\":false,\"channel\":{channel},\"note\":{note}"
                    )
                }
                TraceKind::Tempo(value) => {
                    format!("\"kind\":\"event\",\"type\":6,\"tempo\":{value}")
                }
                TraceKind::Pattern { index, sequence } => {
                    format!("\"kind\":\"pattern\",\"index\":{index},\"sequence\":{sequence}")
                }
                TraceKind::Variation { mask, channel, .. } => {
                    format!("\"kind\":\"variation\",\"mask\":{mask},\"channel\":{channel}")
                }
                TraceKind::Command { command, groove } => {
                    format!(
                        "\"kind\":\"event\",\"type\":8,\"command\":{command},\"groove\":{groove}"
                    )
                }
                TraceKind::Style { .. } => "\"kind\":\"event\",\"type\":4".to_owned(),
                TraceKind::Band { .. } => "\"kind\":\"event\",\"type\":5".to_owned(),
                TraceKind::SegmentStarted { iteration, .. } => {
                    format!("\"kind\":\"event\",\"type\":3,\"iteration\":{iteration}")
                }
                TraceKind::Control {
                    channel,
                    cc,
                    value,
                    reset,
                } => {
                    format!(
                        "\"kind\":\"event\",\"type\":1,\"channel\":{channel},\"control\":{cc},\"value\":{value},\"reset\":{},\"reset_value\":{}",
                        reset.is_some(),
                        reset.unwrap_or(*value)
                    )
                }
                TraceKind::PitchBend {
                    channel,
                    value,
                    reset,
                } => {
                    format!(
                        "\"kind\":\"event\",\"type\":2,\"channel\":{channel},\"value\":{value},\"reset\":{},\"reset_value\":{}",
                        reset.is_some(),
                        reset.unwrap_or(*value)
                    )
                }
                TraceKind::Chord(chord) => {
                    let subchords = chord.subchords.iter().map(|chord| format!(
                        "{{\"chord_pattern\":{},\"scale_pattern\":{},\"inversions\":{},\"levels\":{},\"chord_root\":{},\"scale_root\":{}}}",
                        chord.chord_pattern, chord.scale_pattern, chord.inversion_points, chord.levels, chord.chord_root, chord.scale_root,
                    )).collect::<Vec<_>>().join(",");
                    format!("\"kind\":\"event\",\"type\":7,\"subchords\":[{subchords}]")
                }
                TraceKind::Stopped => "\"kind\":\"stopped\"".to_owned(),
                TraceKind::AllNotesOff => "\"kind\":\"all_notes_off\"".to_owned(),
                TraceKind::Reset => "\"kind\":\"reset\"".to_owned(),
                _ => "\"kind\":\"other\"".to_owned(),
            };
            writeln!(
                trace,
                "{{\"frame\":{},\"tick\":{},\"rng_draws\":{},{detail}}}",
                event.frame.0, event.tick.0, event.rng_draws
            )?;
        }
        trace.flush()?;
    }
    println!(
        "Rendered {frame_count} stereo frames at {rate} Hz; peak {peak:.7}, RMS {:.7}; {}",
        (squares / (frame_count * 2) as f64).sqrt(),
        output.display()
    );
    Ok(())
}
