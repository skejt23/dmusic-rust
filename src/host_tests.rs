use super::*;
use crate::{
    Loader,
    loader::{PreparedSegment, PreparedStyle},
};
use std::sync::atomic::{AtomicUsize, Ordering};
fn source() -> Segment {
    let root = std::path::PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/synthetic/dm-inversion-host"
    ));
    let cases = std::fs::read_to_string(root.join("cases.tsv")).unwrap();
    let row: Vec<_> = cases.lines().next().unwrap().split('\t').collect();
    let mut memory = crate::MemoryResolver::new();
    for (name, path) in [
        ("tone.sgt", root.join(row[1])),
        ("tone.sty", root.join(row[2])),
        (
            "tone.dls",
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(row[3]),
        ),
    ] {
        memory.insert(name, std::fs::read(path).unwrap());
    }
    let mut loader = Loader::new();
    loader.add_resolver(memory);
    loader.load_segment("tone.sgt").unwrap()
}
fn changed(mutator: impl FnOnce(&mut crate::formats::StyleFile), length: Option<u32>) -> Segment {
    let s = source();
    let mut file = s.0.file.clone();
    if let Some(n) = length {
        file.header.length = n;
    }
    let mut events = s.0.events.clone();
    let mut mutate = Some(mutator);
    for e in &mut events {
        if let PreparedEventKind::Style(style) = &mut e.kind {
            let mut f = style.file.clone();
            mutate.take().unwrap()(&mut f);
            *style = Arc::new(PreparedStyle {
                file: f,
                bands: style.bands.clone(),
            });
        }
    }
    Segment(Arc::new(PreparedSegment {
        file,
        events,
        diagnostics: vec![],
        duration: s.0.duration,
    }))
}
fn player() -> Performance {
    Performance::builder()
        .preparation_mode(PreparationMode::HostDriven)
        .sample_rate(22050)
        .trace_capacity(1000)
        .scripted_rng(vec![0; 100])
        .build_inner(None)
        .unwrap()
}
fn ons(p: &Performance) -> Vec<(u64, u32, u8)> {
    p.trace()
        .iter()
        .filter_map(|e| {
            if let TraceKind::NoteOn { channel, note, .. } = e.kind {
                Some((e.tick.0, channel, note))
            } else {
                None
            }
        })
        .collect()
}
struct Count(Arc<AtomicUsize>);
impl Count {
    fn hit(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}
impl RenderBackend for Count {
    fn begin_render_block(&mut self, _: u64) {
        self.hit();
    }
    fn band(&mut self, _: &Arc<PreparedBand>) -> Result<(), PlaybackError> {
        self.hit();
        Ok(())
    }
    fn note_on(&mut self, _: u32, _: u8, _: u8) -> Result<(), PlaybackError> {
        self.hit();
        Ok(())
    }
    fn note_off(&mut self, _: u32, _: u8) -> Result<(), PlaybackError> {
        self.hit();
        Ok(())
    }
    fn all_notes_off(&mut self) -> Result<(), PlaybackError> {
        self.hit();
        Ok(())
    }
    fn reset(&mut self) -> Result<(), PlaybackError> {
        self.hit();
        Ok(())
    }
    fn control(&mut self, _: u32, _: u8, _: f32, _: Option<f32>) -> Result<(), PlaybackError> {
        self.hit();
        Ok(())
    }
    fn pitch_bend(&mut self, _: u32, _: i32, _: Option<i32>) -> Result<(), PlaybackError> {
        self.hit();
        Ok(())
    }
    fn render(&mut self, out: &mut [f32], _: Channels) -> Result<(), PlaybackError> {
        self.hit();
        out.fill(0.);
        Ok(())
    }
    fn render_i16(&mut self, out: &mut [i16], _: Channels) -> Result<(), PlaybackError> {
        self.hit();
        out.fill(0);
        Ok(())
    }
    fn set_volume(&mut self, _: f32) -> Result<(), PlaybackError> {
        self.hit();
        Ok(())
    }
}
#[test]
fn missing_preparation_is_recoverable_and_does_not_touch_backend_output_or_state() {
    let log = Arc::new(AtomicUsize::new(0));
    let mut p = Performance::builder()
        .preparation_mode(PreparationMode::HostDriven)
        .sample_rate(22050)
        .trace_capacity(1000)
        .build_with_backend(Box::new(Count(log.clone())))
        .unwrap();
    p.play(source(), Timing::Instant).unwrap();
    let progress = p.prepare_until(Ticks(0)).unwrap();
    assert_eq!(progress.committed_until, Ticks(0));
    assert_eq!(p.random_draws(), 0);
    let mut f = [7.; 2];
    let mut i = [7; 2];
    assert!(matches!(
        p.render(&mut f),
        Err(PlaybackError::PreparationRequired { .. })
    ));
    assert_eq!(f, [7.; 2]);
    assert!(matches!(
        p.render_i16(&mut i),
        Err(PlaybackError::PreparationRequired { .. })
    ));
    assert_eq!(i, [7; 2]);
    assert!(matches!(
        p.advance_frames(Frames(0)),
        Err(PlaybackError::PreparationRequired { .. })
    ));
    assert_eq!(log.load(Ordering::Relaxed), 0);
    assert_eq!(p.position(), Frames(0));
    assert_eq!(p.musical_position(), Ticks(0));
    assert!(!p.is_playing());
    assert!(p.trace().is_empty());
    assert_eq!(p.beats_per_minute(), 100.);
    p.prepare_until(Ticks(1)).unwrap();
    let draws = p.random_draws();
    assert_eq!(log.load(Ordering::Relaxed), 0);
    assert!(p.trace().is_empty());
    let snapshot = (p.control.iter().count(), p.music.iter().count());
    assert!(p.prepare_until(Ticks(0)).is_err());
    assert_eq!(snapshot, (p.control.iter().count(), p.music.iter().count()));
    assert_eq!(draws, p.random_draws());
    p.advance_frames(Frames(0)).unwrap();
    assert!(log.load(Ordering::Relaxed) > 0);
    assert_eq!(p.random_draws(), draws);
    assert_eq!(p.position(), Frames(0));
}
#[test]
fn coverage_includes_render_endpoint_without_render_sized_preparation() {
    let mut p = player();
    p.play(source(), Timing::Instant).unwrap();
    p.prepare_until(Ticks(768)).unwrap();
    assert!(matches!(
        p.advance_frames(Frames(1323)),
        Err(PlaybackError::PreparationRequired { .. })
    ));
    assert_eq!(p.position(), Frames(0));
    assert!(p.trace().is_empty());
    p.advance_frames(Frames(1322)).unwrap();
    assert!(ons(&p).is_empty());
    p.prepare_until(Ticks(769)).unwrap();
    p.advance_frames(Frames(1)).unwrap();
    assert_eq!(ons(&p).len(), 2);
    let before = ons(&p);
    let draws = p.random_draws();
    p.advance_frames(Frames(0)).unwrap();
    assert_eq!(ons(&p), before);
    assert_eq!(p.random_draws(), draws);
}
#[test]
fn unsupported_lifetime_is_rejected_before_mutating_pending_preparation() {
    let invalid = [
        changed(|s| s.parts[0].notes[0].time_offset = -1, None),
        changed(|s| s.parts[0].notes[0].play_mode_flags = 4, None),
        changed(|s| s.patterns[0].time_signature.beats_per_measure = 3, None),
        changed(|s| s.parts[0].notes[0].variation = 2, None),
        changed(|s| s.parts[0].length_measures += 1, None),
        changed(|s| s.patterns.push(s.patterns[0].clone()), None),
    ];
    let mut p = player();
    p.play(source(), Timing::Instant).unwrap();
    p.prepare_until(Ticks(3072)).unwrap();
    let before = (
        p.control.iter().count(),
        p.music.iter().count(),
        p.random_draws(),
        p.host_epoch,
    );
    for s in invalid {
        assert!(matches!(
            p.play(s, Timing::Instant),
            Err(PlaybackError::Unsupported(_))
        ));
        assert_eq!(
            before,
            (
                p.control.iter().count(),
                p.music.iter().count(),
                p.random_draws(),
                p.host_epoch
            )
        );
    }
    assert!(p.play(source(), Timing::Beat).is_err());
    assert!(p.stop(Timing::Beat).is_err());
    assert!(
        p.transition(Some(source()), Embellishment::None, Timing::Instant)
            .is_err()
    );
    assert_eq!(
        before,
        (
            p.control.iter().count(),
            p.music.iter().count(),
            p.random_draws(),
            p.host_epoch
        )
    );
    p.advance_frames(Frames(22050)).unwrap();
    assert_eq!(ons(&p).len(), 4);
}
#[test]
fn completed_generation_does_not_requeue_terminal_events() {
    let mut p = player();
    p.play(source(), Timing::Instant).unwrap();
    p.prepare_until(Ticks(3072)).unwrap();
    p.advance_frames(Frames(22050)).unwrap();
    let n = p.trace().len();
    assert!(p.prepare_until(Ticks(50000)).unwrap().complete);
    p.advance_frames(Frames(0)).unwrap();
    assert_eq!(n, p.trace().len());
    p.release_stopped_assets().unwrap();
    assert!(p.host_preparation.is_none());
}
#[test]
fn spanning_identical_keys_keep_actual_on_off_ownership_across_phrases_and_end() {
    let source = changed(
        |s| {
            for part in &mut s.parts {
                for n in &mut part.notes {
                    n.duration = 4000;
                    n.music_value = 0x8000;
                }
            }
        },
        Some(6144),
    );
    let mut p = player();
    p.play(source, Timing::Instant).unwrap();
    p.prepare_until(Ticks(6144)).unwrap();
    assert!(
        !p.music
            .iter()
            .any(|e| matches!(e.value, Event::NoteOff { .. }))
    );
    p.advance_frames(Frames(22050)).unwrap();
    let mut live = std::collections::BTreeMap::new();
    let mut off_count = 0;
    for e in p.trace() {
        match e.kind {
            TraceKind::NoteOn { channel, note, .. } => {
                *live.entry((channel, note)).or_insert(0) += 1
            }
            TraceKind::NoteOff { channel, note } => {
                let n = live.get_mut(&(channel, note)).unwrap();
                assert!(*n > 0);
                *n -= 1;
                off_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(ons(&p).len(), 8);
    assert_eq!(off_count, 8);
    assert!(live.values().all(|v| *v == 0));
    assert!(
        p.trace()
            .iter()
            .any(|e| e.tick.0 > 6144 && matches!(e.kind, TraceKind::NoteOff { .. }))
    );
}
#[test]
fn stop_and_fresh_play_cancel_future_ons_without_orphan_offs() {
    for replay in [false, true] {
        let mut p = player();
        p.play(source(), Timing::Instant).unwrap();
        p.prepare_until(Ticks(3072)).unwrap();
        p.advance_frames(Frames(1323)).unwrap();
        assert_eq!(ons(&p).len(), 2);
        if replay {
            p.play(source(), Timing::Instant).unwrap();
            p.prepare_until(Ticks(3840)).unwrap();
        } else {
            p.stop(Timing::Instant).unwrap();
        }
        p.advance_frames(Frames(22050)).unwrap();
        let mut live = std::collections::BTreeMap::new();
        for e in p.trace() {
            match e.kind {
                TraceKind::AllNotesOff => live.clear(),
                TraceKind::NoteOn { channel, note, .. } => {
                    *live.entry((channel, note)).or_insert(0) += 1
                }
                TraceKind::NoteOff { channel, note } => {
                    let n = live.get_mut(&(channel, note)).unwrap();
                    assert!(*n > 0);
                    *n -= 1;
                }
                _ => {}
            }
        }
        assert_eq!(ons(&p).len(), if replay { 6 } else { 2 });
        assert!(
            !p.trace()
                .iter()
                .any(|e| e.tick.0 == 960 && matches!(e.kind, TraceKind::NoteOn { .. }))
        );
    }
}
fn with_file(change: impl FnOnce(&mut crate::formats::SegmentFile)) -> Segment {
    let s = source();
    let mut file = s.0.file.clone();
    change(&mut file);
    Segment(Arc::new(PreparedSegment {
        file,
        events: s.0.events.clone(),
        diagnostics: vec![],
        duration: s.0.duration,
    }))
}
#[test]
fn lifetime_budgets_and_invalid_progress_reject_before_preparation_mutation() {
    let mut p = player();
    p.play(source(), Timing::Instant).unwrap();
    p.prepare_until(Ticks(25)).unwrap();
    let before = (
        p.control.iter().count(),
        p.music.iter().count(),
        p.random_draws(),
        p.host_epoch,
    );
    for invalid in [
        with_file(|f| f.header.repeats = 1_000_000_000),
        with_file(|f| f.header.length = u32::MAX),
        with_file(|f| f.header.length = 0),
        changed(|s| s.patterns[0].length_measures = 0, None),
    ] {
        assert!(p.play(invalid, Timing::Instant).is_err());
        assert_eq!(
            before,
            (
                p.control.iter().count(),
                p.music.iter().count(),
                p.random_draws(),
                p.host_epoch
            )
        );
    }
    let mut small = Performance::builder()
        .preparation_mode(PreparationMode::HostDriven)
        .max_events(4)
        .build_inner(None)
        .unwrap();
    assert!(matches!(
        small.play(source(), Timing::Instant),
        Err(PlaybackError::CapacityExceeded(_))
    ));
    assert_eq!(small.host_epoch, 0);
    assert!(small.control.peek().is_none());
    assert!(small.host_preparation.is_none());
    assert!(matches!(
        HostPreparation::new(source(), &p.clock, u64::MAX - 100, 4, 256, 65536),
        Err(PlaybackError::TimeOverflow)
    ));
    p.prepare_until(Ticks(u64::MAX)).unwrap();
    p.advance_frames(Frames(22050)).unwrap();
    assert_eq!(ons(&p).len(), 4);
}
#[test]
fn future_state_and_duplicate_commands_are_unsupported_before_mutation() {
    for which in 0..3 {
        let s = source();
        let mut events = s.0.events.clone();
        let next = match which {
            0 => PreparedEventKind::Tempo(500.),
            1 => PreparedEventKind::Chord(
                s.0.events
                    .iter()
                    .find_map(|e| {
                        if let PreparedEventKind::Chord(c) = &e.kind {
                            Some(c.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap(),
            ),
            _ => events
                .iter()
                .find_map(|e| {
                    if let PreparedEventKind::Command(c) = &e.kind {
                        Some(PreparedEventKind::Command(c.clone()))
                    } else {
                        None
                    }
                })
                .unwrap(),
        };
        events.push(crate::loader::PreparedEvent {
            time: if which == 2 { 0 } else { 1536 },
            kind: next,
        });
        let bad = Segment(Arc::new(PreparedSegment {
            file: s.0.file.clone(),
            events,
            diagnostics: vec![],
            duration: s.0.duration,
        }));
        let mut p = player();
        assert!(p.play(bad, Timing::Instant).is_err());
        assert_eq!(p.random_draws(), 0);
        assert_eq!(p.host_epoch, 0);
        assert!(p.control.peek().is_none());
    }
}
#[test]
fn quantum_starts_at_committed_cursor_and_ignores_audio_partition() {
    let mut outputs = Vec::new();
    for deadlines in [vec![37, 1573, 3072], vec![37, 805, 1573, 2341, 3072]] {
        let mut p = player();
        p.play(source(), Timing::Instant).unwrap();
        for end in deadlines {
            p.prepare_until(Ticks(end)).unwrap();
        }
        p.advance_frames(Frames(22050)).unwrap();
        outputs.push(ons(&p));
    }
    assert_eq!(outputs[0], outputs[1]);
    assert_eq!(
        outputs[0]
            .iter()
            .filter(|n| n.1 == 1)
            .map(|n| n.2)
            .collect::<Vec<_>>(),
        vec![84, 52]
    );
    let mut p = player();
    p.play(source(), Timing::Instant).unwrap();
    p.prepare_until(Ticks(3072)).unwrap();
    p.advance_frames(Frames(22050)).unwrap();
    assert_eq!(
        ons(&p)
            .iter()
            .filter(|n| n.1 == 1)
            .map(|n| n.2)
            .collect::<Vec<_>>(),
        vec![60, 64]
    );
}
#[test]
fn short_finite_timeline_dispatches_terminal_action_without_queue_coalescing() {
    let mut p = player();
    p.play(with_file(|f| f.header.length = 1), Timing::Instant)
        .unwrap();
    p.prepare_until(Ticks(1)).unwrap();
    p.advance_frames(Frames(100)).unwrap();
    assert!(!p.is_playing());
    assert!(ons(&p).is_empty());
}

#[test]
fn invalid_negative_startup_state_does_not_bypass_default_validation() {
    let s = source();
    let mut events = s.0.events.clone();
    events
        .iter_mut()
        .find(|e| matches!(e.kind, PreparedEventKind::Tempo(_)))
        .unwrap()
        .time = -2;
    let bad = Segment(Arc::new(PreparedSegment {
        file: s.0.file.clone(),
        events,
        diagnostics: vec![],
        duration: s.0.duration,
    }));
    let mut p = player();
    assert!(matches!(
        p.play(bad, Timing::Instant),
        Err(PlaybackError::Unsupported(_))
    ));
    assert!(p.host_preparation.is_none());
    assert!(p.control.peek().is_none());
    assert_eq!(p.random_draws(), 0);
}

// Geometry/state guards. Synthetic edge cases here test robustness; musical
// expectations are covered by the public regression tests.
fn geometry_six_eight_source() -> Segment {
    changed(
        |s| {
            let sig = TimeSignature {
                beats_per_measure: 6,
                beat: 8,
                grids_per_beat: 4,
            };
            s.time_signature = sig;
            for p in &mut s.patterns {
                p.time_signature = sig;
            }
            for p in &mut s.parts {
                p.time_signature = sig;
            }
        },
        None,
    )
}
#[test]
fn host_six_eight_missing_preparation_and_zero_render_keep_owned_state() {
    let log = Arc::new(AtomicUsize::new(0));
    let mut p = Performance::builder()
        .preparation_mode(PreparationMode::HostDriven)
        .sample_rate(22050)
        .trace_capacity(1000)
        .scripted_rng(vec![0; 100])
        .build_with_backend(Box::new(Count(log.clone())))
        .unwrap();
    p.play(geometry_six_eight_source(), Timing::Instant)
        .unwrap();
    assert_eq!(p.prepare_until(Ticks(0)).unwrap().committed_until, Ticks(0));
    let before = (
        p.position(),
        p.musical_position(),
        p.random_draws(),
        p.trace().to_vec(),
        p.control.iter().count(),
        p.music.iter().count(),
    );
    let mut f = [7.; 2];
    let mut i = [7; 2];
    assert!(matches!(
        p.render(&mut f),
        Err(PlaybackError::PreparationRequired { .. })
    ));
    assert!(matches!(
        p.render_i16(&mut i),
        Err(PlaybackError::PreparationRequired { .. })
    ));
    assert!(matches!(
        p.advance_frames(Frames(0)),
        Err(PlaybackError::PreparationRequired { .. })
    ));
    assert_eq!((f, i), ([7.; 2], [7; 2]));
    assert_eq!(log.load(Ordering::Relaxed), 0);
    assert_eq!(
        before,
        (
            p.position(),
            p.musical_position(),
            p.random_draws(),
            p.trace().to_vec(),
            p.control.iter().count(),
            p.music.iter().count()
        )
    );
    p.prepare_until(Ticks(1)).unwrap();
    // Initial due source actions legitimately flush on the first frame-0 call.
    p.advance_frames(Frames(0)).unwrap();
    let after_initial = (
        p.position(),
        p.musical_position(),
        p.random_draws(),
        p.trace().to_vec(),
        p.control.iter().count(),
        p.music.iter().count(),
    );
    p.advance_frames(Frames(0)).unwrap();
    assert_eq!(
        after_initial,
        (
            p.position(),
            p.musical_position(),
            p.random_draws(),
            p.trace().to_vec(),
            p.control.iter().count(),
            p.music.iter().count()
        )
    );
    p.prepare_until(Ticks(384)).unwrap();
    assert!(matches!(
        p.advance_frames(Frames(662)),
        Err(PlaybackError::PreparationRequired { .. })
    ));
    assert_eq!(p.position(), Frames(0));
    p.advance_frames(Frames(661)).unwrap();
    assert!(ons(&p).is_empty());
    p.prepare_until(Ticks(385)).unwrap();
    p.advance_frames(Frames(1)).unwrap();
    assert_eq!(ons(&p).len(), 2);
}
#[test]
fn host_six_eight_preflight_uses_meter_note_boundary_and_preserves_state_on_failure() {
    let mut p = player();
    p.play(source(), Timing::Instant).unwrap();
    p.prepare_until(Ticks(25)).unwrap();
    let before = (
        p.control.iter().count(),
        p.music.iter().count(),
        p.random_draws(),
        p.host_epoch,
        p.position(),
        p.musical_position(),
    );
    for grid in [24, 25] {
        let mut bad = geometry_six_eight_source();
        let mut events = bad.0.events.clone();
        for e in &mut events {
            if let PreparedEventKind::Style(style) = &mut e.kind {
                let mut f = style.file.clone();
                for part in &mut f.parts {
                    part.notes[0].grid_start = grid;
                }
                *style = Arc::new(PreparedStyle {
                    file: f,
                    bands: style.bands.clone(),
                });
            }
        }
        bad = Segment(Arc::new(PreparedSegment {
            file: bad.0.file.clone(),
            events,
            diagnostics: vec![],
            duration: bad.0.duration,
        }));
        assert!(matches!(
            p.play(bad, Timing::Instant),
            Err(PlaybackError::Unsupported(_))
        ));
        assert_eq!(
            before,
            (
                p.control.iter().count(),
                p.music.iter().count(),
                p.random_draws(),
                p.host_epoch,
                p.position(),
                p.musical_position()
            )
        );
    }
    // Grid 23 is inside 2304 ticks; a grid*192 preflight would wrongly reject it.
    let good = geometry_six_eight_source();
    let mut events = good.0.events.clone();
    for e in &mut events {
        if let PreparedEventKind::Style(style) = &mut e.kind {
            let mut f = style.file.clone();
            for part in &mut f.parts {
                part.notes[0].grid_start = 23;
            }
            *style = Arc::new(PreparedStyle {
                file: f,
                bands: style.bands.clone(),
            });
        }
    }
    p.play(
        Segment(Arc::new(PreparedSegment {
            file: good.0.file.clone(),
            events,
            diagnostics: vec![],
            duration: good.0.duration,
        })),
        Timing::Instant,
    )
    .unwrap();
}
#[test]
fn host_six_eight_partial_mask_and_capacity_reject_before_replacement() {
    let s = geometry_six_eight_source();
    let mut events = s.0.events.clone();
    for e in &mut events {
        if let PreparedEventKind::Chord(chord) = &mut e.kind {
            let mut c = (**chord).clone();
            c.subchords[0].inversion_points = 1;
            *chord = Arc::new(c);
        }
    }
    let bad = Segment(Arc::new(PreparedSegment {
        file: s.0.file.clone(),
        events,
        diagnostics: vec![],
        duration: s.0.duration,
    }));
    let mut p = player();
    p.play(source(), Timing::Instant).unwrap();
    p.prepare_until(Ticks(25)).unwrap();
    let before = (
        p.control.iter().count(),
        p.music.iter().count(),
        p.random_draws(),
        p.host_epoch,
        p.position(),
        p.musical_position(),
    );
    assert!(matches!(
        p.play(bad, Timing::Instant),
        Err(PlaybackError::Unsupported(_))
    ));
    assert_eq!(
        before,
        (
            p.control.iter().count(),
            p.music.iter().count(),
            p.random_draws(),
            p.host_epoch,
            p.position(),
            p.musical_position()
        )
    );
    let mut small = Performance::builder()
        .preparation_mode(PreparationMode::HostDriven)
        .max_events(4)
        .build_inner(None)
        .unwrap();
    assert!(matches!(
        small.play(s, Timing::Instant),
        Err(PlaybackError::CapacityExceeded(_))
    ));
    assert_eq!(
        (small.position(), small.random_draws(), small.host_epoch),
        (Frames(0), 0, 0)
    );
    assert!(
        small.host_preparation.is_none()
            && small.control.peek().is_none()
            && small.music.peek().is_none()
    );
}

fn root_change_source(
    change: impl FnOnce(&mut Vec<crate::loader::PreparedEvent>, &mut crate::formats::SegmentFile),
) -> Segment {
    let s = changed(
        |style| {
            for p in &mut style.parts {
                for (n, grid) in p.notes.iter_mut().zip([7, 9]) {
                    n.grid_start = grid;
                }
            }
        },
        None,
    );
    let mut events = s.0.events.clone();
    let mut file = s.0.file.clone();
    let mut chord = events
        .iter()
        .find_map(|e| {
            if let PreparedEventKind::Chord(c) = &e.kind {
                Some(c.as_ref().clone())
            } else {
                None
            }
        })
        .unwrap();
    chord.time = 1536;
    chord.measure = 0;
    chord.beat = 2;
    chord.subchords[0].chord_root = 7;
    events.push(crate::loader::PreparedEvent {
        time: 1536,
        kind: PreparedEventKind::Chord(Arc::new(chord)),
    });
    change(&mut events, &mut file);
    Segment(Arc::new(PreparedSegment {
        file,
        events,
        diagnostics: vec![],
        duration: s.0.duration,
    }))
}
#[test]
fn every_later_context_is_validated_before_replacing_the_preparation() {
    let mut p = player();
    p.play(source(), Timing::Instant).unwrap();
    p.prepare_until(Ticks(25)).unwrap();
    let before = (
        p.control.iter().count(),
        p.music.iter().count(),
        p.random_draws(),
        p.host_epoch,
        p.host_preparation.as_ref().unwrap().progress(),
    );
    for which in 0..8 {
        let bad = root_change_source(|events, file| {
            if which == 6 {
                file.header.repeats = 1;
                return;
            }
            if which == 7 {
                file.header.length = 6144;
                return;
            }
            let e = events
                .iter_mut()
                .find(|e| matches!(e.kind, PreparedEventKind::Chord(_)) && e.time == 1536)
                .unwrap();
            let PreparedEventKind::Chord(c) = &mut e.kind else {
                unreachable!()
            };
            let mut c = c.as_ref().clone();
            match which {
                0 => c.subchords[0].inversion_points = 1,
                1 => c.key = 1,
                2 => c.subchords[0].chord_pattern = 0x11,
                3 => c.beat = 1,
                4 => c.subchords[0].chord_root = 255,
                _ => c.subchords.push(c.subchords[0].clone()),
            }
            e.kind = PreparedEventKind::Chord(Arc::new(c));
        });
        assert!(matches!(
            p.play(bad, Timing::Instant),
            Err(PlaybackError::Unsupported(_))
        ));
        assert_eq!(
            before,
            (
                p.control.iter().count(),
                p.music.iter().count(),
                p.random_draws(),
                p.host_epoch,
                p.host_preparation.as_ref().unwrap().progress()
            )
        );
    }
}
#[test]
fn source_chord_is_queued_at_its_authored_tick_and_prepare_has_no_dispatch() {
    let mut p = player();
    p.play(root_change_source(|_, _| {}), Timing::Instant)
        .unwrap();
    p.prepare_until(Ticks(1786)).unwrap();
    assert_eq!(p.position(), Frames(0));
    assert!(p.trace().is_empty());
    let chords: Vec<_> = p
        .control
        .iter()
        .filter_map(|e| {
            if let Event::Source(PreparedEventKind::Chord(c)) = &e.value {
                Some((e.time, c.subchords[0].chord_root))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(chords, [(0, 0), (1536, 7)]);
}
#[test]
fn additional_chord_context_work_has_a_preflight_budget() {
    let mut p = Performance::builder()
        .preparation_mode(PreparationMode::HostDriven)
        .max_events(12)
        .build_inner(None)
        .unwrap();
    assert!(matches!(
        p.play(root_change_source(|_, _| {}), Timing::Instant),
        Err(PlaybackError::CapacityExceeded(_))
    ));
    assert_eq!(p.host_epoch, 0);
    assert!(p.control.peek().is_none());
    assert!(p.music.peek().is_none());
    assert_eq!(p.random_draws(), 0);
}
