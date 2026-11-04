use dmusic::{
    DirectoryResolver, Embellishment, Frames, Loader, Performance, Timing, TraceKind,
    formats::TrackEvent,
};

#[test]
fn transition_without_an_authored_chord_does_not_inject_a_note_off() {
    let mut loader = Loader::new();
    loader.add_resolver(DirectoryResolver::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/synthetic"
    )));
    let source = loader.load_segment("original.sgt").unwrap();
    assert!(
        source
            .file()
            .tracks
            .iter()
            .flat_map(|track| &track.events)
            .all(|event| !matches!(event, TrackEvent::Chord(_))),
        "this regression must exercise the typed fallback chord"
    );
    for (timing, bridge_frame) in [(Timing::Instant, 4801), (Timing::Beat, 24000)] {
        let mut p = Performance::builder()
            .sample_rate(48000)
            .trace_capacity(1000)
            .scripted_rng(vec![0; 128])
            .build()
            .unwrap();
        p.play(source.clone(), Timing::Instant).unwrap();
        p.advance_frames(Frames(4801)).unwrap();
        p.transition(None, Embellishment::End, timing).unwrap();
        p.advance_frames(Frames(bridge_frame - 4801)).unwrap();
        let bridge: Vec<_> = p
            .trace()
            .iter()
            .filter(|event| event.frame.0 == bridge_frame)
            .collect();
        assert!(
            bridge
                .iter()
                .any(|event| matches!(event.kind, TraceKind::AllNotesOff))
        );
        assert!(
            bridge
                .iter()
                .any(|event| matches!(event.kind, TraceKind::Command { command: 4, .. }))
        );
        assert!(
            bridge
                .iter()
                .any(|event| matches!(event.kind, TraceKind::NoteOn { .. }))
        );
        assert!(
            bridge
                .iter()
                .all(|event| !matches!(event.kind, TraceKind::NoteOff { .. })),
            "the no-chord bridge must not reinterpret a zero chord tag as note-off: {bridge:?}"
        );
        p.advance_frames(Frames(96000)).unwrap();
        assert!(!p.is_playing(), "the one-measure bridge must complete");
        assert!(
            p.trace()
                .iter()
                .all(|event| !matches!(event.kind, TraceKind::NoteOff { note: 0, .. }))
        );
        assert!(p.trace().iter().any(|event| event.frame.0 > bridge_frame
            && matches!(event.kind, TraceKind::NoteOff { note: 60, .. })));
    }
}
