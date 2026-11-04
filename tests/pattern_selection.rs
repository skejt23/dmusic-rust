//! Pattern classes allowed by Windows DirectMusic; RNG sequences are not compared.
use dmusic::{Embellishment, Frames, Loader, MemoryResolver, Performance, Timing, TraceKind};
fn source() -> dmusic::Segment {
    let mut r = MemoryResolver::new();
    for (name, bytes) in [
        (
            "tone.sgt",
            include_bytes!("../fixtures/synthetic/dm-selection.sgt").as_slice(),
        ),
        (
            "tone.sty",
            include_bytes!("../fixtures/synthetic/dm-selection.sty").as_slice(),
        ),
        (
            "tone.dls",
            include_bytes!("../fixtures/synthetic/dm-selection.dls").as_slice(),
        ),
    ] {
        r.insert(name, bytes.to_vec());
    }
    let mut l = Loader::new();
    l.add_resolver(r);
    l.load_segment("tone.sgt").unwrap()
}
fn allowed(command: u8, key: u8) -> bool {
    include_str!("../fixtures/synthetic/dm-selection-classes.csv")
        .lines()
        .skip(1)
        .any(|line| {
            let (c, keys) = line.split_once(',').unwrap();
            c.parse::<u8>().unwrap() == command
                && keys.split('|').any(|n| n.parse::<u8>().unwrap() == key)
        })
}
fn p(rate: u32, draw: u32) -> Performance {
    Performance::builder()
        .sample_rate(rate)
        .max_events(256)
        .max_voices(16)
        .max_channels(16)
        .trace_capacity(2000)
        .scripted_rng(vec![draw; 512])
        .build()
        .unwrap()
}
#[test]
fn command_tracks_select_only_allowed_pattern_classes() {
    let source = source();
    for rate in [22050, 48000] {
        for draw in 0..32 {
            let mut p = p(rate, draw);
            p.play(source.clone(), Timing::Instant).unwrap();
            p.advance_frames(Frames(u64::from(rate) * 8)).unwrap();
            let notes: Vec<_> = p
                .trace()
                .iter()
                .filter_map(|e| {
                    if let TraceKind::NoteOn { note, .. } = e.kind {
                        Some((e.tick.0, note))
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(notes.len(), 20);
            for (i, (tick, key)) in notes.into_iter().enumerate() {
                let command = (i % 5) as u8;
                assert_eq!(tick, 3072 * i as u64 + 192);
                assert!(
                    allowed(command, key),
                    "rate {rate} draw {draw} command {command} incorrectly selected key {key}"
                );
            }
        }
    }
}
#[test]
fn public_transitions_select_allowed_classes_at_every_supported_boundary() {
    let source = source();
    for rate in [22050, 48000] {
        for draw in 0..16 {
            for (emb, command) in [
                (Embellishment::Groove, 0),
                (Embellishment::Fill, 1),
                (Embellishment::Intro, 2),
                (Embellishment::Break, 3),
                (Embellishment::End, 4),
            ] {
                for timing in [Timing::Instant, Timing::Grid, Timing::Beat, Timing::Measure] {
                    let mut p = p(rate, draw);
                    p.play(source.clone(), Timing::Instant).unwrap();
                    p.advance_frames(Frames(200)).unwrap();
                    let from = p.trace().len();
                    p.transition(None, emb, timing).unwrap();
                    p.advance_frames(Frames(u64::from(rate))).unwrap();
                    let notes: Vec<_> = p.trace()[from..]
                        .iter()
                        .filter_map(|e| {
                            if let TraceKind::NoteOn { note, .. } = e.kind {
                                Some((e.tick.0, note))
                            } else {
                                None
                            }
                        })
                        .collect();
                    let at = p.trace()[from..]
                        .iter()
                        .find_map(|e| {
                            if matches!(e.kind,TraceKind::Command{command:c,..}if c==command) {
                                Some(e.tick.0)
                            } else {
                                None
                            }
                        })
                        .unwrap();
                    let chosen: Vec<_> =
                        notes.into_iter().filter(|(tick, _)| *tick >= at).collect();
                    assert_eq!(chosen.len(), 1, "{emb:?}/{timing:?}");
                    assert!(
                        allowed(command, chosen[0].1),
                        "rate {rate} draw {draw} {emb:?}/{timing:?} selected {:?}",
                        chosen[0]
                    );
                }
            }
        }
    }
}
