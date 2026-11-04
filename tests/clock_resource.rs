//! Builder resource limits for exact tempo histories.
//! Tempo RIFF inputs are authored in memory; no game assets are used.
use dmusic::{Frames, Loader, MemoryResolver, Performance, PlaybackError, Timing};
fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + data.len() + (data.len() & 1));
    out.extend_from_slice(id);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if data.len() & 1 != 0 {
        out.push(0);
    }
    out
}
fn container(id: &[u8; 4], form: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
    let mut data = form.to_vec();
    for child in children {
        data.extend_from_slice(child);
    }
    chunk(id, &data)
}
fn player(
    tempos: &[(i32, f64)],
    length: u32,
    play_start: u32,
    rate: u32,
    bits: usize,
) -> Performance {
    let mut head = Vec::new();
    for value in [0, length, play_start, 0, 0, 0] {
        head.extend_from_slice(&value.to_le_bytes());
    }
    let mut track = 16u32.to_le_bytes().to_vec();
    for &(tick, tempo) in tempos {
        track.extend_from_slice(&tick.to_le_bytes());
        track.extend_from_slice(&0u32.to_le_bytes());
        track.extend_from_slice(&tempo.to_le_bytes());
    }
    let bytes = container(
        b"RIFF",
        b"DMSG",
        &[
            chunk(b"segh", &head),
            container(
                b"LIST",
                b"trkl",
                &[container(b"RIFF", b"DMTK", &[chunk(b"tetr", &track)])],
            ),
        ],
    );
    let mut resolver = MemoryResolver::new();
    resolver.insert("clock.sgt", bytes);
    let mut loader = Loader::new();
    loader.add_resolver(resolver);
    let segment = loader.load_segment("clock.sgt").unwrap();
    let mut p = Performance::builder()
        .sample_rate(rate)
        .max_clock_bits(bits)
        .trace_capacity(128)
        .build()
        .unwrap();
    p.play(segment, Timing::Instant).unwrap();
    p.advance_frames(Frames(0)).unwrap(); // Initial due-event dispatch.
    p
}

#[test]
fn exact_clock_resource_builder_bounds_are_explicit() {
    for bits in [128, 192, 4096, 65536] {
        let p = Performance::builder().max_clock_bits(bits).build().unwrap();
        assert_eq!(p.position(), Frames(0));
        assert_eq!(p.musical_position().0, 0);
    }
    for bits in [0, 64, 127, 129, 65537, 65600, usize::MAX] {
        assert!(matches!(
            Performance::builder().max_clock_bits(bits).build(),
            Err(PlaybackError::InvalidConfiguration(_))
        ));
    }
}
#[test]
fn loaded_tempo_history_capacity_failure_is_fatal_with_prefix_retained() {
    let tempos = [
        f64::from_bits(0x3ff0000000000001),
        f64::from_bits(0x3ff0000000000003),
        f64::from_bits(0x3ff0000000000005),
    ];
    let input = [
        (0, tempos[0]),
        (16, tempos[1]),
        (32, tempos[2]),
        (48, tempos[0]),
    ];
    let mut p = player(&input, 100000, 0, 8192, 128);
    p.advance_frames(Frames(30719)).unwrap();
    assert_eq!(p.beats_per_minute().to_bits(), tempos[2].to_bits());
    assert!(matches!(
        p.advance_frames(Frames(1)),
        Err(PlaybackError::CapacityExceeded("exact clock state"))
    ));
    assert_eq!(p.position(), Frames(30720));
    assert_eq!(p.beats_per_minute().to_bits(), tempos[2].to_bits());
    assert!(matches!(
        p.advance_frames(Frames(0)),
        Err(PlaybackError::Faulted)
    ));
    let mut sufficient = player(&input, 100000, 0, 8192, 192);
    sufficient.advance_frames(Frames(30720)).unwrap();
    assert_eq!(sufficient.position(), Frames(30720));
    assert_eq!(sufficient.musical_position().0, 48);
    assert_eq!(sufficient.beats_per_minute().to_bits(), tempos[0].to_bits());
}
