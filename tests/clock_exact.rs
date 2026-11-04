//! Public exact-clock regressions with independently derived rational expectations.
//! RIFF inputs are authored in memory; no game assets or asset lookup.
use dmusic::{Frames, Loader, MemoryResolver, Performance, Timing};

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
fn player(tempos: &[(i32, f64)], length: u32, play_start: u32, rate: u32) -> Performance {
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
        .trace_capacity(128)
        .build()
        .unwrap();
    p.play(segment, Timing::Instant).unwrap();
    p.advance_frames(Frames(0)).unwrap(); // Initial due-event dispatch.
    p
}
fn advance_to(p: &mut Performance, frame: u64, caller: u64) {
    while p.position().0 < frame {
        let count = caller.min(frame - p.position().0);
        p.advance_frames(Frames(count)).unwrap();
    }
    assert_eq!(p.position().0, frame);
}
fn empty_calls(p: &mut Performance) {
    let before = (p.position(), p.musical_position(), p.trace().to_vec());
    p.advance_frames(Frames(0)).unwrap();
    p.render(&mut []).unwrap();
    p.render_i16(&mut []).unwrap();
    assert_eq!(
        (p.position(), p.musical_position(), p.trace().to_vec()),
        before
    );
}

#[test]
fn exact_integer_tick_is_not_undercounted() {
    // tempo = 55125/32; ticks/frame = 147/320; 96000 frames are EXACTLY 44100 ticks.
    for caller in [1, 17, 256, 96000] {
        let mut p = player(&[(0, 1722.65625)], 100000, 0, 48000);
        assert_eq!(p.beats_per_minute().to_bits(), 0x409aeaa000000000);
        for (frame, tick) in [(95999, 44099), (96000, 44100), (96001, 44100)] {
            advance_to(&mut p, frame, caller);
            assert_eq!(
                p.musical_position().0,
                tick,
                "frame={frame},caller={caller}"
            );
            empty_calls(&mut p);
        }
    }
}
#[test]
fn noninteger_tick_below_boundary_is_not_overcounted() {
    // Stored 0.03 = 1080863910568919/2^55; 375000 frames yield 3 - 2^-53 ticks.
    for caller in [17, 256, 375000] {
        let mut p = player(&[(0, 0.03)], 100000, 0, 48000);
        assert_eq!(p.beats_per_minute().to_bits(), 0x3f9eb851eb851eb8);
        for (frame, tick) in [(374999, 2), (375000, 2), (375001, 3)] {
            advance_to(&mut p, frame, caller);
            assert_eq!(
                p.musical_position().0,
                tick,
                "frame={frame},caller={caller}"
            );
            empty_calls(&mut p);
        }
    }
}
#[test]
fn direct_floating_multiply_is_not_an_exact_floor_oracle() {
    // Stored 0.3 = 5404319552844595/2^54; 37500 frames also yield 3 - 2^-53 ticks.
    // The reciprocal path handles this; a plain floating multiply overcounts.
    let mut p = player(&[(0, 0.3)], 100000, 0, 48000);
    advance_to(&mut p, 37500, 256);
    assert_eq!(p.musical_position().0, 2);
    empty_calls(&mut p);
}
#[test]
fn existing_one_frame_per_tick_profile_remains_exact() {
    let mut p = player(&[(0, 1722.65625)], 100000, 0, 22050);
    advance_to(&mut p, 44100, 256);
    assert_eq!(p.musical_position().0, 44100);
    empty_calls(&mut p);
}
#[test]
fn fractional_tempo_anchor_is_not_reset_to_dispatch_frame() {
    // At tick 17, the ideal anchor frame is 21250/41, dispatched at 519.
    // Next tempo 177 gives T(F) = 59F/1250 - 306/41.
    // T(1027) = 41 + 563/51250; reanchoring to frame 519 would yield 40 whole ticks.
    for caller in [1, 17, 256, 1028] {
        let mut p = player(&[(0, 123.), (17, 177.)], 100000, 0, 48000);
        for (frame, tick) in [(1026, 40), (1027, 41), (1028, 41)] {
            advance_to(&mut p, frame, caller);
            assert_eq!(p.musical_position().0, tick);
            empty_calls(&mut p);
        }
    }
}
#[test]
fn integral_tempo_anchor_continues_exactly() {
    // Tick 100/frame 375 at 1000 BPM; then at 500 BPM, frame 750 is exactly tick 150.
    let mut p = player(&[(0, 1000.), (100, 500.)], 100000, 0, 48000);
    for (frame, tick) in [(749, 149), (750, 150), (751, 150)] {
        advance_to(&mut p, frame, 17);
        assert_eq!(p.musical_position().0, tick);
    }
}
#[test]
fn same_tempo_event_preserves_the_epoch() {
    let mut single = player(&[(0, 123.)], 100000, 0, 48000);
    let mut repeated = player(&[(0, 123.), (17, 123.)], 100000, 0, 48000);
    advance_to(&mut single, 1250, 256);
    advance_to(&mut repeated, 1250, 17);
    assert_eq!(single.musical_position().0, 41);
    assert_eq!(repeated.musical_position().0, 41);
}
#[test]
fn clipped_prefix_tempo_does_not_add_preroll_ticks() {
    let mut p = player(&[(0, 123.), (17, 177.)], 100000, 17, 48000);
    assert_eq!(p.beats_per_minute(), 177.);
    advance_to(&mut p, 1250, 256);
    assert_eq!(p.musical_position().0, 59);
}
#[test]
fn natural_end_does_not_stop_elapsed_clock() {
    let mut p = player(&[(0, 1000.)], 100, 0, 48000);
    advance_to(&mut p, 750, 256);
    assert!(!p.is_playing());
    assert_eq!(p.musical_position().0, 200);
    empty_calls(&mut p);
}
