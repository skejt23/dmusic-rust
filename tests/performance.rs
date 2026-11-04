use dmusic::{
    Channels, DirectoryResolver, Embellishment, Frames, Loader, Performance, PlaybackError, Timing,
    TraceEvent, TraceKind,
};

fn segment() -> dmusic::Segment {
    let mut loader = Loader::new();
    loader.add_resolver(DirectoryResolver::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/synthetic"
    )));
    loader.load_segment("original.sgt").unwrap()
}
fn performance(rate: u32) -> Performance {
    Performance::builder()
        .sample_rate(rate)
        .channels(Channels::Stereo)
        .trace_capacity(10000)
        .scripted_rng(vec![0; 128])
        .build()
        .unwrap()
}
fn notes(trace: &[TraceEvent]) -> Vec<(u64, u64, u8, bool)> {
    trace
        .iter()
        .filter_map(|event| match event.kind {
            TraceKind::NoteOn { note, .. } => Some((event.tick.0, event.frame.0, note, true)),
            TraceKind::NoteOff { note, .. } => Some((event.tick.0, event.frame.0, note, false)),
            _ => None,
        })
        .collect()
}

#[test]
fn synthetic_notes_use_exact_ideal_frames_and_startup_order() {
    let mut p = performance(48000);
    p.play(segment(), Timing::Instant).unwrap();
    p.advance_frames(Frames(48000)).unwrap();
    assert_eq!(
        notes(p.trace()),
        vec![
            (0, 0, 60, true),
            (383, 11969, 60, false),
            (768, 24000, 64, true),
            (1151, 35969, 64, false)
        ]
    );
    let relevant: Vec<_> = p
        .trace()
        .iter()
        .filter_map(|e| match e.kind {
            TraceKind::Style { .. } => Some("style"),
            TraceKind::Band { .. } => Some("band"),
            TraceKind::Tempo(_) => Some("tempo"),
            TraceKind::Command { .. } => Some("command"),
            TraceKind::NoteOn { .. } => Some("note"),
            _ => None,
        })
        .collect();
    assert_eq!(
        &relevant[..5],
        &["style", "band", "tempo", "command", "note"]
    );
}

#[test]
fn every_render_partition_has_identical_musical_trace() {
    for rate in [44100, 48000] {
        let duration = u64::from(rate) * 2;
        let mut baseline = performance(rate);
        baseline.play(segment(), Timing::Instant).unwrap();
        baseline.advance_frames(Frames(duration)).unwrap();
        for block in [1, 31, 64, 127, 256, 511, 1024] {
            let mut p = performance(rate);
            p.play(segment(), Timing::Instant).unwrap();
            let mut remaining = duration;
            while remaining > 0 {
                let n = remaining.min(block);
                p.advance_frames(Frames(n)).unwrap();
                remaining -= n;
            }
            assert_eq!(p.trace(), baseline.trace(), "rate {rate} block {block}");
            assert_eq!(p.musical_position().0, 3072);
            assert_eq!(p.position().0, duration);
        }
    }
}

#[test]
fn independent_performances_replay_without_mutating_shared_startup() {
    let source = segment();
    let mut a = performance(48000);
    let mut b = performance(48000);
    a.play(source.clone(), Timing::Instant).unwrap();
    a.advance_frames(Frames(48000)).unwrap();
    b.play(source.clone(), Timing::Instant).unwrap();
    b.advance_frames(Frames(48000)).unwrap();
    assert_eq!(a.trace(), b.trace());
    let startup = source
        .file()
        .tracks
        .iter()
        .flat_map(|t| &t.events)
        .find(|e| matches!(e, dmusic::formats::TrackEvent::Style { .. }))
        .unwrap();
    assert_eq!(startup.time(), -1);
    a.stop(Timing::Instant).unwrap();
    a.advance_frames(Frames(0)).unwrap();
    a.clear_trace();
    a.play(source, Timing::Instant).unwrap();
    a.advance_frames(Frames(48000)).unwrap();
    assert_eq!(notes(a.trace()).len(), 4);
}

#[test]
fn stop_boundaries_and_replacement_are_absolute_frames() {
    for (timing, tick, frame) in [
        (Timing::Instant, 153, 4800),
        (Timing::Grid, 192, 6000),
        (Timing::Beat, 768, 24000),
        (Timing::Measure, 3072, 96000),
    ] {
        let mut p = performance(48000);
        p.play(segment(), Timing::Instant).unwrap();
        p.advance_frames(Frames(4800)).unwrap();
        p.stop(timing).unwrap();
        p.advance_frames(Frames(frame - 4800)).unwrap();
        assert!(!p.is_playing(), "{timing:?}");
        let stopped = p
            .trace()
            .iter()
            .find(|e| e.kind == TraceKind::Stopped)
            .unwrap();
        assert_eq!(stopped.tick.0, tick);
        assert_eq!(stopped.frame.0, frame);
    }
}

#[test]
fn transition_to_silence_is_one_measure_including_end_and_intro() {
    let mut p = performance(48000);
    p.play(segment(), Timing::Instant).unwrap();
    p.advance_frames(Frames(0)).unwrap();
    p.transition(None, Embellishment::EndAndIntro, Timing::Instant)
        .unwrap();
    p.advance_frames(Frames(95999)).unwrap();
    assert!(p.is_playing());
    p.advance_frames(Frames(1)).unwrap();
    assert!(!p.is_playing());
    let command = p
        .trace()
        .iter()
        .rev()
        .find(|e| matches!(e.kind, TraceKind::Command { command: 4, .. }))
        .unwrap();
    assert_eq!(command.frame.0, 0);
}

#[test]
fn trace_overflow_and_script_exhaustion_are_explicit() {
    let mut p = Performance::builder().trace_capacity(1).build().unwrap();
    p.play(segment(), Timing::Instant).unwrap();
    assert!(matches!(
        p.advance_frames(Frames(1)),
        Err(PlaybackError::CapacityExceeded("trace events"))
    ));
    assert!(matches!(
        p.advance_frames(Frames(1)),
        Err(PlaybackError::Faulted)
    ));
    let mut p = Performance::builder()
        .scripted_rng(Vec::<u32>::new())
        .build()
        .unwrap();
    p.play(segment(), Timing::Instant).unwrap();
    assert!(matches!(
        p.advance_frames(Frames(1)),
        Err(PlaybackError::RandomSequenceExhausted)
    ));
}

#[test]
fn invalid_configuration_and_alignment_are_rejected() {
    assert!(Performance::builder().sample_rate(0).build().is_err());
    assert!(Performance::builder().max_events(0).build().is_err());
    let mut p = performance(48000);
    let mut output = [123.; 3];
    assert!(p.render(&mut output).is_err());
    assert_eq!(output, [0.; 3]);
}

#[test]
fn instant_replacement_anchors_note_durations_to_request_frame() {
    let mut p = performance(48000);
    p.play(segment(), Timing::Instant).unwrap();
    p.advance_frames(Frames(4801)).unwrap();
    p.clear_trace();
    p.play(segment(), Timing::Instant).unwrap();
    p.advance_frames(Frames(12000)).unwrap();
    assert_eq!(
        notes(p.trace()),
        vec![(153, 4801, 60, true), (536, 16770, 60, false)]
    );
}

fn binary_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.extend((payload.len() as u32).to_le_bytes());
    out.extend(payload);
    if !payload.len().is_multiple_of(2) {
        out.push(0)
    }
    out
}
fn binary_container(id: &[u8; 4], form: &[u8; 4], children: &[u8]) -> Vec<u8> {
    let mut payload = form.to_vec();
    payload.extend(children);
    binary_chunk(id, &payload)
}
fn tempo_segment(header: [u32; 6], tempos: &[(i32, f64)]) -> dmusic::Segment {
    let mut events = 16_u32.to_le_bytes().to_vec();
    for (time, tempo) in tempos {
        events.extend(time.to_le_bytes());
        events.extend(0_u32.to_le_bytes());
        events.extend(tempo.to_le_bytes());
    }
    let track = binary_container(b"RIFF", b"DMTK", &binary_chunk(b"tetr", &events));
    let mut children = binary_chunk(
        b"segh",
        &header
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    children.extend(binary_container(b"LIST", b"trkl", &track));
    let bytes = binary_container(b"RIFF", b"DMSG", &children);
    let mut memory = dmusic::MemoryResolver::new();
    memory.insert("tempo.sgt", bytes);
    let mut loader = Loader::new();
    loader.add_resolver(memory);
    loader.load_segment("tempo.sgt").unwrap()
}

#[test]
fn tempo_map_is_piecewise_correct_and_partition_independent() {
    let source = tempo_segment(
        [0, 2304, 0, 0, 0, 0],
        &[(0, 120.), (768, 60.), (1536, 180.)],
    );
    for rate in [44100, 48000] {
        let frames = if rate == 48000 { 88000 } else { 80850 };
        let mut baseline = performance(rate);
        baseline.play(source.clone(), Timing::Instant).unwrap();
        baseline.advance_frames(Frames(frames)).unwrap();
        assert!(!baseline.is_playing());
        let onsets: Vec<_> = baseline
            .trace()
            .iter()
            .filter_map(|event| {
                if matches!(event.kind, TraceKind::Tempo(_)) {
                    Some(event.frame.0)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            onsets,
            if rate == 48000 {
                vec![0, 24000, 72000]
            } else {
                vec![0, 22050, 66150]
            }
        );
        for block in [1, 31, 127, 511, 1024] {
            let mut p = performance(rate);
            p.play(source.clone(), Timing::Instant).unwrap();
            let mut remaining = frames;
            while remaining > 0 {
                let count = remaining.min(block);
                p.advance_frames(Frames(count)).unwrap();
                remaining -= count;
            }
            assert_eq!(
                p.trace(),
                baseline.trace(),
                "tempo map rate {rate}, block {block}"
            );
        }
    }
}

#[test]
fn playback_offsets_repeats_startup_and_final_stop_use_actual_spans() {
    let source = tempo_segment([2, 1000, 200, 100, 600, 0], &[(-1, 120.)]);
    let mut p = performance(48000);
    p.play(source, Timing::Instant).unwrap();
    p.advance_frames(Frames(56250)).unwrap();
    assert!(!p.is_playing());
    let starts: Vec<_> = p
        .trace()
        .iter()
        .filter_map(|event| {
            if let TraceKind::SegmentStarted { iteration, .. } = event.kind {
                Some((iteration, event.tick.0, event.frame.0))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(starts, vec![(0, 0, 0), (1, 800, 25000), (2, 1300, 40625)]);
    assert_eq!(
        p.trace()
            .iter()
            .filter(|event| matches!(event.kind, TraceKind::Tempo(120.)))
            .count(),
        3
    );
    assert_eq!(
        p.trace()
            .iter()
            .find(|event| event.kind == TraceKind::Stopped)
            .unwrap()
            .frame
            .0,
        56250
    );
}

#[test]
fn pre_offset_tempo_state_matches_declared_duration_and_reinitializes_each_loop() {
    for repeats in [0_u32, 1] {
        let source = tempo_segment(
            [repeats, 6144, 768, 768, 6144, 0],
            &[(0, 120.), (3072, 60.)],
        );
        assert_eq!(source.duration(), std::time::Duration::from_millis(5500));
        for rate in [44100, 48000] {
            let expected = (u64::from(rate) * 11 / 2) * u64::from(repeats + 1);
            let mut p = performance(rate);
            p.play(source.clone(), Timing::Instant).unwrap();
            p.advance_frames(Frames(expected - 1)).unwrap();
            assert!(
                p.is_playing(),
                "premature stop, repeat {repeats} rate {rate}"
            );
            p.advance_frames(Frames(1)).unwrap();
            assert!(
                !p.is_playing(),
                "duration mismatch, repeat {repeats} rate {rate}"
            );
            let stop = p
                .trace()
                .iter()
                .find(|event| event.kind == TraceKind::Stopped)
                .unwrap();
            assert_eq!(stop.frame.0, expected);
            let tempos: Vec<_> = p
                .trace()
                .iter()
                .filter_map(|event| {
                    if let TraceKind::Tempo(value) = event.kind {
                        Some((event.frame.0, value))
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(tempos[0], (0, 120.));
            if repeats != 0 {
                assert!(
                    tempos.contains(&(u64::from(rate) * 11 / 2, 120.)),
                    "loop must restore its prefix tempo"
                );
            }
        }
    }
}

#[test]
fn declared_duration_uses_queue_replacement_and_separate_prefix_normalization() {
    let cases = [
        ([0, 768, 0, 0, 0, 0], vec![(0, 120.), (5, 60.)]),
        ([0, 1536, 768, 0, 0, 0], vec![(767, 120.), (769, 60.)]),
    ];
    for (header, tempos) in cases {
        let source = tempo_segment(header, &tempos);
        for rate in [44100, 48000] {
            let expected = (source.duration().as_secs_f64() * f64::from(rate)).ceil() as u64;
            let mut p = performance(rate);
            p.play(source.clone(), Timing::Instant).unwrap();
            p.advance_frames(Frames(expected - 1)).unwrap();
            assert!(p.is_playing(), "early stop for {:?}", tempos);
            p.advance_frames(Frames(1)).unwrap();
            assert!(
                !p.is_playing(),
                "duration differs from normalized queue for {:?}",
                tempos
            );
        }
    }
}

#[test]
fn loader_rejects_applied_prefix_tempos_outside_clock_range() {
    for bpm in [1e-7_f64, 1e7] {
        let events = [(0, bpm)];
        let mut table = 16_u32.to_le_bytes().to_vec();
        for (time, tempo) in events {
            table.extend(i32::to_le_bytes(time));
            table.extend(0_u32.to_le_bytes());
            table.extend(tempo.to_le_bytes());
        }
        let track = binary_container(b"RIFF", b"DMTK", &binary_chunk(b"tetr", &table));
        let mut children = binary_chunk(
            b"segh",
            &[0_u32, 1536, 768, 0, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        children.extend(binary_container(b"LIST", b"trkl", &track));
        let mut memory = dmusic::MemoryResolver::new();
        memory.insert(
            "invalid-tempo.sgt",
            binary_container(b"RIFF", b"DMSG", &children),
        );
        let mut loader = Loader::new();
        loader.add_resolver(memory);
        assert!(matches!(
            loader.load_segment("invalid-tempo.sgt").unwrap_err().kind,
            dmusic::LoadErrorKind::Prepare(PlaybackError::InvalidData(_))
        ));
    }
}

#[test]
fn ordinary_style_and_band_before_play_start_initialize_audible_state() {
    let mut bytes = include_bytes!("../fixtures/synthetic/original.sgt").to_vec();
    let header = bytes.windows(4).position(|v| v == b"segh").unwrap() + 8;
    bytes[header + 8..header + 12].copy_from_slice(&768_u32.to_le_bytes());
    let stamp = bytes.windows(4).position(|v| v == b"stmp").unwrap() + 8;
    bytes[stamp..stamp + 4].copy_from_slice(&0_u32.to_le_bytes());
    let mut files = dmusic::MemoryResolver::new();
    files.insert("offset.sgt", bytes);
    files.insert(
        "original.sty",
        include_bytes!("../fixtures/synthetic/original.sty").as_slice(),
    );
    files.insert(
        "original.dls",
        include_bytes!("../fixtures/synthetic/original.dls").as_slice(),
    );
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let source = loader.load_segment("offset.sgt").unwrap();
    assert_eq!(source.duration(), std::time::Duration::from_millis(3500));
    let mut p = performance(48000);
    p.play(source, Timing::Instant).unwrap();
    let mut output = [1_f32; 512];
    p.render(&mut output).unwrap();
    assert!(
        output.iter().any(|v| v.abs() > 0.01),
        "pre-offset style/band must produce audio"
    );
    assert_eq!(p.beats_per_minute(), 120.);
    assert_eq!(p.time_signature().grids_per_beat, 4);
    render_to(&mut p, 168000, false);
    assert!(!p.is_playing());
    assert_eq!(
        p.trace()
            .iter()
            .find(|event| event.kind == TraceKind::Stopped)
            .unwrap()
            .frame
            .0,
        168000
    );
}

#[test]
fn extreme_frame_requests_return_errors_without_arithmetic_panics() {
    let mut p = performance(48000);
    assert!(matches!(
        p.advance_frames(Frames(u64::MAX)),
        Err(PlaybackError::TimeOverflow)
    ));
}

#[test]
fn signed_and_float_buffers_share_event_clock_across_irregular_partitions() {
    for channels in [Channels::Mono, Channels::Stereo] {
        let source = tempo_segment(
            [1, 2304, 0, 0, 0, 0],
            &[(0, 120.), (768, 60.), (1536, 180.)],
        );
        let build = || {
            Performance::builder()
                .sample_rate(48000)
                .channels(channels)
                .trace_capacity(1000)
                .build()
                .unwrap()
        };
        let mut floats = build();
        let mut integers = build();
        floats.play(source.clone(), Timing::Instant).unwrap();
        integers.play(source, Timing::Instant).unwrap();
        let blocks = [1_usize, 31, 64, 127, 256, 511, 17];
        let mut frame = 0;
        let mut index = 0;
        let mut f = [1_f32; 1024];
        let mut i = [123_i16; 1024];
        while frame < 200000 {
            let frames = blocks[index % blocks.len()].min(200000 - frame);
            let scalar = frames * channels.count();
            floats.render(&mut f[..scalar]).unwrap();
            integers.render_i16(&mut i[..scalar]).unwrap();
            frame += frames;
            index += 1;
        }
        assert_eq!(integers.trace(), floats.trace());
        assert_eq!(integers.position(), floats.position());
        assert_eq!(integers.musical_position(), floats.musical_position());
        assert!(
            integers
                .trace()
                .iter()
                .any(|event| matches!(event.kind, TraceKind::SegmentStarted { iteration: 1, .. }))
        );
    }
}

fn variant_segments() -> (dmusic::Segment, dmusic::Segment) {
    let original = include_bytes!("../fixtures/synthetic/original.sgt").to_vec();
    let mut target = original.clone();
    let guid = target.windows(4).position(|v| v == b"guid").unwrap() + 8;
    target[guid] = 0x44;
    let header = target.windows(4).position(|v| v == b"segh").unwrap() + 8;
    target[header..header + 4].copy_from_slice(&2_u32.to_le_bytes());
    let mut files = dmusic::MemoryResolver::new();
    files.insert("source.sgt", original);
    files.insert("target.sgt", target);
    files.insert(
        "original.sty",
        include_bytes!("../fixtures/synthetic/original.sty").as_slice(),
    );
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
fn render_to(performance: &mut Performance, end: u64, mixed_formats: bool) {
    let mut floats = [1_f32; 1024];
    let mut integers = [123_i16; 1024];
    let blocks = [31_u64, 127, 64, 511, 1, 256];
    let mut index = 0;
    while performance.position().0 < end {
        let frames = (end - performance.position().0).min(blocks[index % blocks.len()]) as usize;
        let scalars = frames * performance.channels().count();
        if mixed_formats && index.is_multiple_of(2) {
            performance.render_i16(&mut integers[..scalars]).unwrap();
        } else {
            performance.render(&mut floats[..scalars]).unwrap();
            assert!(floats[..scalars].iter().all(|v| v.is_finite()));
        }
        index += 1;
    }
}

#[test]
fn transitions_cover_supported_embellishments_boundaries_and_repeated_target() {
    let (source, target) = variant_segments();
    for embellishment in [
        Embellishment::None,
        Embellishment::Groove,
        Embellishment::Fill,
        Embellishment::Intro,
        Embellishment::Break,
        Embellishment::End,
    ] {
        for (timing, boundary_tick, boundary_frame) in [
            (Timing::Instant, 153_u64, 4801_u64),
            (Timing::Grid, 192, 6000),
            (Timing::Beat, 768, 24000),
            (Timing::Measure, 3072, 96000),
        ] {
            let mut p = performance(48000);
            p.play(source.clone(), Timing::Instant).unwrap();
            render_to(&mut p, 4801, false);
            p.transition(Some(target.clone()), embellishment, timing)
                .unwrap();
            let transition_ticks = if embellishment == Embellishment::None {
                0
            } else {
                3072
            };
            let transition_frames = if embellishment == Embellishment::None {
                0
            } else {
                96000
            };
            let target_frame = boundary_frame + transition_frames;
            render_to(&mut p, target_frame + 192000, true);
            let starts: Vec<_> = p
                .trace()
                .iter()
                .filter_map(|event| {
                    if let TraceKind::SegmentStarted { guid, iteration } = event.kind {
                        if guid == target.guid() {
                            Some((iteration, event.tick.0, event.frame.0))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(
                starts,
                vec![
                    (0, boundary_tick + transition_ticks, target_frame),
                    (
                        1,
                        boundary_tick + transition_ticks + 6144,
                        target_frame + 192000
                    )
                ],
                "{embellishment:?}/{timing:?}"
            );
            assert!(p.is_playing());
            assert!(p.release_stopped_assets().is_err());
            p.stop(Timing::Instant).unwrap();
            p.render(&mut []).unwrap();
            p.release_stopped_assets().unwrap();
            if embellishment != Embellishment::None {
                let expected = match embellishment {
                    Embellishment::Groove => 0,
                    Embellishment::Fill => 1,
                    Embellishment::Intro => 3,
                    Embellishment::Break => 2,
                    Embellishment::End => 4,
                    _ => unreachable!(),
                };
                assert!(
                    p.trace().iter().any(|event| event.frame.0 == boundary_frame
                        && matches!(event.kind,TraceKind::Pattern{index,..}if index==expected)),
                    "source selection {embellishment:?}/{timing:?}"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires DMUSIC_CORPUS and DMUSIC_CORPUS_SEGMENTS (three segment names)"]
fn local_corpus_event_execution() {
    let (mut loader, _) = external_loader();
    for name in corpus_segment_names() {
        let segment = loader.load_segment(&name).unwrap();
        let mut p = Performance::builder()
            .sample_rate(48000)
            .trace_capacity(100000)
            .seed(42)
            .build()
            .unwrap();
        p.play(segment, Timing::Instant).unwrap();
        p.advance_frames(Frames(48000 * 20)).unwrap();
        assert!(
            p.trace()
                .iter()
                .any(|e| matches!(e.kind, TraceKind::NoteOn { .. })),
            "{name}"
        );
    }
}

fn corpus_segment_names() -> [String; 3] {
    let names = std::env::var("DMUSIC_CORPUS_SEGMENTS")
        .expect("set DMUSIC_CORPUS_SEGMENTS to three comma-separated segment names");
    let names = names
        .split(',')
        .map(|n| n.trim().to_owned())
        .collect::<Vec<_>>();
    names
        .try_into()
        .expect("provide exactly three segment names")
}

fn external_loader() -> (Loader, Vec<std::path::PathBuf>) {
    let directory =
        std::path::PathBuf::from(std::env::var_os("DMUSIC_CORPUS").expect("set DMUSIC_CORPUS"));
    let mut directories = vec![directory];
    let mut cursor = 0;
    while cursor < directories.len() {
        let children = std::fs::read_dir(&directories[cursor])
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir() && !path.is_symlink())
            .collect::<Vec<_>>();
        directories.extend(children);
        cursor += 1;
        assert!(directories.len() <= 4096, "corpus directory limit");
    }
    directories.sort();
    let mut loader = Loader::new();
    for directory in &directories {
        loader.add_resolver(DirectoryResolver::new(directory));
    }
    (loader, directories)
}

#[test]
#[ignore = "requires DMUSIC_CORPUS and DMUSIC_CORPUS_SEGMENTS; tests 72 transition combinations"]
fn local_corpus_transitions_cover_supported_embellishments_and_boundaries() {
    let (mut loader, directories) = external_loader();
    let names = corpus_segment_names();
    let segments = names
        .clone()
        .map(|name| loader.load_segment(&name).unwrap());
    let mut completed = 0;
    for index in 0..segments.len() {
        let source = &segments[index];
        let target = &segments[(index + 1) % segments.len()];
        assert_ne!(source.guid(), target.guid());
        let style_name = source
            .file()
            .tracks
            .iter()
            .flat_map(|track| &track.events)
            .find_map(|event| match event {
                dmusic::formats::TrackEvent::Style { time, reference } if *time <= 0 => {
                    reference.file.as_deref()
                }
                _ => None,
            })
            .expect("startup style");
        let path = directories
            .iter()
            .map(|directory| directory.join(style_name))
            .find(|path| path.is_file())
            .unwrap();
        let style = dmusic::StyleFile::parse(&std::fs::read(path).unwrap()).unwrap();
        // Separate public target-start check: score tempo, not the style's nominal tempo.
        let mut target_start_control = Performance::builder()
            .sample_rate(48000)
            .seed(42)
            .trace_capacity(1000)
            .build()
            .unwrap();
        target_start_control
            .play(target.clone(), Timing::Instant)
            .unwrap();
        target_start_control.advance_frames(Frames(0)).unwrap();
        let target_signature = target_start_control.time_signature();
        let target_tempo = target_start_control.beats_per_minute();
        assert!(
            target_start_control
                .trace()
                .iter()
                .any(|event| matches!(event.kind, TraceKind::Style { .. }))
        );
        assert!(
            target_start_control
                .trace()
                .iter()
                .any(|event| event.frame.0 == 0 && matches!(event.kind, TraceKind::Tempo(_)))
        );
        // The selected game segments use quarter-note beats. Meter sets boundary
        // widths; tempo-to-tick time uses 768 ticks per quarter note.
        assert_eq!(style.time_signature.beat, 4, "source corpus beat profile");
        assert_eq!(target_signature.beat, 4, "target corpus beat profile");
        for embellishment in [
            Embellishment::None,
            Embellishment::Groove,
            Embellishment::Fill,
            Embellishment::Intro,
            Embellishment::Break,
            Embellishment::End,
        ] {
            for timing in [Timing::Instant, Timing::Grid, Timing::Beat, Timing::Measure] {
                let mut p = Performance::builder()
                    .sample_rate(48000)
                    .trace_capacity(100000)
                    .scripted_rng([0, 1, 0x80000000, u32::MAX, 2, 7, 0x12345678, 42].repeat(4096))
                    .build()
                    .unwrap();
                p.play(source.clone(), Timing::Instant).unwrap();
                render_to(&mut p, 8191, false);
                assert_eq!(p.time_signature(), style.time_signature);
                assert!(
                    p.trace()
                        .iter()
                        .all(|event| !matches!(event.kind, TraceKind::Tempo(_))
                            || event.frame.0 == 0),
                    "initial tempo must be constant in this fixture"
                );
                let signature = p.time_signature();
                let denominator = if signature.beat == 0 {
                    256
                } else {
                    u64::from(signature.beat)
                };
                let beat = 3072 / denominator;
                let measure = beat * u64::from(signature.beats_per_measure);
                let ticks = p.musical_position().0;
                let boundary_tick = match timing {
                    Timing::Instant => ticks,
                    Timing::Grid => {
                        let grid = beat / u64::from(signature.grids_per_beat);
                        (ticks / grid + 1) * grid
                    }
                    Timing::Beat => (ticks / beat + 1) * beat,
                    Timing::Measure => (ticks / measure + 1) * measure,
                };
                let ideal_boundary = if timing == Timing::Instant {
                    8191.
                } else {
                    boundary_tick as f64 * 48000. * 60. / (768. * p.beats_per_minute())
                };
                let (bridge_measure, bridge_tempo) = if embellishment == Embellishment::Intro {
                    (
                        768 * u64::from(target_signature.beats_per_measure),
                        target_tempo,
                    )
                } else {
                    (measure, p.beats_per_minute())
                };
                let transition_ticks = if embellishment == Embellishment::None {
                    0
                } else {
                    bridge_measure
                };
                let ideal_target =
                    ideal_boundary + transition_ticks as f64 * 48000. * 60. / (768. * bridge_tempo);
                let target_frame = (ideal_target - 1e-9).ceil() as u64;
                p.transition(Some(target.clone()), embellishment, timing)
                    .unwrap();
                render_to(&mut p, target_frame + 2048, true);
                let start=p.trace().iter().find(|event|matches!(event.kind,TraceKind::SegmentStarted{guid,..}if guid==target.guid())).expect("target startup");
                assert_eq!(
                    (start.tick.0, start.frame.0),
                    (boundary_tick + transition_ticks, target_frame),
                    "{} -> {}, {embellishment:?}/{timing:?}",
                    names[index],
                    names[(index + 1) % names.len()]
                );
                assert!(
                    p.trace().iter().any(|event| event.frame.0 >= target_frame
                        && matches!(event.kind, TraceKind::NoteOn { .. })),
                    "target must emit notes"
                );
                assert!(p.release_stopped_assets().is_err());
                p.stop(Timing::Instant).unwrap();
                let stopped_end = p.position().0 + 24000;
                render_to(&mut p, stopped_end, false);
                assert!(!p.is_playing());
                p.release_stopped_assets().unwrap();
                p.play(source.clone(), Timing::Instant).unwrap();
                let replay_end = p.position().0 + 1024;
                render_to(&mut p, replay_end, true);
                assert!(p.is_playing());
                completed += 1;
            }
        }
    }
    assert_eq!(completed, 72);
    println!("rendered {completed} local transition cases with scripted randomness");
}
