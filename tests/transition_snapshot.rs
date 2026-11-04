use dmusic::{Embellishment, Frames, Guid, Loader, MemoryResolver, Performance, Timing, TraceKind};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ALLOCATION_COUNTS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

struct MeasuredSystem;

fn allocation(allocated: bool, freed: bool) {
    let _ = ALLOCATION_COUNTS.try_with(|counts| {
        if let Some((allocs, frees)) = counts.get() {
            counts.set(Some((
                allocs + usize::from(allocated),
                frees + usize::from(freed),
            )));
        }
    });
}

// Safety: test instrumentation forwards pointers and layouts unchanged to the
// system allocator. Counters use only a constant-initialized thread-local Cell.
unsafe impl GlobalAlloc for MeasuredSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        allocation(true, false);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        allocation(true, false);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        allocation(true, true);
        unsafe { System.realloc(pointer, layout, size) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        allocation(false, true);
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: MeasuredSystem = MeasuredSystem;

fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = tag.to_vec();
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    if !data.len().is_multiple_of(2) {
        out.push(0);
    }
    out
}

fn container(tag: &[u8; 4], form: &[u8; 4], data: &[u8]) -> Vec<u8> {
    chunk(tag, &[form.as_slice(), data].concat())
}

fn track(data: &[u8]) -> Vec<u8> {
    container(b"RIFF", b"DMTK", data)
}

fn style_reference(time: i32, name: &str) -> Vec<u8> {
    let mut reference = chunk(
        b"refh",
        &[vec![0; 16], 16_u32.to_le_bytes().to_vec()].concat(),
    );
    reference.extend(chunk(
        b"file",
        &name
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    ));
    container(
        b"LIST",
        b"strf",
        &[
            chunk(b"stmp", &time.to_le_bytes()),
            container(b"LIST", b"DMRF", &reference),
        ]
        .concat(),
    )
}

fn style(id: u8, tempo: f64, signature: [u8; 4]) -> Vec<u8> {
    let mut part = signature.to_vec();
    for index in 0..32 {
        part.extend(u32::from(index == 0).to_le_bytes());
    }
    part.extend([5; 16]);
    part.extend([1, 0, 10, 127, 0, 0]); // One measure; chord-root/chord intervals.
    let mut note = 22_u32.to_le_bytes().to_vec();
    note.extend(0_u32.to_le_bytes());
    note.extend(1_u32.to_le_bytes());
    note.extend(384_u32.to_le_bytes());
    note.extend(0_i16.to_le_bytes());
    note.extend(0x5000_u16.to_le_bytes());
    note.extend([100, 0, 0, 0, 0, 10]);
    let part = container(
        b"LIST",
        b"part",
        &[chunk(b"prth", &part), chunk(b"note", &note)].concat(),
    );
    let reference = container(
        b"LIST",
        b"pref",
        &chunk(b"prfc", &[vec![5; 16], vec![0, 0, 0, 0, 0, 0]].concat()),
    );
    let pattern = container(
        b"LIST",
        b"pttn",
        &[
            chunk(
                b"ptnh",
                &[signature.as_slice(), &[1, 100, 0, 0, 2, 0]].concat(),
            ),
            reference,
        ]
        .concat(),
    );
    container(
        b"RIFF",
        b"DMST",
        &[
            chunk(b"guid", &[id; 16]),
            chunk(
                b"styh",
                &[signature.to_vec(), tempo.to_le_bytes().to_vec()].concat(),
            ),
            part,
            pattern,
        ]
        .concat(),
    )
}

fn band(time: i32, id: u8, pan: u8) -> Vec<u8> {
    // Reuse only the checked-in synthetic instrument/sample reference.
    let source = include_bytes!("../fixtures/synthetic/original.sgt");
    let start = source
        .windows(4)
        .position(|bytes| bytes == b"DMBD")
        .unwrap()
        - 8;
    let size = u32::from_le_bytes(source[start + 4..start + 8].try_into().unwrap()) as usize;
    let mut band = source[start..start + size + 8].to_vec();
    let guid = band.windows(4).position(|bytes| bytes == b"guid").unwrap() + 8;
    band[guid..guid + 16].fill(id);
    let bins = band.windows(4).position(|bytes| bytes == b"bins").unwrap() + 8;
    band[bins + 28..bins + 32].copy_from_slice(&97_u32.to_le_bytes());
    band[bins + 32] = pan;
    container(
        b"LIST",
        b"lbnd",
        &[chunk(b"bdih", &time.to_le_bytes()), band].concat(),
    )
}

fn chord(time: i32, root: u8) -> Vec<u8> {
    let mut record = 40_u32.to_le_bytes().to_vec();
    record.extend([0; 32]);
    record.extend(time.to_le_bytes());
    record.extend([0; 4]);
    record.extend(1_u32.to_le_bytes());
    record.extend(18_u32.to_le_bytes());
    for value in [0x91_u32, 0xab5, 0, 1] {
        record.extend(value.to_le_bytes());
    }
    record.extend([root, 0]);
    chunk(b"crdb", &record)
}

fn segment(tracks: &[u8], id: u8) -> Vec<u8> {
    container(
        b"RIFF",
        b"DMSG",
        &[
            chunk(b"guid", &[id; 16]),
            chunk(
                b"segh",
                &[0_u32, 20000, 0, 0, 0, 0]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>(),
            ),
            container(b"LIST", b"trkl", tracks),
        ]
        .concat(),
    )
}

fn source(
    later_tempo: f64,
    later_meter: [u8; 4],
    change_band: bool,
    change_chord: bool,
    initial_style: bool,
) -> (dmusic::Segment, dmusic::Segment) {
    let mut styles = Vec::new();
    if initial_style {
        styles.extend(style_reference(0, "a.sty"));
    }
    styles.extend(style_reference(768, "b.sty"));
    let mut bands = band(0, 10, 0);
    if change_band {
        bands.extend(band(768, 11, 127));
    }
    let mut chords = chord(0, 12);
    if change_chord {
        chords.extend(chord(768, 19));
    }
    let mut tempos = 16_u32.to_le_bytes().to_vec();
    for (time, tempo) in [(0_i32, 120_f64), (768, later_tempo)] {
        tempos.extend(time.to_le_bytes());
        tempos.extend([0; 4]);
        tempos.extend(tempo.to_le_bytes());
    }
    let tracks = [
        track(&container(b"LIST", b"sttr", &styles)),
        track(&container(
            b"RIFF",
            b"DMBT",
            &container(b"LIST", b"lbdl", &bands),
        )),
        track(&container(b"LIST", b"cord", &chords)),
        track(&chunk(b"tetr", &tempos)),
    ]
    .concat();
    let mut files = MemoryResolver::new();
    files.insert("source.sgt", segment(&tracks, 1));
    files.insert("target.sgt", segment(&[], 2));
    files.insert("a.sty", style(20, 120., [4, 4, 4, 0]));
    files.insert("b.sty", style(21, later_tempo, later_meter));
    files.insert(
        "original.dls",
        include_bytes!("../fixtures/synthetic/original.dls").as_slice(),
    );
    let mut loader = Loader::new();
    loader.add_resolver(files);
    (
        loader.load_segment("source.sgt").unwrap(),
        loader.load_segment("target.sgt").unwrap(),
    )
}

#[test]
fn delayed_bridge_restores_request_style_tempo_band_chord_and_meter() {
    for (tempo, meter, change_band, change_chord) in [
        (90., [4, 4, 4, 0], false, false),
        (120., [4, 4, 4, 0], true, false),
        (120., [4, 4, 4, 0], false, true),
        (120., [3, 8, 2, 0], false, false),
        (90., [3, 8, 2, 0], true, true),
    ] {
        for silence in [false, true] {
            let (source, target) = source(tempo, meter, change_band, change_chord, true);
            let mut p = Performance::builder()
                .sample_rate(48000)
                .trace_capacity(10000)
                .build()
                .unwrap();
            let expected_source = source.clone();
            p.play(source, Timing::Instant).unwrap();
            p.advance_frames(Frames(256)).unwrap();
            p.transition(
                if silence { None } else { Some(target) },
                Embellishment::Groove,
                Timing::Measure,
            )
            .unwrap();
            p.advance_frames(Frames(24000 - 256)).unwrap();
            assert_eq!(p.beats_per_minute(), tempo);
            assert_eq!(p.time_signature().beat, meter[1]);
            assert!(p.trace().iter().any(|event| event.tick.0 == 768
                && event.kind
                    == TraceKind::Style {
                        guid: Some(Guid::from_bytes_le([21; 16]))
                    }));
            if change_band {
                assert!(p.trace().iter().any(|event| event.tick.0 == 768
                    && event.kind
                        == TraceKind::Band {
                            guid: Some(Guid::from_bytes_le([11; 16]))
                        }));
            }
            if change_chord {
                assert!(p.trace().iter().any(|event| event.tick.0 == 768 && matches!(&event.kind, TraceKind::Chord(chord) if chord.subchords[0].chord_root == 19)));
            }
            let boundary_frame = 24000 + (2304. * 48000. * 60. / (768. * tempo)).round() as u64;
            p.advance_frames(Frames(boundary_frame - 24000)).unwrap();
            assert_eq!(p.beats_per_minute(), 120.);
            assert_eq!(p.time_signature().beats_per_measure, 4);
            assert_eq!(p.time_signature().beat, 4);
            assert_eq!(p.time_signature().grids_per_beat, 4);
            let restored: Vec<_> = p
                .trace()
                .iter()
                .filter(|event| event.tick.0 == 3072)
                .map(|event| &event.kind)
                .collect();
            assert!(restored.contains(&&TraceKind::Style {
                guid: Some(Guid::from_bytes_le([20; 16]))
            }));
            assert!(restored.contains(&&TraceKind::Band {
                guid: Some(Guid::from_bytes_le([10; 16]))
            }));
            assert!(restored.iter().any(|kind| matches!(kind, TraceKind::Chord(chord) if chord.subchords[0].chord_root == 12)));
            assert!(
                restored
                    .iter()
                    .any(|kind| matches!(kind, TraceKind::NoteOn { note: 60, .. })),
                "{restored:?}"
            );
            // The captured left-panned band must reach synthesis as well as the trace.
            let mut audio = [0_f32; 512];
            p.render(&mut audio).unwrap();
            assert!(
                audio
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|frame| frame[0].abs() > 0.001)
            );
            // Compare the restored sounding band with an independent direct
            // playback of the captured source, including its complete startup.
            // DirectMusic's combined coefficient rounding need not keep a fixed
            // analytic right/left ratio throughout that trajectory.
            let mut direct = Performance::builder().sample_rate(48000).build().unwrap();
            direct.play(expected_source, Timing::Instant).unwrap();
            let mut expected_audio = [0_f32; 512];
            direct.render(&mut expected_audio).unwrap();
            assert_eq!(
                audio, expected_audio,
                "restored source audio tempo {tempo} meter {meter:?} silence {silence}"
            );
            let left = audio
                .as_chunks::<2>()
                .0
                .iter()
                .map(|f| f[0].abs())
                .fold(0_f32, f32::max);
            let right = audio
                .as_chunks::<2>()
                .0
                .iter()
                .map(|f| f[1].abs())
                .fold(0_f32, f32::max);
            assert!(left > right * 10., "captured band must sound left-panned");
            let finish = boundary_frame + 96000;
            p.advance_frames(Frames(finish - p.position().0 - 1))
                .unwrap();
            assert!(p.is_playing());
            p.advance_frames(Frames(1)).unwrap();
            let expected = if silence {
                TraceKind::Stopped
            } else {
                TraceKind::SegmentStarted {
                    guid: Some(Guid::from_bytes_le([2; 16])),
                    iteration: 0,
                }
            };
            assert!(p.trace().iter().any(|event| event.tick.0 == 6144
                && event.frame.0 == finish
                && event.kind == expected));
            assert_eq!(p.is_playing(), !silence);
        }
    }
}

#[test]
fn no_style_at_request_and_none_embellishment_replace_directly() {
    for (initial_style, embellishment) in
        [(false, Embellishment::Groove), (true, Embellishment::None)]
    {
        let (source, target) = source(120., [4, 4, 4, 0], true, true, initial_style);
        let mut p = Performance::builder()
            .sample_rate(48000)
            .trace_capacity(10000)
            .build()
            .unwrap();
        p.play(source, Timing::Instant).unwrap();
        p.advance_frames(Frames(256)).unwrap();
        p.transition(Some(target), embellishment, Timing::Measure)
            .unwrap();
        p.advance_frames(Frames(96000 - 256)).unwrap();
        assert!(p.trace().iter().any(|event| event.tick.0 == 3072
            && event.kind
                == TraceKind::SegmentStarted {
                    guid: Some(Guid::from_bytes_le([2; 16])),
                    iteration: 0
                }));
    }
}

#[test]
fn transition_snapshot_dispatch_and_stop_do_not_allocate_or_free_assets() {
    for integer in [false, true] {
        for silence in [false, true] {
            // source() drops its loader: only Performance retains the graphs.
            let (source, target) = source(90., [3, 8, 2, 0], true, true, true);
            let mut p = Performance::builder().sample_rate(48000).build().unwrap();
            p.play(source, Timing::Instant).unwrap();
            p.advance_frames(Frames(256)).unwrap();
            p.transition(
                if silence { None } else { Some(target) },
                Embellishment::Groove,
                Timing::Measure,
            )
            .unwrap();
            let mut floats = [0_f32; 512];
            let mut integers = [0_i16; 512];
            ALLOCATION_COUNTS.with(|counts| counts.set(Some((0, 0))));
            let result = (|| {
                // Cross intervening state changes, bridge and target/silence.
                for _ in 0..1400 {
                    if integer {
                        p.render_i16(&mut integers)?;
                    } else {
                        p.render(&mut floats)?;
                    }
                }
                p.stop(Timing::Instant)?;
                p.advance_frames(Frames(0))
            })();
            let counts = ALLOCATION_COUNTS.with(|counts| counts.replace(None).unwrap());
            result.unwrap();
            assert_eq!(counts, (0, 0), "transition allocated or freed assets");
            assert!(!p.is_playing());
            p.release_stopped_assets().unwrap();
        }
    }
}

#[test]
fn controls_inside_instant_bridge_use_its_dispatch_origin() {
    for rate in [48000_u32, 44100] {
        for (meter, start_frame, style_id) in [
            ([4, 4, 4, 0], 4799_u64, 20_u8),
            ([3, 8, 2, 0], u64::from(rate) / 2 + 4799, 21),
        ] {
            for timing in [Timing::Measure, Timing::Beat, Timing::Grid] {
                for action in ["stop", "play", "transition"] {
                    let (source, target) = source(120., meter, false, false, true);
                    let mut p = Performance::builder()
                        .sample_rate(rate)
                        .trace_capacity(10000)
                        .build()
                        .unwrap();
                    p.play(source, Timing::Instant).unwrap();
                    p.advance_frames(Frames(start_frame)).unwrap();
                    let bridge_tick = p.musical_position().0;
                    p.transition(None, Embellishment::Groove, Timing::Instant)
                        .unwrap();
                    p.advance_frames(Frames(0)).unwrap();
                    assert_eq!(p.position().0, start_frame);
                    assert_eq!(p.musical_position().0, bridge_tick);
                    p.advance_frames(Frames(1)).unwrap();
                    p.clear_trace();
                    match action {
                        "stop" => p.stop(timing).unwrap(),
                        "play" => p.play(target, timing).unwrap(),
                        _ => p
                            .transition(Some(target), Embellishment::Groove, timing)
                            .unwrap(),
                    }
                    let beat = 3072 / u64::from(meter[1]);
                    let ticks = match timing {
                        Timing::Grid => beat / u64::from(meter[2]),
                        Timing::Beat => beat,
                        Timing::Measure => beat * u64::from(meter[0]),
                        Timing::Instant => unreachable!(),
                    };
                    let expected_frame = start_frame + (ticks * u64::from(rate)).div_ceil(768 * 2);
                    p.advance_frames(Frames(expected_frame - p.position().0))
                        .unwrap();
                    let actual = p
                        .trace()
                        .iter()
                        .find(|event| match action {
                            "stop" => event.kind == TraceKind::Stopped,
                            "play" => {
                                event.kind
                                    == TraceKind::SegmentStarted {
                                        guid: Some(Guid::from_bytes_le([2; 16])),
                                        iteration: 0,
                                    }
                            }
                            _ => {
                                event.kind
                                    == TraceKind::Style {
                                        guid: Some(Guid::from_bytes_le([style_id; 16])),
                                    }
                            }
                        })
                        .expect("scheduled bridge control must dispatch");
                    assert_eq!(
                        (actual.tick.0, actual.frame.0),
                        (bridge_tick + ticks, expected_frame),
                        "{action} {timing:?}, rate={rate}, meter={meter:?}, bridge frame={start_frame}"
                    );
                }
            }
        }
    }
}

#[test]
fn nested_instant_bridge_and_its_target_each_establish_a_new_origin() {
    for rate in [48000_u32, 44100] {
        for followup in ["immediate", "bridge_grid", "target_measure"] {
            let (source, target) = source(120., [4, 4, 4, 0], false, false, true);
            let mut p = Performance::builder()
                .sample_rate(rate)
                .trace_capacity(10000)
                .build()
                .unwrap();
            p.play(source, Timing::Instant).unwrap();
            p.advance_frames(Frames(4799)).unwrap();
            p.transition(None, Embellishment::Groove, Timing::Instant)
                .unwrap();
            p.advance_frames(Frames(1001)).unwrap();
            let nested_tick = p.musical_position().0;
            p.transition(Some(target), Embellishment::Groove, Timing::Instant)
                .unwrap();
            p.advance_frames(Frames(0)).unwrap();
            assert_eq!(p.position().0, 5800);
            let (timing, expected_tick, expected_frame) = match followup {
                // Boundaries at the new origin itself are immediate.
                "immediate" => (Timing::Measure, nested_tick, 5800),
                "bridge_grid" => {
                    p.advance_frames(Frames(1)).unwrap();
                    (
                        Timing::Grid,
                        nested_tick + 192,
                        5800 + u64::from(rate).div_ceil(8),
                    )
                }
                _ => {
                    p.advance_frames(Frames(u64::from(rate) * 2)).unwrap();
                    let started = p
                        .trace()
                        .iter()
                        .find(|event| {
                            event.kind
                                == TraceKind::SegmentStarted {
                                    guid: Some(Guid::from_bytes_le([2; 16])),
                                    iteration: 0,
                                }
                        })
                        .unwrap();
                    assert_eq!(
                        (started.tick.0, started.frame.0),
                        (nested_tick + 3072, 5800 + u64::from(rate) * 2)
                    );
                    p.advance_frames(Frames(1)).unwrap();
                    (
                        Timing::Measure,
                        nested_tick + 6144,
                        5800 + u64::from(rate) * 4,
                    )
                }
            };
            p.stop(timing).unwrap();
            p.advance_frames(Frames(expected_frame - p.position().0))
                .unwrap();
            let stopped = p
                .trace()
                .iter()
                .find(|event| event.kind == TraceKind::Stopped)
                .unwrap();
            assert_eq!(
                (stopped.tick.0, stopped.frame.0),
                (expected_tick, expected_frame),
                "{followup} rate={rate}"
            );
        }
    }
}

#[test]
fn beat_aligned_bridge_measure_control_uses_the_bridge_beat_as_origin() {
    let (source, target) = source(120., [4, 4, 4, 0], false, false, true);
    let mut p = Performance::builder()
        .sample_rate(48000)
        .trace_capacity(10000)
        .build()
        .unwrap();
    p.play(source, Timing::Instant).unwrap();
    p.advance_frames(Frames(4799)).unwrap();
    p.transition(Some(target), Embellishment::Groove, Timing::Beat)
        .unwrap();
    p.advance_frames(Frames(24001 - 4799)).unwrap();
    p.stop(Timing::Measure).unwrap();
    p.advance_frames(Frames(120000 - 24001)).unwrap();
    let stopped = p
        .trace()
        .iter()
        .find(|event| event.kind == TraceKind::Stopped)
        .unwrap();
    assert_eq!((stopped.tick.0, stopped.frame.0), (3840, 120000));
}

#[test]
fn fill_preserves_score_tempo_when_style_nominal_tempo_differs() {
    // DirectMusic behavior: the 70 BPM source retains 70 through its fill;
    // the target introduces 95 BPM only after the one-measure bridge.
    let tempo_track = |tempo: f64| {
        let mut data = 16_u32.to_le_bytes().to_vec();
        data.extend(0_i32.to_le_bytes());
        data.extend([0; 4]);
        data.extend(tempo.to_le_bytes());
        track(&chunk(b"tetr", &data))
    };
    let source_tracks = [
        track(&container(b"LIST", b"sttr", &style_reference(0, "a.sty"))),
        track(&container(
            b"RIFF",
            b"DMBT",
            &container(b"LIST", b"lbdl", &band(0, 10, 64)),
        )),
        track(&container(b"LIST", b"cord", &chord(0, 12))),
        tempo_track(70.),
    ]
    .concat();
    let mut files = MemoryResolver::new();
    files.insert("source.sgt", segment(&source_tracks, 1));
    files.insert("target.sgt", segment(&tempo_track(95.), 2));
    files.insert("a.sty", style(20, 95., [4, 4, 4, 0]));
    files.insert(
        "original.dls",
        include_bytes!("../fixtures/synthetic/original.dls").as_slice(),
    );
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let source = loader.load_segment("source.sgt").unwrap();
    let target = loader.load_segment("target.sgt").unwrap();
    for rate in [44100, 48000] {
        let mut p = Performance::builder()
            .sample_rate(rate)
            .trace_capacity(10000)
            .build()
            .unwrap();
        p.play(source.clone(), Timing::Instant).unwrap();
        let request_frame = u64::from(rate) * 121 / 10;
        p.advance_frames(Frames(request_frame)).unwrap();
        p.transition(Some(target.clone()), Embellishment::Fill, Timing::Measure)
            .unwrap();
        let expected_target = (20.0 * 60.0 / 70.0 * f64::from(rate)).ceil() as u64;
        p.advance_frames(Frames(expected_target - request_frame + 1))
            .unwrap();
        let bridge = p
            .trace()
            .iter()
            .find(|e| e.tick.0 == 12288 && matches!(e.kind, TraceKind::Tempo(_)))
            .unwrap();
        assert_eq!(bridge.kind, TraceKind::Tempo(70.));
        let start = p
            .trace()
            .iter()
            .find(|e| {
                matches!(e.kind, TraceKind::SegmentStarted { guid: Some(guid), iteration: 0 }
                    if guid == Guid::from_bytes_le([2; 16]))
            })
            .unwrap();
        assert_eq!((start.tick.0, start.frame.0), (15360, expected_target));
    }
}
