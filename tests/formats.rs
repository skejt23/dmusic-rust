use dmusic::formats::*;
use dmusic::{ParseErrorKind, ParseLimits};

fn chunk(id: &[u8; 4], bytes: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend((bytes.len() as u32).to_le_bytes());
    out.extend(bytes);
    if !bytes.len().is_multiple_of(2) {
        out.push(0);
    }
    out
}
fn container(id: &[u8; 4], form: &[u8; 4], chunks: &[Vec<u8>]) -> Vec<u8> {
    let mut out = form.to_vec();
    for c in chunks {
        out.extend(c);
    }
    chunk(id, &out)
}
fn dwords(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}
fn sample_loop(start: u32, length: u32) -> Vec<u8> {
    let mut out = 20u32.to_le_bytes().to_vec();
    out.extend(60u16.to_le_bytes());
    out.extend((-5i16).to_le_bytes());
    out.extend(dwords(&[0, 0, 1, 16, 0, start, length]));
    chunk(b"wsmp", &out)
}
fn pcm_format(channels: u16) -> Vec<u8> {
    let mut bytes = 1u16.to_le_bytes().to_vec();
    bytes.extend(channels.to_le_bytes());
    bytes.extend(dwords(&[22050, 22050 * u32::from(channels) * 2]));
    bytes.extend((channels * 2).to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    chunk(b"fmt ", &bytes)
}
fn adpcm_format(block: u16, samples: u16) -> Vec<u8> {
    let mut bytes = 2u16.to_le_bytes().to_vec();
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(dwords(&[22050, 11025]));
    bytes.extend(block.to_le_bytes());
    bytes.extend(4u16.to_le_bytes());
    bytes.extend(32u16.to_le_bytes());
    bytes.extend(samples.to_le_bytes());
    bytes.extend(7u16.to_le_bytes());
    for (a, b) in [
        (256i16, 0i16),
        (512, -256),
        (0, 0),
        (192, 64),
        (240, 0),
        (460, -208),
        (392, -232),
    ] {
        bytes.extend(a.to_le_bytes());
        bytes.extend(b.to_le_bytes());
    }
    chunk(b"fmt ", &bytes)
}
fn dls(waves: &[Vec<u8>], offsets: &[u32]) -> Vec<u8> {
    let mut table = dwords(&[8, offsets.len() as u32]);
    table.extend(dwords(offsets));
    container(
        b"RIFF",
        b"DLS ",
        &[
            chunk(b"colh", &dwords(&[0])),
            chunk(b"ptbl", &table),
            container(b"LIST", b"wvpl", waves),
        ],
    )
}
fn wave(format: Vec<u8>, bytes: &[u8], extra: &[Vec<u8>]) -> Vec<u8> {
    let mut chunks = vec![format, chunk(b"data", bytes)];
    chunks.extend_from_slice(extra);
    container(b"LIST", b"wave", &chunks)
}

#[test]
fn pcm_decoding_preserves_reference_normalization_and_pool_mapping() {
    let a = wave(pcm_format(1), &[0, 128, 0, 0, 255, 127], &[]);
    let b = wave(pcm_format(1), &[1, 0, 255, 255], &[]);
    let bytes = dls(&[a.clone(), b], &[a.len() as u32, 0]);
    let parsed = DlsFile::parse(&bytes).unwrap();
    assert_eq!(parsed.wave_index(0), Some(1));
    assert_eq!(parsed.wave_index(1), Some(0));
    assert_eq!(
        parsed.waves[0].decode().unwrap(),
        vec![-32768.0 / 32767.0, 0.0, 1.0]
    );
}

#[test]
fn microsoft_adpcm_decodes_signed_prediction_and_nibble_adaptation() {
    // Predictor 0, delta 16, prior samples -50 and -100. Nibbles 1,-1,7,-8.
    let bytes = wave(
        adpcm_format(9, 6),
        &[0, 16, 0, 206, 255, 156, 255, 0x1f, 0x78],
        &[],
    );
    let parsed = DlsFile::parse(&dls(&[bytes], &[0])).unwrap();
    let expected = [-100, -50, -34, -50, 62, -242].map(|v| v as f32 / 32767.0);
    assert_eq!(parsed.waves[0].decode().unwrap(), expected);
    assert_eq!(parsed.waves[0].decoded_sample_count().unwrap(), 6);
}

#[test]
fn microsoft_adpcm_negative_delta_matches_signed_reference_header() {
    let bytes = wave(adpcm_format(8, 4), &[0, 240, 255, 0, 0, 0, 0, 0x11], &[]);
    let parsed = DlsFile::parse(&dls(&[bytes], &[0])).unwrap();
    assert_eq!(
        parsed.waves[0].decode().unwrap(),
        [0.0, 0.0, -16.0 / 32767.0, 0.0]
    );
}

#[test]
fn invalid_predictors_partial_blocks_and_mismatched_headers_are_rejected() {
    for bytes in [
        wave(adpcm_format(8, 4), &[7, 16, 0, 0, 0, 0, 0, 0], &[]),
        wave(adpcm_format(8, 5), &[0, 16, 0, 0, 0, 0, 0, 0], &[]),
        wave(pcm_format(2), &[0, 0], &[]),
    ] {
        assert!(DlsFile::parse(&dls(&[bytes], &[0])).is_err());
    }
}

#[test]
fn partial_adpcm_tail_is_explicit_and_matches_reference_complete_blocks() {
    let bytes = wave(
        adpcm_format(8, 4),
        &[0, 16, 0, 0, 0, 0, 0, 0, 0xff, 0xff],
        &[],
    );
    let parsed = DlsFile::parse(&dls(&[bytes], &[0])).unwrap();
    let w = &parsed.waves[0];
    assert_eq!(w.decode().unwrap(), [0.0; 4]);
    assert!(
        w.metadata
            .diagnostics
            .iter()
            .any(|d| matches!(d.kind, dmusic::DiagnosticKind::TrailingBytes(2)))
    );
}

#[test]
fn adpcm_loop_in_ignored_tail_is_preserved_with_diagnostic() {
    let bytes = wave(
        adpcm_format(8, 4),
        &[0, 16, 0, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 0, 0],
        &[sample_loop(1, 5)],
    );
    let parsed = DlsFile::parse(&dls(&[bytes], &[0])).unwrap();
    let w = &parsed.waves[0];
    assert_eq!(w.decoded_sample_count().unwrap(), 4);
    assert_eq!(
        w.sample.as_ref().unwrap().loops[0],
        SampleLoop {
            kind: 0,
            start: 1,
            length: 5
        }
    );
    assert!(
        w.metadata
            .diagnostics
            .iter()
            .any(|d| matches!(d.kind, dmusic::DiagnosticKind::Unsupported(_)))
    );
}

#[test]
fn wave_loops_use_frame_bounds_and_signed_fine_tuning() {
    let bytes = wave(pcm_format(1), &[0; 8], &[sample_loop(1, 3)]);
    let parsed = DlsFile::parse(&dls(&[bytes], &[0])).unwrap();
    assert_eq!(parsed.waves[0].sample.as_ref().unwrap().fine_tune, -5);
    let invalid = wave(pcm_format(1), &[0; 8], &[sample_loop(1, 4)]);
    assert!(DlsFile::parse(&dls(&[invalid], &[0])).is_err());
}

#[test]
fn total_decoded_wave_limit_precedes_decoding() {
    let a = wave(pcm_format(1), &[0; 8], &[]);
    let b = wave(pcm_format(1), &[0; 8], &[]);
    let bytes = dls(&[a.clone(), b], &[0, a.len() as u32]);
    let limits = ParseLimits {
        max_decoded_bytes: 24,
        ..ParseLimits::default()
    };
    let error = DlsFile::parse_with_limits(&bytes, "budget.dls", limits).unwrap_err();
    assert!(matches!(error.kind, ParseErrorKind::LimitExceeded { .. }));
    assert_eq!(error.asset, "budget.dls");
}

fn segment(tracks: Vec<Vec<u8>>) -> Vec<u8> {
    container(
        b"RIFF",
        b"DMSG",
        &[
            chunk(b"segh", &dwords(&[0, 3072, 0, 0, 0, 0])),
            container(b"LIST", b"trkl", &tracks),
        ],
    )
}
fn track(children: &[Vec<u8>]) -> Vec<u8> {
    container(b"RIFF", b"DMTK", children)
}

#[test]
fn versioned_track_records_preserve_order_and_normalize_reference_fields() {
    let mut tempo = dwords(&[20]);
    tempo.extend(dwords(&[0, 0]));
    tempo.extend(120.0f64.to_le_bytes());
    tempo.extend([1, 2, 3, 4]);
    let mut commands = dwords(&[12]);
    commands.extend(dwords(&[768]));
    commands.extend([1, 0, 2, 0, 80, 101, 255, 0]);
    commands.extend(dwords(&[0xffff_ffff]));
    commands.extend([0, 0, 0, 0, 50, 25, 5, 0]);
    let parsed = SegmentFile::parse(&segment(vec![track(&[
        chunk(b"tetr", &tempo),
        chunk(b"cmnd", &commands),
        chunk(b"xxxx", &[]),
    ])]))
    .unwrap();
    assert_eq!(
        parsed.tracks[0]
            .events
            .iter()
            .map(TrackEvent::time)
            .collect::<Vec<_>>(),
        [0, 768, -1]
    );
    match &parsed.tracks[0].events[1] {
        TrackEvent::Command(c) => {
            assert_eq!(c.groove_range, 0);
            assert_eq!(c.repeat_mode, 0);
        }
        _ => panic!("command missing"),
    }
    match &parsed.tracks[0].events[2] {
        TrackEvent::Command(c) => {
            assert_eq!(c.groove_range, 24);
            assert_eq!(c.repeat_mode, 5);
        }
        _ => panic!("command missing"),
    }
    assert_eq!(parsed.tracks[0].unsupported_chunks[0].0, *b"xxxx");
}

#[test]
fn zero_or_partial_records_missing_headers_and_nonfinite_tempo_fail() {
    for bytes in [dwords(&[0]), dwords(&[16, 0]), {
        let mut t = dwords(&[16, 0, 0]);
        t.extend(f64::NAN.to_le_bytes());
        t
    }] {
        assert!(SegmentFile::parse(&segment(vec![track(&[chunk(b"tetr", &bytes)])])).is_err());
    }
    assert!(SegmentFile::parse(&container(b"RIFF", b"DMSG", &[])).is_err());
    assert!(StyleFile::parse(&container(b"RIFF", b"DMST", &[])).is_err());
}

#[test]
fn compressed_note_ranges_match_all_transition_boundaries() {
    for (input, output) in [
        (0, 0),
        (190, 190),
        (191, 195),
        (212, 300),
        (213, 310),
        (232, 500),
        (233, 550),
        (255, 1650),
    ] {
        assert_eq!(corrected_note_range(input), output);
    }
}

#[test]
fn dependency_complete_original_fixture_fields_are_owned_and_exact() {
    let segment = SegmentFile::parse(include_bytes!("../fixtures/synthetic/original.sgt")).unwrap();
    assert_eq!(segment.metadata.name.as_deref(), Some("Original Segment"));
    assert_eq!(segment.header.length, 6144);
    assert_eq!(segment.tracks.len(), 4);
    match &segment.tracks[0].events[0] {
        TrackEvent::Style { time, reference } => {
            assert_eq!(*time, -1);
            assert_eq!(reference.file.as_deref(), Some("original.sty"));
        }
        _ => panic!("missing style event"),
    }
    let style = StyleFile::parse(include_bytes!("../fixtures/synthetic/original.sty")).unwrap();
    assert_eq!(style.tempo, 120.0);
    assert_eq!(style.time_signature, TimeSignature::default());
    assert_eq!(style.parts.len(), 1);
    assert_eq!(style.parts[0].notes.len(), 2);
    assert_eq!(style.parts[0].notes[1].music_value, 64);
    assert_eq!(
        style
            .patterns
            .iter()
            .map(|p| p.embellishment)
            .collect::<Vec<_>>(),
        [0, 1, 2, 4, 8]
    );
    assert_eq!(style.patterns[0].parts[0].part_id, style.parts[0].part_id);
    let band = BandFile::parse(include_bytes!("../fixtures/synthetic/original.bnd")).unwrap();
    assert_eq!(
        band.instruments[0]
            .reference
            .as_ref()
            .unwrap()
            .file
            .as_deref(),
        Some("original.dls")
    );
    assert_eq!(band.instruments[0].options, 97);
    let dls = DlsFile::parse(include_bytes!("../fixtures/synthetic/original.dls")).unwrap();
    assert_eq!(dls.instruments[0].regions[0].range_high, 127);
    assert_eq!(dls.waves[0].decode().unwrap().len(), 256);
    assert_eq!(dls.waves[0].sample.as_ref().unwrap().loops[0].length, 256);
}

#[test]
fn decision_fixture_preserves_chords_curves_and_randomization_fields() {
    let segment =
        SegmentFile::parse(include_bytes!("../fixtures/synthetic/decisions.sgt")).unwrap();
    let chord = segment
        .tracks
        .iter()
        .flat_map(|t| &t.events)
        .find_map(|e| {
            if let TrackEvent::Chord(c) = e {
                Some(c)
            } else {
                None
            }
        })
        .unwrap();
    assert_eq!(chord.name, "C");
    assert_eq!(chord.time, 0);
    assert!(!chord.silent);
    assert_eq!(chord.subchords.len(), 1);
    assert_eq!(
        chord.subchords[0],
        SubChord {
            chord_pattern: 145,
            scale_pattern: 11229877,
            inversion_points: 0,
            levels: 1,
            chord_root: 60,
            scale_root: 0
        }
    );
    let style = StyleFile::parse(include_bytes!("../fixtures/synthetic/decisions.sty")).unwrap();
    let p = &style.parts[0];
    assert_eq!(
        (
            p.notes[0].time_range,
            p.notes[0].duration_range,
            p.notes[0].velocity_range
        ),
        (4, 6, 2)
    );
    assert_eq!(p.curves.len(), 1);
    assert_eq!(
        p.curves[0],
        Curve {
            grid_start: 2,
            variation: 1,
            duration: 20,
            reset_duration: 0,
            time_offset: 0,
            start_value: 32,
            end_value: 100,
            reset_value: 127,
            event_type: 4,
            curve_shape: 0,
            cc_data: 10,
            flags: 1
        }
    );
}

#[test]
fn truncating_each_original_fixture_at_every_byte_is_an_error() {
    type ParseFixture = fn(&[u8]) -> Result<(), dmusic::ParseError>;
    let inputs: [(&[u8], ParseFixture); 4] = [
        (include_bytes!("../fixtures/synthetic/original.sgt"), |b| {
            SegmentFile::parse(b).map(|_| ())
        }),
        (include_bytes!("../fixtures/synthetic/original.sty"), |b| {
            StyleFile::parse(b).map(|_| ())
        }),
        (include_bytes!("../fixtures/synthetic/original.bnd"), |b| {
            BandFile::parse(b).map(|_| ())
        }),
        (include_bytes!("../fixtures/synthetic/original.dls"), |b| {
            DlsFile::parse(b).map(|_| ())
        }),
    ];
    for (bytes, parse) in inputs {
        for cut in 0..bytes.len() {
            assert!(parse(&bytes[..cut]).is_err(), "cut={cut}");
        }
    }
}

#[test]
fn all_parser_entrypoints_reject_arbitrary_bounded_input_without_panicking() {
    let mut state = 7u32;
    for length in 0..128 {
        let bytes = (0..length)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 24) as u8
            })
            .collect::<Vec<_>>();
        assert!(SegmentFile::parse(&bytes).is_err());
        assert!(StyleFile::parse(&bytes).is_err());
        assert!(BandFile::parse(&bytes).is_err());
        assert!(DlsFile::parse(&bytes).is_err());
    }
}

#[test]
#[ignore = "requires a user-provided local DirectMusic asset directory"]
fn inspect_external_asset_corpus() {
    let root =
        std::path::PathBuf::from(std::env::var_os("DMUSIC_CORPUS").expect("set DMUSIC_CORPUS"));
    let mut paths = vec![root];
    let mut counts = [0usize; 4];
    let mut failures = Vec::new();
    while let Some(path) = paths.pop() {
        if path.is_dir() {
            paths.extend(std::fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
            continue;
        }
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let kind = match extension.as_str() {
            "sgt" => 0,
            "sty" => 1,
            "bnd" => 2,
            "dls" => 3,
            _ => continue,
        };
        let bytes = std::fs::read(&path).unwrap();
        let result = match kind {
            0 => SegmentFile::parse(&bytes).map(|_| ()),
            1 => StyleFile::parse(&bytes).map(|_| ()),
            2 => BandFile::parse(&bytes).map(|_| ()),
            _ => DlsFile::parse(&bytes).and_then(|d| {
                for w in d.waves {
                    w.decode()?;
                }
                Ok(())
            }),
        };
        counts[kind] += 1;
        if let Err(error) = result {
            failures.push(format!("{}: {error}", path.display()));
        }
    }
    eprintln!("parsed corpus counts sgt/sty/bnd/dls: {counts:?}");
    assert!(counts.iter().sum::<usize>() > 0, "no assets found");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
