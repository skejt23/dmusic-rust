use dmusic::{Channels, Loader, MemoryResolver, Performance, Timing};

fn segment() -> dmusic::Segment {
    let mut resolver = MemoryResolver::new();
    for (name, bytes) in [
        (
            "original.sgt",
            include_bytes!("../fixtures/synthetic/original.sgt").as_slice(),
        ),
        (
            "original.sty",
            include_bytes!("../fixtures/synthetic/original.sty").as_slice(),
        ),
        (
            "original.dls",
            include_bytes!("../fixtures/synthetic/original.dls").as_slice(),
        ),
    ] {
        resolver.insert(name, bytes.to_vec());
    }
    let mut loader = Loader::new();
    loader.add_resolver(resolver);
    loader.load_segment("original.sgt").unwrap()
}

#[test]
fn public_path_produces_finite_audio_and_stops_with_release() {
    let mut performance = Performance::builder()
        .channels(Channels::Stereo)
        .sample_rate(48000)
        .seed(0)
        .build()
        .unwrap();
    performance.play(segment(), Timing::Instant).unwrap();
    let mut output = vec![77.; 48000];
    performance.render(&mut output).unwrap();
    assert!(output.iter().all(|v| v.is_finite()));
    assert!(output.iter().any(|v| v.abs() > 0.01));
    performance.stop(Timing::Instant).unwrap();
    performance.render(&mut output).unwrap();
    assert!(output[24000..].iter().all(|v| *v == 0.));
}

#[test]
fn silence_and_i16_render_fill_caller_buffers() {
    let mut performance = Performance::builder()
        .channels(Channels::Mono)
        .build()
        .unwrap();
    let mut silence = [1.; 127];
    performance.render(&mut silence).unwrap();
    assert_eq!(silence, [0.; 127]);
    let mut silence_i16 = [127; 127];
    performance.render_i16(&mut silence_i16).unwrap();
    assert_eq!(silence_i16, [0; 127]);
    performance.play(segment(), Timing::Instant).unwrap();
    let mut output = vec![0i16; 44100];
    performance.render_i16(&mut output).unwrap();
    assert!(output.iter().any(|v| *v != 0));
}

#[test]
fn public_master_volume_updates_sounding_notes_and_unmutes_without_restarting() {
    let segment = segment();
    let mut reference = Performance::builder()
        .sample_rate(48000)
        .channels(Channels::Stereo)
        .seed(42)
        .build()
        .unwrap();
    let mut candidate = Performance::builder()
        .sample_rate(48000)
        .channels(Channels::Stereo)
        .seed(42)
        .build()
        .unwrap();
    reference.play(segment.clone(), Timing::Instant).unwrap();
    candidate.play(segment, Timing::Instant).unwrap();
    let mut expected = [0.; 1000];
    let mut output = [0.; 1000];
    reference.render(&mut expected).unwrap();
    candidate.render(&mut output).unwrap();
    assert_eq!(expected, output);
    candidate.set_volume(0.25).unwrap();
    reference.render(&mut expected).unwrap();
    candidate.render(&mut output).unwrap();
    for (reference, value) in expected.iter().zip(output) {
        assert!((reference * 0.25 - value).abs() < 2e-7);
    }
    candidate.set_volume(0.).unwrap();
    reference.render(&mut expected).unwrap();
    candidate.render(&mut output).unwrap();
    assert!(output.iter().all(|v| *v == 0.));
    candidate.set_volume(1.).unwrap();
    reference.render(&mut expected).unwrap();
    candidate.render(&mut output).unwrap();
    for (reference, value) in expected.iter().zip(output) {
        assert!((reference - value).abs() < 2e-7);
    }
}

#[test]
fn public_gain_bounds_reject_nonfinite_or_extreme_values_and_high_gain_replacements_stay_finite() {
    let segment = segment();
    let mut performance = Performance::builder()
        .sample_rate(48000)
        .channels(Channels::Mono)
        .build()
        .unwrap();
    for value in [
        f32::MAX,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        -0.01,
        16.01,
    ] {
        assert!(matches!(
            performance.set_volume(value),
            Err(dmusic::PlaybackError::InvalidConfiguration(_))
        ));
    }
    performance.set_volume(16.).unwrap();
    for _ in 0..32 {
        performance.play(segment.clone(), Timing::Instant).unwrap();
        let mut output = [0.; 1];
        performance.render(&mut output).unwrap();
        assert!(output[0].is_finite());
    }
}
