use dmusic::{
    Frames, LoadErrorKind, Loader, MemoryResolver, ParseContext, ParseLimits, Performance,
    PlaybackDiagnostic, PlaybackError, ResolveError, Resolver, Timing, TraceKind,
    formats::{DlsFile, SegmentFile, StyleFile, TrackEvent},
    riff::Chunk,
};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

const SEGMENT: &[u8] = include_bytes!("../fixtures/synthetic/parity/control.sgt");
const STYLE: &[u8] = include_bytes!("../fixtures/synthetic/parity/control.sty");
const DLS: &[u8] = include_bytes!("../fixtures/synthetic/parity/control.dls");

fn chunk(id: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut result = id.to_vec();
    result.extend((payload.len() as u32).to_le_bytes());
    result.extend(payload);
    if !payload.len().is_multiple_of(2) {
        result.push(0);
    }
    result
}

// Rebuild container sizes when a test changes a record count or adds a curve.
fn edit_chunks(bytes: &[u8], mut edit: impl FnMut(&Chunk<'_>, &mut Vec<u8>)) -> Vec<u8> {
    fn visit(
        ctx: &ParseContext,
        source: &Chunk<'_>,
        edit: &mut impl FnMut(&Chunk<'_>, &mut Vec<u8>),
    ) -> Vec<u8> {
        let mut payload = if let Some(form) = source.form {
            let mut payload = form.0.to_vec();
            for child in ctx.children(source).unwrap() {
                payload.extend(visit(ctx, &child.unwrap(), edit));
            }
            payload
        } else {
            source.data.to_vec()
        };
        edit(source, &mut payload);
        chunk(source.id.0, &payload)
    }
    let ctx = ParseContext::new("policy fixture", ParseLimits::default());
    visit(&ctx, &ctx.root(bytes).unwrap(), &mut edit)
}

fn patch(bytes: &[u8], id: &[u8; 4], offset: usize, value: &[u8]) -> Vec<u8> {
    let mut changed = 0;
    let result = edit_chunks(bytes, |source, payload| {
        if source.id.0 == *id {
            payload[offset..offset + value.len()].copy_from_slice(value);
            changed += 1;
        }
    });
    assert!(changed > 0, "fixture must contain the requested chunk");
    result
}

fn curve_style(time_offset: i16) -> Vec<u8> {
    let mut record = Vec::new();
    for value in [0_u32, 1, 20, 0] {
        record.extend(value.to_le_bytes());
    }
    for value in [time_offset, 0, 100, 64] {
        record.extend(value.to_le_bytes());
    }
    record.extend([4, 0, 7, 1]); // controller, linear, volume, reset value
    let mut table = 28_u32.to_le_bytes().to_vec();
    table.extend(record);
    let curve = chunk(*b"crve", &table);
    edit_chunks(STYLE, |source, payload| {
        if source.form.is_some_and(|form| form.0 == *b"part") {
            payload.extend(&curve);
        }
    })
}

fn prepared(segment: &[u8], style: &[u8], dls: &[u8]) -> dmusic::Segment {
    let mut files = MemoryResolver::new();
    files.insert("audit.sgt", segment);
    files.insert("audit.sty", style);
    files.insert("audit.dls", dls);
    let mut loader = Loader::new();
    loader.add_resolver(files);
    loader.load_segment("audit.sgt").unwrap()
}

fn playback(segment: dmusic::Segment, frames: u64) -> Performance {
    let mut p = Performance::builder()
        .sample_rate(48000)
        .trace_capacity(1000)
        .scripted_rng(vec![0; 128])
        .build()
        .unwrap();
    p.play(segment, Timing::Instant).unwrap();
    p.advance_frames(Frames(frames)).unwrap();
    p
}

struct MutableFiles(Rc<RefCell<HashMap<String, Vec<u8>>>>);
impl Resolver for MutableFiles {
    fn resolve(&self, name: &str) -> Result<Option<Vec<u8>>, ResolveError> {
        Ok(self.0.borrow().get(name).cloned())
    }
}

fn reject_then_repair(
    bad_name: &str,
    bad_bytes: Vec<u8>,
    repaired: &[u8],
    chain: &[&str],
    check: impl FnOnce(&LoadErrorKind),
) {
    let files = Rc::new(RefCell::new(HashMap::from([
        ("audit.sgt".to_owned(), SEGMENT.to_vec()),
        ("audit.sty".to_owned(), STYLE.to_vec()),
        ("audit.dls".to_owned(), DLS.to_vec()),
    ])));
    files.borrow_mut().insert(bad_name.to_owned(), bad_bytes);
    let mut loader = Loader::new();
    loader.add_resolver(MutableFiles(Rc::clone(&files)));
    let error = loader.load_segment("audit.sgt").unwrap_err();
    assert_eq!(error.chain, chain);
    check(&error.kind);
    files
        .borrow_mut()
        .insert(bad_name.to_owned(), repaired.to_vec());
    let ready = loader.load_segment("audit.sgt").unwrap();
    let p = playback(ready, 12000);
    assert!(
        p.trace()
            .iter()
            .any(|event| matches!(event.kind, TraceKind::NoteOn { note: 60, .. }))
    );
}

#[test]
fn unknown_commands_remain_inspectable_but_fail_preparation_and_allow_retry() {
    for command in [6, 255] {
        // Four-byte record size, then the command byte at record offset seven.
        let bytes = patch(SEGMENT, b"cmnd", 4 + 7, &[command]);
        let raw = SegmentFile::parse(&bytes).unwrap();
        assert!(
            raw.tracks.iter().flat_map(|track| &track.events).any(
                |event| matches!(event, TrackEvent::Command(value) if value.command == command)
            )
        );
        reject_then_repair("audit.sgt", bytes, SEGMENT, &["audit.sgt"], |kind| {
            assert!(
                matches!(kind, LoadErrorKind::Prepare(PlaybackError::Unsupported(why))
                if why == &format!("command {command}"))
            );
        });
    }
}

#[test]
fn unknown_curves_and_variation_modes_fail_preparation_without_losing_raw_values() {
    let curves = curve_style(0);
    for (field, expected) in [(24, "curve event type 9"), (25, "curve shape 9")] {
        let bytes = patch(&curves, b"crve", 4 + field, &[9]);
        let raw = StyleFile::parse(&bytes).unwrap();
        let curve = &raw.parts[0].curves[0];
        assert_eq!(
            if field == 24 {
                curve.event_type
            } else {
                curve.curve_shape
            },
            9
        );
        reject_then_repair(
            "audit.sty",
            bytes,
            &curves,
            &["audit.sgt", "audit.sty"],
            |kind| {
                assert!(
                    matches!(kind, LoadErrorKind::Prepare(PlaybackError::Unsupported(why))
                    if why == expected)
                );
            },
        );
    }
    for mode in [5, 255] {
        let bytes = patch(STYLE, b"prfc", 21, &[mode]);
        let raw = StyleFile::parse(&bytes).unwrap();
        assert!(
            raw.patterns
                .iter()
                .flat_map(|pattern| &pattern.parts)
                .all(|part| part.random_variation == mode)
        );
        reject_then_repair(
            "audit.sty",
            bytes,
            STYLE,
            &["audit.sgt", "audit.sty"],
            |kind| {
                assert!(
                    matches!(kind, LoadErrorKind::Prepare(PlaybackError::Unsupported(why))
                    if why == &format!("variation selection mode {mode}"))
                );
            },
        );
    }
}

#[test]
fn negative_initial_pickups_clamp_note_and_curve_starts_and_keep_full_durations() {
    let style = curve_style(-10);
    let style = patch(&style, b"note", 4 + 12, &(-10_i16).to_le_bytes());
    let negative = playback(prepared(SEGMENT, &style, DLS), 12000);
    let baseline = playback(prepared(SEGMENT, &curve_style(0), DLS), 12000);
    assert_eq!(negative.trace(), baseline.trace());
    let notes: Vec<_> = negative
        .trace()
        .iter()
        .filter_map(|event| match event.kind {
            TraceKind::NoteOn { note, .. } => Some((event.tick.0, event.frame.0, note, true)),
            TraceKind::NoteOff { note, .. } => Some((event.tick.0, event.frame.0, note, false)),
            _ => None,
        })
        .collect();
    assert_eq!(notes, [(0, 0, 60, true), (383, 11969, 60, false)]);
    let controls: Vec<_> = negative
        .trace()
        .iter()
        .filter_map(|event| match event.kind {
            TraceKind::Control { cc: 7, value, .. } => Some((event.tick.0, value)),
            _ => None,
        })
        .collect();
    assert_eq!(
        controls,
        [(0, 0.), (5, 25. / 127.), (10, 50. / 127.), (15, 75. / 127.)]
    );
}

#[test]
fn scalar_octave_adjustments_and_style_suppression_preserve_valid_keys() {
    let style = edit_chunks(STYLE, |source, payload| {
        if source.id.0 != *b"note" {
            return;
        }
        let original = payload[4..].to_vec();
        *payload = 22_u32.to_le_bytes().to_vec();
        // Scalar correction succeeds for both representations. DirectMusic styles emit
        // corrected direct MIDI, but suppress corrected MusicValue notes.
        // Keep over-chord and both octave-correction directions diagnosed.
        for (grid, mode, value) in [
            (0_u32, 0, 60_u16),
            (1, 0, 128),
            (1, 0, 255),
            (1, 0, 316),
            (1, 10, 0xd000),
            (1, 10, 0x0000),
            (1, 10, 0x6f00),
            (4, 0, 64),
        ] {
            let mut record = original.clone();
            record[..4].copy_from_slice(&grid.to_le_bytes());
            record[14..16].copy_from_slice(&value.to_le_bytes());
            record[21] = mode;
            payload.extend(record);
        }
    });
    let p = playback(prepared(SEGMENT, &style, DLS), 40000);
    let notes: Vec<_> = p
        .trace()
        .iter()
        .filter_map(|event| match event.kind {
            TraceKind::NoteOn { note, .. } => Some((event.tick.0, note, true)),
            TraceKind::NoteOff { note, .. } => Some((event.tick.0, note, false)),
            _ => None,
        })
        .collect();
    assert_eq!(
        notes,
        [
            (0, 60, true),
            (192, 116, true),
            (192, 123, true),
            (192, 124, true),
            (383, 60, false),
            (575, 116, false),
            (575, 123, false),
            (575, 124, false),
            (768, 64, true),
            (1151, 64, false)
        ]
    );
    // Diagnostics are deduplicated by kind; note/offs above prove omissions.
    assert_eq!(
        p.diagnostics()
            .iter()
            .filter(|value| **value == PlaybackDiagnostic::IgnoredNote)
            .count(),
        1
    );
}

#[test]
fn reversed_velocity_ranges_are_strict_and_only_zero_endpoints_expand() {
    let reversed = patch(DLS, b"rgnh", 4, &[100, 0, 50, 0]);
    let error = DlsFile::parse(&reversed).unwrap_err();
    assert!(error.to_string().contains("invalid MIDI region range"));
    reject_then_repair(
        "audit.dls",
        reversed,
        DLS,
        &["audit.sgt", "audit.sty", "audit.dls"],
        |kind| {
            assert!(matches!(kind, LoadErrorKind::Parse(error)
                if error.to_string().contains("invalid MIDI region range")));
        },
    );
    // DirectMusic treats 0..0 as unrestricted, while nonzero equal endpoints
    // select only that velocity. Reversed ranges are still rejected.
    for (value, sounding) in [(0_u16, true), (50, false), (100, true)] {
        let bytes = value.to_le_bytes();
        let equal = patch(DLS, b"rgnh", 4, &[bytes[0], bytes[1], bytes[0], bytes[1]]);
        let mut p = playback(prepared(SEGMENT, STYLE, &equal), 0);
        let mut pcm = [0.; 1024];
        p.render(&mut pcm).unwrap();
        assert_eq!(pcm.iter().any(|sample| sample.abs() > 0.01), sounding);
    }
}

#[test]
fn missing_patch_prepares_a_diagnosed_audible_default() {
    let style = patch(STYLE, b"bins", 0, &1_u32.to_le_bytes());
    assert_eq!(
        StyleFile::parse(&style).unwrap().bands[0].instruments[0].patch,
        1
    );
    assert_eq!(DlsFile::parse(DLS).unwrap().instruments[0].patch, 0);
    let segment = prepared(SEGMENT, &style, DLS);
    assert!(segment.diagnostics().iter().any(|diagnostic| matches!(
        &diagnostic.kind,
        dmusic::DiagnosticKind::Unsupported(why)
            if why.contains("channel 0: missing DLS bank 0, patch 1")
                && why.contains("sorted default instrument 0")
    )));
    let mut p = playback(segment, 0);
    let mut pcm = [0.; 1024];
    p.render(&mut pcm).unwrap();
    assert!(pcm.iter().any(|sample| sample.abs() > 0.01));
}

#[test]
fn empty_initial_and_repeat_spans_remain_raw_inspectable_but_cannot_prepare() {
    for header in [
        [0_u32, 0, 0, 0, 0, 0],
        [0, 20000, 20000, 0, 0, 0],
        [1, 20000, 0, 20000, 0, 0],
        [1, 20000, 0, 100, 100, 0],
    ] {
        let bytes = patch(
            SEGMENT,
            b"segh",
            0,
            &header
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let raw = SegmentFile::parse(&bytes).unwrap();
        assert_eq!(raw.header.length, header[1]);
        assert_eq!(raw.header.repeats, header[0]);
        reject_then_repair("audit.sgt", bytes, SEGMENT, &["audit.sgt"], |kind| {
            assert!(
                matches!(kind, LoadErrorKind::Prepare(PlaybackError::InvalidData(why))
                if why == "segment playback span is empty")
            );
        });
    }
    // A dormant empty loop is harmless when the segment does not repeat.
    let unused_loop = patch(SEGMENT, b"segh", 12, &20000_u32.to_le_bytes());
    let p = playback(prepared(&unused_loop, STYLE, DLS), 12000);
    assert!(p.is_playing());
}
