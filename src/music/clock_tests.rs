use super::*;
use exact_limb::{Arena, Term};

fn small_anchor(clock: &Clock) -> (i128, u128, u128) {
    let base = clock.base();
    (
        clock.epochs[clock.active].whole_frame,
        clock.arena.small(base).unwrap(),
        clock.arena.small(base + 1).unwrap(),
    )
}
fn identity(clock: &Clock) -> (u64, u64, i128, u64, u128, u128, Vec<u64>, Vec<u64>) {
    let e = clock.epochs[clock.active];
    (
        clock.frame,
        e.tick,
        e.whole_frame,
        e.tempo_bits,
        e.p,
        e.q,
        clock.arena.digits(clock.base()),
        clock.arena.digits(clock.base() + 1),
    )
}
fn adversarial() -> [f64; 3] {
    [
        f64::from_bits(0x3ff0000000000001),
        f64::from_bits(0x3ff0000000000003),
        f64::from_bits(0x3ff0000000000005),
    ]
}

#[test]
fn primitive_arithmetic_matches_independent_small_integer_operations() {
    let mut a = Arena::new(128);
    let values = [
        0u128,
        1,
        2,
        17,
        (1u128 << 63) - 1,
        1u128 << 64,
        (1u128 << 95) + 3,
        u128::MAX / 2,
    ];
    for x in values {
        for y in values {
            a.put(0, x);
            a.put(1, y);
            if let Some(sum) = x.checked_add(y) {
                a.add(2, 0, 1).unwrap();
                assert_eq!(a.small(2), Some(sum));
            }
            if x >= y {
                a.subtract(2, 0, 1).unwrap();
                assert_eq!(a.small(2), Some(x - y));
            }
            if let Some(product) = x.checked_mul(y) {
                a.multiply_u128(2, 0, y).unwrap();
                assert_eq!(a.small(2), Some(product));
            }
            if y != 0 && y <= (1u128 << 96) {
                assert_eq!(a.remainder_small(0, y).unwrap(), x % y);
                if x % y == 0 {
                    a.divide_small_exact(2, 0, y).unwrap();
                    assert_eq!(a.small(2), Some(x / y));
                }
            }
            if let Some(expected_quotient) = x.checked_div(y) {
                let q = a.divide_remainder_u128(0, 1, 3).unwrap();
                assert_eq!(q, expected_quotient);
                assert_eq!(a.small(3), Some(x % y));
            }
        }
    }
}
#[test]
fn primitive_multiword_carries_and_long_division() {
    let mut a = Arena::new(128);
    a.put(0, u128::MAX);
    a.multiply_u64(1, 0, u64::MAX).unwrap();
    assert_eq!(a.digits(1), vec![1, u64::MAX, u64::MAX - 1]);
    a.multiply_u128(2, 0, u128::MAX).unwrap();
    assert_eq!(a.digits(2), vec![1, 0, u64::MAX - 1, u64::MAX]);
    assert_eq!(a.divide_remainder_u128(2, 0, 3).unwrap(), u128::MAX);
    assert!(a.is_zero(3));
    a.put(4, 1);
    a.multiply_u128(5, 4, 1u128 << 127).unwrap();
    a.multiply_u64(5, 5, 2).unwrap();
    assert!(matches!(
        a.divide_remainder_u128(5, 4, 6),
        Err(PlaybackError::TimeOverflow)
    ));
    a.put(7, u128::MAX);
    a.divide_small_exact(7, 7, u128::from(u64::MAX)).unwrap();
    assert_eq!(a.small(7), Some((1u128 << 64) + 1));
}
#[test]
fn primitive_streamed_comparison_preserves_high_digits_and_cancellation() {
    let mut a = Arena::new(128);
    a.put(0, u128::MAX);
    a.put(1, 1);
    a.put(2, (1u128 << 64) + 1);
    let term = |register, factor, shift, negative| Term {
        register,
        factor,
        shift,
        negative,
    };
    let cancelled = [term(0, u64::MAX, 0, false), term(0, u64::MAX, 0, true)];
    assert_eq!(a.compare_terms(&cancelled), Ordering::Equal);
    assert_eq!(
        a.compare_terms(&[cancelled[0], cancelled[1], term(1, 1, 0, false)]),
        Ordering::Greater
    );
    assert_eq!(
        a.compare_terms(&[cancelled[0], cancelled[1], term(1, 1, 0, true)]),
        Ordering::Less
    );
    assert_eq!(
        a.compare_terms(&[
            term(1, 1, 1, false),
            term(1, 1, 0, false),
            term(2, 1, 0, true)
        ]),
        Ordering::Equal
    );
    for x in [0u64, 1, 17, 1000000, u32::MAX as u64] {
        for y in [0u64, 1, 11, 1000001, u32::MAX as u64] {
            a.put(3, u128::from(x));
            a.put(4, u128::from(y));
            let expected = (i128::from(x) * 97 - i128::from(y) * 101 + 1).cmp(&0);
            assert_eq!(
                a.compare_terms(&[
                    term(3, 97, 0, false),
                    term(4, 101, 0, true),
                    term(1, 1, 0, false)
                ]),
                expected
            );
        }
    }
}
#[test]
fn meter_and_beat_boundaries_match_reference() {
    let mut sig = TimeSignature {
        beat: 0,
        ..TimeSignature::default()
    };
    assert_eq!(beat_length(sig), 12);
    sig = TimeSignature::default();
    let mut c = Clock::new(48000);
    assert_eq!(c.boundary(0, sig, Timing::Beat).unwrap(), 0);
    c.frame = 28800;
    assert_eq!(c.boundary(0, sig, Timing::Beat).unwrap(), 1536);
}
#[test]
fn fractional_tempo_anchor_matches_reference() {
    let mut c = Clock::new(44100);
    c.set_rate(0, 123., TimeSignature::default()).unwrap();
    let onset = c.frame_at(1).unwrap();
    assert_eq!(onset, 29);
    c.frame = onset;
    c.set_rate(1, 177., TimeSignature::default()).unwrap();
    // Exact rationals: r123 = 18375/656, r177 = 18375/944; sum is about 47.476 frames.
    assert_eq!(c.frame_at(2).unwrap(), 48);
}
#[test]
fn reciprocal_boundary_failures_and_multiply_control_are_exact() {
    for (tempo, frame, expected) in [
        (1722.65625, 96000, 44100),
        (0.03, 375000, 2),
        (0.3, 37500, 2),
    ] {
        let mut c = Clock::new(48000);
        c.set_rate(0, tempo, TimeSignature::default()).unwrap();
        c.frame = frame;
        assert_eq!(c.whole_tick(), expected, "tempo={tempo},frame={frame}");
    }
    let mut c = Clock::new(48000);
    c.set_rate(0, 0.03, TimeSignature::default()).unwrap();
    assert_eq!(c.frame_at(3).unwrap(), 375001); // True rational tick 3 is after 375000.
    for (frame, tick) in [(374999, 2), (375000, 2), (375001, 3)] {
        c.frame = frame;
        assert_eq!(c.whole_tick(), tick);
    }
}
#[test]
fn fractional_history_is_retained_as_exact_rational_state() {
    let mut c = Clock::new(48000);
    c.set_rate(0, 123., TimeSignature::default()).unwrap();
    c.frame = c.frame_at(17).unwrap();
    assert_eq!(c.frame, 519);
    c.set_rate(17, 177., TimeSignature::default()).unwrap();
    assert_eq!(small_anchor(&c), (518, 12, 41)); // 21250/41.
    for (frame, tick) in [(1026, 40), (1027, 41), (1028, 41)] {
        c.frame = frame;
        assert_eq!(c.whole_tick(), tick);
    }
    c.frame = c.frame_at(43).unwrap();
    c.set_rate(43, 125., TimeSignature::default()).unwrap();
    assert_eq!(small_anchor(&c), (1069, 339, 2419)); // 2586250/2419.
    c.frame = 2000;
    assert_eq!(c.whole_tick(), 74);
}
#[test]
fn integer_anchor_now_retains_both_odd_large_ticks_and_forward_differences() {
    for tick in [(1u64 << 53) + 1, (1u64 << 53) + 3, u64::MAX] {
        let mut c = Clock::new(8000);
        c.frame = 17;
        c.anchor_now(tick);
        c.set_rate(tick, 625., TimeSignature::default()).unwrap();
        assert_eq!(small_anchor(&c), (17, 0, 1));
        assert_eq!(c.whole_tick(), tick);
        assert_eq!(c.frame_at(tick).unwrap(), 17);
        if tick != u64::MAX {
            assert_eq!(c.frame_at(tick + 1).unwrap(), 18);
        }
    }
}
#[test]
fn signed_history_and_two_word_whole_parts_are_exact() {
    let mut c = Clock::new(48000);
    c.set_rate(0, 1000., TimeSignature::default()).unwrap();
    c.set_rate(u64::MAX, 0.125, TimeSignature::default())
        .unwrap();
    c.set_rate(0, 125., TimeSignature::default()).unwrap();
    let magnitude = 119985u128 * u128::from(u64::MAX);
    assert_eq!(
        small_anchor(&c),
        (-i128::try_from(magnitude.div_ceil(4)).unwrap(), 1, 4)
    );
    c.frame = 0;
    assert_eq!(c.frame_at(0).unwrap(), 0);
    assert_eq!(c.whole_tick(), u64::MAX);
    assert!(matches!(
        c.boundary(0, TimeSignature::default(), Timing::Measure),
        Err(PlaybackError::TimeOverflow)
    ));
}
#[test]
fn reduced_history_capacity_is_atomic_and_not_an_event_counter() {
    let t = adversarial();
    let sig = TimeSignature::default();
    let mut small = Clock::with_capacity(8192, 128).unwrap();
    small.set_rate(0, t[0], sig).unwrap();
    small.set_rate(16, t[1], sig).unwrap();
    assert_eq!(
        small.arena.digits(small.base() + 1),
        vec![0x0010000000000001]
    );
    small.set_rate(32, t[2], sig).unwrap();
    assert_eq!(
        small.arena.digits(small.base() + 1),
        vec![0x0040000000000003, 0x0000010000000000]
    );
    let before = identity(&small);
    assert!(matches!(
        small.set_rate(48, t[0], sig),
        Err(PlaybackError::CapacityExceeded("exact clock state"))
    ));
    assert_eq!(identity(&small), before);
    let mut large = Clock::with_capacity(8192, 192).unwrap();
    for (tick, tempo) in [(0, t[0]), (16, t[1]), (32, t[2]), (48, t[0])] {
        large.set_rate(tick, tempo, sig).unwrap();
    }
    assert_eq!(
        large.arena.digits(large.base() + 1),
        vec![0x017000000000000f, 0x0000090000000000, 0x0000000010000000]
    );
    for index in 4..100 {
        large
            .set_rate(index * 16, t[index as usize % 3], sig)
            .unwrap();
        assert!(large.arena.bits(large.base() + 1) <= 157);
    }
    large.frame = 37;
    large.anchor_now((1u64 << 53) + 1);
    assert_eq!(small_anchor(&large), (37, 0, 1));
}
#[test]
fn reduction_precedes_capacity_and_zero_elapsed_tempo_adds_no_factor() {
    // Cancellation: 1/6 + 1/10 = 4/15, not denominator 30.
    // A four-bit capacity check applied AFTER this rational reduction accepts 15.
    let numerator = 5_u128 + 3;
    let denominator = 30u128;
    let common = gcd(numerator, denominator);
    assert_eq!((numerator / common, denominator / common), (4, 15));
    let t = adversarial();
    let sig = TimeSignature::default();
    let mut c = Clock::with_capacity(8192, 128).unwrap();
    c.set_rate(0, t[0], sig).unwrap();
    c.set_rate(16, t[1], sig).unwrap();
    c.set_rate(32, t[2], sig).unwrap();
    let denominator_before = c.arena.digits(c.base() + 1);
    c.set_rate(32, f64::from_bits(0x3ff0000000000007), sig)
        .unwrap();
    assert_eq!(c.arena.digits(c.base() + 1), denominator_before);
    let mut cancelling = Clock::with_capacity(48000, 128).unwrap();
    cancelling.set_rate(0, 7500., sig).unwrap(); // Slope 1/2.
    cancelling.set_rate(1, 3750., sig).unwrap(); // Anchor 1/2, new slope 1.
    cancelling.set_rate(0, 1875., sig).unwrap(); // Anchor -1/2, new slope 2.
    assert_eq!(small_anchor(&cancelling), (-1, 1, 2));
}
#[test]
fn same_tempo_zero_queries_and_clone_preserve_state() {
    let mut c = Clock::new(48000);
    c.set_rate(0, 123., TimeSignature::default()).unwrap();
    c.frame = 1250;
    let before = identity(&c);
    c.set_rate(17, 123., TimeSignature::default()).unwrap();
    assert_eq!(identity(&c), before);
    let mut copy = c.clone();
    assert_eq!(identity(&copy), before);
    for _ in 0..4 {
        assert_eq!(c.whole_tick(), 41);
        assert_eq!(c.frame_at(41).unwrap(), 1250);
    }
    assert_eq!(identity(&c), before);
    copy.anchor_now(7);
    assert_eq!(identity(&c), before);
    assert_ne!(identity(&copy), before);
}
#[test]
fn errors_and_exact_range_edges_preserve_active_state() {
    let mut c = Clock::new(48000);
    let before = identity(&c);
    for tempo in [f64::NAN, f64::INFINITY, 0., -1., 1e-7, 1e7] {
        assert!(c.set_rate(123, tempo, TimeSignature::default()).is_err());
        assert_eq!(identity(&c), before);
    }
    let bad = TimeSignature {
        grids_per_beat: 0,
        ..TimeSignature::default()
    };
    assert!(c.set_rate(123, 125., bad).is_err());
    assert_eq!(identity(&c), before);
    assert!(Clock::with_capacity(7999, 128).is_err());
    assert!(Clock::with_capacity(48000, 127).is_err());
    assert!(Clock::with_capacity(48000, 129).is_err());
    assert!(Clock::with_capacity(48000, 65600).is_err());
    c.frame = u64::MAX;
    c.anchor_now(0);
    c.set_rate(0, 3750., TimeSignature::default()).unwrap(); // One frame per tick.
    assert_eq!(c.frame_at(0).unwrap(), u64::MAX);
    assert!(matches!(c.frame_at(1), Err(PlaybackError::TimeOverflow)));
}
#[test]
fn strict_origin_and_noninitial_boundaries_use_exact_fractional_progress() {
    let sig = TimeSignature::default();
    let mut c = Clock::new(48000);
    c.set_rate(0, 1e-6, sig).unwrap();
    assert_eq!(c.boundary(0, sig, Timing::Grid).unwrap(), 0);
    c.frame = 1;
    assert_eq!(c.whole_tick(), 0);
    assert_eq!(c.boundary(0, sig, Timing::Grid).unwrap(), 192);
    let k = (1u64 << 53) + 1;
    c.frame = 17;
    c.anchor_now(k);
    c.set_rate(k, 3750., sig).unwrap();
    assert_eq!(c.boundary(k, sig, Timing::Beat).unwrap(), k);
    c.frame = 17 + 192;
    assert_eq!(c.boundary(k, sig, Timing::Grid).unwrap(), k + 384);
}
#[test]
fn public_frame_horizon_remains_an_external_performance_contract() {
    // Checks the exact numeric endpoint on the private clock without huge rendering.
    let mut c = Clock::new(8000);
    c.set_rate(0, 1e6, TimeSignature::default()).unwrap();
    c.frame = 1u64 << 53;
    assert_eq!(c.whole_tick(), 14411518807585587200);
    assert_eq!(c.frame_at(14411518807585587200).unwrap(), 1u64 << 53);
}
#[test]
fn requested_arena_capacity_is_reported_without_hiding_fixed_metadata() {
    for bits in [128, 192, 4096, 65536] {
        let c = Clock::with_capacity(48000, bits).unwrap();
        let requested = 16 * 8 * (bits / 64 + 4);
        assert!(c.arena.backing_bytes() >= requested);
        println!(
            "CLOCK_STORAGE bits={bits} arena_bytes={} owner_bytes={}",
            c.arena.backing_bytes(),
            std::mem::size_of::<Clock>()
        );
    }
}

#[test]
fn checked_integer_and_long_limb_paths_use_one_rational_contract() {
    let mut small = Clock::new(48000);
    small.set_rate(0, 123., TimeSignature::default()).unwrap();
    small.set_rate(17, 177., TimeSignature::default()).unwrap();
    assert!(small.small_forward(41).is_some());
    small.frame = 1027;
    assert_eq!(small.small_whole_state(), Some((41, true)));
    // Exact anchor: 16P/M1 + 16P/M2 + 16P/M3, P = 5*2^59.
    // Every Mi exceeds 2^52, so F48 < 30720 by less than 1 frame.
    // Likewise F47 is between 30079 and 30080, F49 between 31359 and 31360.
    let mut long = Clock::with_capacity(8192, 192).unwrap();
    let tempos = adversarial();
    for (tick, tempo) in [
        (0, tempos[0]),
        (16, tempos[1]),
        (32, tempos[2]),
        (48, tempos[0]),
    ] {
        long.set_rate(tick, tempo, TimeSignature::default())
            .unwrap();
    }
    assert!(long.small_forward(48).is_none());
    for (tick, frame) in [(47, 30080), (48, 30720), (49, 31360)] {
        assert_eq!(long.frame_at(tick).unwrap(), frame);
    }
    for (frame, tick) in [(30719, 47), (30720, 48), (30721, 48)] {
        long.frame = frame;
        assert!(long.small_whole_state().is_none());
        assert_eq!(long.whole_tick(), tick);
    }
}

#[test]
fn independently_derived_over_capacity_intermediate_reduces_before_admission() {
    // Values derived independently with exact rational arithmetic.
    let tempos = [
        4607182420041531401u64,
        4607182418800017415,
        4607182420309966859,
    ]
    .map(f64::from_bits);
    let sig = TimeSignature::default();
    let mut c = Clock::with_capacity(8192, 128).unwrap();
    for (tick, tempo) in [(0, tempos[0]), (16, tempos[1]), (32, tempos[2])] {
        c.set_rate(tick, tempo, sig).unwrap();
    }
    assert_eq!(
        c.arena.small(c.base() + 1),
        Some(20282415194933658199209912827967)
    );
    // Staged denominator 680565144560735322826871665020987507381 is 130 bits,
    // beyond the configured 128. Shared cancellation 134217729 leaves 103 bits.
    c.set_rate(84365442, 100., sig).unwrap();
    assert_eq!(
        small_anchor(&c),
        (
            53993864777,
            760869337259829532214660932707,
            5070605423227920380226904785589
        )
    );
    assert_eq!(c.frame_at(84365442).unwrap(), 53993864778);
}
#[test]
fn private_whole_part_overflow_is_atomic_and_checked_fast_path_falls_back() {
    // Injects a private arithmetic edge case, not one reachable through the public API.
    let mut c = Clock::new(48000);
    c.epochs[c.active].whole_frame = i128::MAX;
    let before = identity(&c);
    assert!(c.small_forward(0).is_none());
    assert!(matches!(c.frame_at(0), Err(PlaybackError::TimeOverflow)));
    assert!(matches!(
        c.set_rate(1, 125., TimeSignature::default()),
        Err(PlaybackError::TimeOverflow)
    ));
    assert_eq!(identity(&c), before);
    c.epochs[c.active].whole_frame = i128::MIN;
    assert!(c.small_whole_state().is_none());
    assert_eq!(c.whole_tick(), u64::MAX);
    assert_eq!(c.frame_at(u64::MAX).unwrap(), 0);
}
