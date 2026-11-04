//! Private Performance clock and preflight tests.
use super::*;
#[test]
fn frame_horizon_allows_endpoint_then_faults_without_clock_mutation() {
    // Synthetic private setup avoids rendering 2^53 frames. No backend is attached;
    // this tests the clock/preflight behavior, not backend call counts.
    let mut p = Performance::builder()
        .sample_rate(48000)
        .build_inner(None)
        .unwrap();
    p.clock.frame = (1u64 << 53) - 1;
    p.clock.anchor_now(0);
    p.advance_frames(Frames(1)).unwrap();
    assert_eq!(p.position(), Frames(1u64 << 53));
    let before = (
        p.position(),
        p.musical_position(),
        p.clock.frame_at(768).unwrap(),
    );
    assert!(matches!(
        p.advance_frames(Frames(1)),
        Err(PlaybackError::TimeOverflow)
    ));
    assert_eq!(
        (
            p.position(),
            p.musical_position(),
            p.clock.frame_at(768).unwrap()
        ),
        before
    );
    assert!(p.faulted);
    assert!(matches!(
        p.advance_frames(Frames(0)),
        Err(PlaybackError::Faulted)
    ));
}
#[test]
fn clock_capacity_failure_keeps_exact_bank_but_not_render_transaction() {
    let tempos = [
        f64::from_bits(0x3ff0000000000001),
        f64::from_bits(0x3ff0000000000003),
        f64::from_bits(0x3ff0000000000005),
    ];
    let mut p = Performance::builder()
        .sample_rate(8192)
        .max_clock_bits(128)
        .build_inner(None)
        .unwrap();
    for (tick, tempo) in [
        (0, tempos[0]),
        (16, tempos[1]),
        (32, tempos[2]),
        (48, tempos[0]),
    ] {
        p.add_control(
            tick,
            Event::Source(PreparedEventKind::Tempo(tempo)),
            Conflict::Append,
        )
        .unwrap();
    }
    p.advance_frames(Frames(0)).unwrap();
    p.advance_frames(Frames(30719)).unwrap();
    assert_eq!(p.control.iter().count(), 1);
    let mut expected = p.clock.clone();
    expected.frame = 30720;
    assert!(matches!(
        p.advance_frames(Frames(1)),
        Err(PlaybackError::CapacityExceeded("exact clock state"))
    ));
    assert_eq!(p.position(), Frames(30720)); // Prefix advancement is not rolled back.
    assert_eq!(p.control.iter().count(), 0); // Failed source entry was already popped.
    assert_eq!(p.beats_per_minute().to_bits(), tempos[2].to_bits());
    assert_eq!(p.musical_position(), Ticks(expected.whole_tick()));
    for tick in [0, 16, 32, 48, 64, 1000] {
        assert_eq!(p.clock.frame_at(tick), expected.frame_at(tick));
    }
    assert!(p.faulted);
    assert!(matches!(
        p.advance_frames(Frames(0)),
        Err(PlaybackError::Faulted)
    ));
}
