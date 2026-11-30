use super::*;
use crate::{
    formats::{BandFile, DlsFile},
    loader::{PreparedDls, PreparedInstrument},
};

fn band() -> Arc<PreparedBand> {
    band_from_bytes(
        include_bytes!("../../fixtures/synthetic/original.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    )
}
fn band_from_bytes(dls: &[u8], band: &[u8]) -> Arc<PreparedBand> {
    let file = DlsFile::parse(dls).unwrap();
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = Arc::new(PreparedPreset::from_dls(&file, &samples, 0).unwrap());
    let collection = Arc::new(PreparedDls { file, samples });
    let file = BandFile::parse(band).unwrap();
    Arc::new(PreparedBand {
        instruments: vec![PreparedInstrument {
            assignment: file.instruments[0].clone(),
            collection,
            selection: PresetSelection::Exact(preset),
        }],
        file,
    })
}

fn synth(max_voices: usize) -> Synth {
    let mut synth = Synth::new(48000, max_voices, 16).unwrap();
    synth.band(&band()).unwrap();
    synth
}

#[test]
fn prepared_parameters_keep_reference_defaults_and_first_wave_loop() {
    let band = band();
    let preset = band.instruments[0].selection.candidate().unwrap();
    let region = &preset.regions[0];
    assert!(preset.diagnostics.is_empty());
    assert_eq!(region.root, 60);
    assert_eq!(region.keytrack, 100);
    assert_eq!(region.sample_rate, 22050);
    assert_eq!(region.loop_start, 0);
    assert_eq!(region.loop_end, 255);
    assert_eq!(region.samples.len(), 256);
    assert_eq!(region.amp.sustain, 1.);
    assert_eq!(region.amp.attack, 0.);
    assert_eq!(region.amp.release, 0.);
    assert_eq!(region.filter_cutoff, 13500);
    assert_eq!(region.filter_q, 0);
}

#[test]
fn articulated_region_overrides_instrument_and_matches_c_generator_parameters() {
    let file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/articulated.dls")).unwrap();
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(file.instruments[0].articulators.len(), 1);
    assert_eq!(
        file.instruments[0].regions[0].articulators[0]
            .connections
            .len(),
        15
    );
    let preset = PreparedPreset::from_dls(&file, &samples, 0).unwrap();
    let r = &preset.regions[0];
    assert_eq!(r.pan, 0.);
    assert_eq!(r.filter_cutoff, 9000);
    assert_eq!(r.filter_q, 100);
    assert_eq!(r.amp.attack, 0.03125);
    assert_eq!(r.amp.hold, 0.015625);
    assert_eq!(r.amp.decay, 0.0625);
    assert_eq!(r.amp.sustain, 0.0031622776);
    assert_eq!(r.amp.release, 0.03125);
    assert_eq!(r.modulation.attack, 0.03125);
    assert_eq!(r.modulation.decay, 0.03125);
    assert_eq!(r.modulation.sustain, 0.5);
    assert_eq!(r.mod_env_pitch, 100);
    assert_eq!(r.mod_lfo_delay, 0.03125);
    assert_eq!(r.mod_lfo_frequency, 1200);
    assert_eq!(r.mod_lfo_pitch, 100);
    assert_eq!(r.mod_lfo_volume, 20);
}

#[test]
fn preparation_budget_counts_region_storage_and_deduplicates_inherited_diagnostics() {
    use crate::formats::{Articulator, Connection};
    let mut file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/original.dls")).unwrap();
    let base = PreparedPreset::estimated_bytes(&file, 0).unwrap();
    let region = file.instruments[0].regions[0].clone();
    file.instruments[0].regions = vec![region; 100];
    file.instruments[0].articulators = vec![Articulator {
        level: 1,
        connections: vec![Connection {
            source: 65535,
            control: 0,
            destination: 65534,
            transform: 1,
            scale: 0,
        }],
    }];
    let estimated = PreparedPreset::estimated_bytes(&file, 0).unwrap();
    assert!(estimated > base + 100 * std::mem::size_of::<PreparedRegion>());
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = PreparedPreset::from_dls(&file, &samples, 0).unwrap();
    assert_eq!(preset.regions.len(), 100);
    assert_eq!(
        preset.diagnostics.len(),
        2,
        "inherited warnings must not multiply by region count"
    );
}

#[test]
fn articulation_work_product_and_empty_articulator_product_are_bounded_before_preparation() {
    use crate::formats::{Articulator, Connection};
    let mut file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/original.dls")).unwrap();
    let region = file.instruments[0].regions[0].clone();
    file.instruments[0].regions = vec![region; 2000];
    file.instruments[0].articulators = vec![Articulator {
        level: 1,
        connections: vec![
            Connection {
                source: 0,
                control: 0,
                destination: 4,
                transform: 0,
                scale: 0
            };
            1000
        ],
    }];
    assert!(matches!(
        PreparedPreset::estimated_bytes(&file, 0),
        Err(PlaybackError::CapacityExceeded(
            "DLS articulation preparation work"
        ))
    ));
    assert!(matches!(
        PreparedPreset::from_dls(&file, &[], 0),
        Err(PlaybackError::CapacityExceeded(
            "DLS articulation preparation work"
        ))
    ));
    file.instruments[0].articulators = vec![
        Articulator {
            level: 1,
            connections: Vec::new()
        };
        1000
    ];
    assert!(matches!(
        PreparedPreset::estimated_bytes(&file, 0),
        Err(PlaybackError::CapacityExceeded(
            "DLS articulation preparation work"
        ))
    ));
}

#[test]
fn distinct_preparation_diagnostics_are_capped_with_an_observable_summary() {
    use crate::formats::{Articulator, Connection};
    let mut file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/original.dls")).unwrap();
    file.instruments[0].articulators = vec![Articulator {
        level: 1,
        connections: (0..2000)
            .map(|source| Connection {
                source,
                control: 1,
                destination: 4000,
                transform: 0,
                scale: 0,
            })
            .collect(),
    }];
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = PreparedPreset::from_dls(&file, &samples, 0).unwrap();
    assert_eq!(preset.diagnostics.len(), 1025);
    assert!(
        preset
            .diagnostics
            .last()
            .unwrap()
            .contains("suppressed after 1024")
    );
    assert!(preset.diagnostics.iter().all(|s| s.len() < 192));
    assert!(PreparedPreset::estimated_bytes(&file, 0).unwrap() >= 1025 * 512);
}

#[test]
fn ignored_pitch_articulation_remains_finite_at_extreme_keys() {
    use crate::formats::{Articulator, Connection};
    let mut file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/original.dls")).unwrap();
    file.instruments[0].articulators = vec![Articulator {
        level: 1,
        connections: vec![Connection {
            source: 3,
            control: 0,
            destination: 3,
            transform: 0,
            scale: -4_194_304,
        }],
    }];
    let samples = file
        .waves
        .iter()
        .map(|wave| Arc::<[f32]>::from(wave.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = Arc::new(PreparedPreset::from_dls(&file, &samples, 0).unwrap());
    assert!(
        preset
            .diagnostics
            .iter()
            .any(|d| d.contains("key-number-to-pitch"))
    );
    let collection = Arc::new(PreparedDls { file, samples });
    let file = BandFile::parse(include_bytes!("../../fixtures/synthetic/original.bnd")).unwrap();
    let band = Arc::new(PreparedBand {
        instruments: vec![PreparedInstrument {
            assignment: file.instruments[0].clone(),
            collection,
            selection: PresetSelection::Exact(preset),
        }],
        file,
    });
    for integer in [false, true] {
        let mut synth = Synth::new(48000, 16, 16).unwrap();
        synth.band(&band).unwrap();
        synth.note_on(0, 0, 127).unwrap();
        let mut floats = [1.; 512];
        let mut shorts = [1; 512];
        if integer {
            synth.render_i16(&mut shorts, Channels::Stereo).unwrap();
        } else {
            synth.render(&mut floats, Channels::Stereo).unwrap();
            assert!(floats.iter().all(|sample| sample.is_finite()));
        }
    }

    let mut synth = synth(16);
    for volume in [f32::MAX, 17., f32::INFINITY, -1.] {
        assert!(synth.set_volume(volume).is_err());
    }
}

#[test]
fn nonfinite_voice_state_returns_error_without_leaking_nan_pcm() {
    // Key-number-to-pitch connections are ignored, so inject faulty private
    // state to exercise the nonfinite output guard.
    for integer in [false, true] {
        let mut synth = synth(16);
        synth.note_on(0, 60, 127).unwrap();
        synth
            .voices
            .iter_mut()
            .flatten()
            .next()
            .unwrap()
            .pitch_input = f64::INFINITY;
        let mut floats = [1.; 512];
        let mut shorts = [1; 512];
        let error = if integer {
            synth.render_i16(&mut shorts, Channels::Stereo)
        } else {
            synth.render(&mut floats, Channels::Stereo)
        }
        .unwrap_err();
        assert_eq!(error, PlaybackError::NonfiniteOutput);
        if integer {
            assert!(shorts.iter().all(|s| *s == 0));
        } else {
            assert!(floats.iter().all(|s| *s == 0.));
        }
    }
}

#[test]
fn no_voice_render_writes_entire_slice_and_release_finishes() {
    let mut synth = synth(16);
    let mut pcm = vec![99.; 2000];
    synth.render(&mut pcm, Channels::Stereo).unwrap();
    assert!(pcm.iter().all(|v| *v == 0.));
    synth.note_on(0, 60, 100).unwrap();
    synth.render(&mut pcm, Channels::Stereo).unwrap();
    assert!(pcm.iter().all(|v| v.is_finite()));
    assert!(pcm.iter().any(|v| v.abs() > 0.01));
    synth.note_off(0, 60).unwrap();
    synth.render(&mut pcm, Channels::Stereo).unwrap();
    assert!(pcm[..512].iter().any(|v| *v != 0.));
    assert!(pcm[1024..].iter().all(|v| *v == 0.));
    assert!(synth.voices.iter().all(Option::is_none));
}

#[test]
fn pan_and_volume_apply_to_active_voices_and_reset_restores_band_values() {
    let mut synth = synth(16);
    synth.note_on(0, 60, 100).unwrap();
    // Establish a sounding held voice before testing a controller trajectory.
    synth.render(&mut [0.; 512], Channels::Stereo).unwrap();
    synth.control(0, 10, 0., None).unwrap();
    let mut pcm = vec![0.; 512];
    synth.render(&mut pcm, Channels::Stereo).unwrap();
    // A held voice interpolates across this caller span. The final frame
    // reaches the hard-pan floor; it is not hard-panned at frame zero.
    let last = pcm.as_chunks::<2>().0.last().unwrap();
    assert!((last[1] - last[0] * gain(-25.)).abs() < 1e-6);
    assert!(
        pcm.as_chunks::<2>()
            .0
            .iter()
            .any(|v| (v[1] - v[0] * gain(-25.)).abs() > 1e-5)
    );
    synth.control(0, 7, 0., None).unwrap();
    synth.render(&mut pcm, Channels::Stereo).unwrap();
    assert!(pcm.iter().any(|v| *v != 0.)); // Held-note mute ramps.
    synth.render(&mut pcm, Channels::Stereo).unwrap();
    assert!(pcm.iter().all(|v| *v == 0.));
    synth.reset().unwrap();
    synth.render(&mut pcm, Channels::Stereo).unwrap();
    assert!(
        pcm.as_chunks::<2>()
            .0
            .iter()
            .any(|v| v[0] != 0. && v[1] != 0.)
    );
}

#[test]
fn master_volume_changes_held_notes_and_mute_unmute_preserve_playback_phase() {
    let mut reference = synth(16);
    let mut candidate = synth(16);
    for s in [&mut reference, &mut candidate] {
        s.note_on(0, 60, 100).unwrap();
        s.render(&mut [0.; 1000], Channels::Stereo).unwrap();
    }
    candidate.set_volume(0.25).unwrap();
    let mut expected = [0.; 1000];
    let mut output = [0.; 1000];
    reference.render(&mut expected, Channels::Stereo).unwrap();
    candidate.render(&mut output, Channels::Stereo).unwrap();
    for (reference, value) in expected.iter().zip(output) {
        assert!((reference * 0.25 - value).abs() < 2e-7);
    }
    candidate.set_volume(0.).unwrap();
    reference.render(&mut expected, Channels::Stereo).unwrap();
    candidate.render(&mut output, Channels::Stereo).unwrap();
    assert!(output.iter().all(|v| *v == 0.));
    candidate.set_volume(1.).unwrap();
    reference.render(&mut expected, Channels::Stereo).unwrap();
    candidate.render(&mut output, Channels::Stereo).unwrap();
    for (reference, value) in expected.iter().zip(output) {
        assert!((reference - value).abs() < 2e-7);
    }
    assert!(candidate.set_volume(f32::NAN).is_err());
    assert!(candidate.set_volume(-1.).is_err());
}

#[test]
fn oldest_overlapping_note_releases_and_capacity_is_explicit() {
    let mut synth = synth(2);
    synth.note_on(0, 60, 100).unwrap();
    synth.note_on(0, 60, 100).unwrap();
    assert!(matches!(
        synth.note_on(0, 62, 100),
        Err(PlaybackError::CapacityExceeded(_))
    ));
    synth.note_off(0, 60).unwrap();
    assert_eq!(
        synth
            .voices
            .iter()
            .flatten()
            .filter(|v| v.amp.segment == RELEASE)
            .count(),
        1
    );
    assert_eq!(
        synth
            .voices
            .iter()
            .flatten()
            .find(|v| v.amp.segment == RELEASE)
            .unwrap()
            .play_index,
        0
    );
    // Once capacity is exhausted, a releasing voice is deterministically reused.
    synth.note_on(0, 62, 100).unwrap();
    assert!(synth.voices.iter().flatten().any(|v| v.key == 62));
}

#[test]
fn velocity_zero_note_on_releases_only_its_channel_with_a_shared_preset() {
    let original = band();
    let source = &original.instruments[0];
    let instruments = (0..2)
        .map(|channel| {
            let mut assignment = source.assignment.clone();
            assignment.channel = channel;
            PreparedInstrument {
                assignment,
                collection: source.collection.clone(),
                selection: source.selection.clone(),
            }
        })
        .collect();
    let shared = Arc::new(PreparedBand {
        file: original.file.clone(),
        instruments,
    });
    for target in [0, 1] {
        let mut synth = Synth::new(48000, 16, 16).unwrap();
        synth.band(&shared).unwrap();
        assert_eq!(synth.channels[0].font, synth.channels[1].font);
        assert!(Arc::ptr_eq(
            synth.channels[0].preset.as_ref().unwrap(),
            synth.channels[1].preset.as_ref().unwrap(),
        ));
        // The oldest preset/key match belongs to the other channel.
        synth.note_on(1 - target, 60, 100).unwrap();
        synth.note_on(target, 60, 100).unwrap();
        synth.note_on(target, 60, 100).unwrap();
        synth.note_on(target, 64, 100).unwrap();
        synth.note_on(target, 60, 0).unwrap();
        let voices: Vec<_> = synth.voices.iter().flatten().collect();
        assert_eq!(voices.len(), 4, "zero velocity must not create a voice");
        for voice in voices {
            assert_eq!(
                voice.amp.segment == RELEASE,
                voice.play_index == 1,
                "only the target channel's oldest matching note is released"
            );
        }
        // After both target notes end, another zero-velocity event must still
        // leave the other channel's matching note and target's other key held.
        synth.note_on(target, 60, 0).unwrap();
        synth.note_on(target, 60, 0).unwrap();
        synth.render(&mut [0.; 2000], Channels::Stereo).unwrap();
        let held: Vec<_> = synth
            .voices
            .iter()
            .flatten()
            .map(|voice| (voice.channel, voice.key))
            .collect();
        assert_eq!(held, vec![(1 - target, 60), (target, 64)]);
    }
}

#[test]
fn all_notes_off_releases_held_voices_after_their_font_is_unbound() {
    let original = band();
    let replacement = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/articulated.dls"),
        include_bytes!("../../fixtures/synthetic/articulated.bnd"),
    );
    let mut synth = Synth::new(48000, 16, 16).unwrap();
    synth.band(&original).unwrap();
    synth.note_on(0, 60, 100).unwrap();
    synth.render(&mut [0.; 1000], Channels::Stereo).unwrap();
    let old_font = synth.channels[0].font.unwrap();
    synth.band(&replacement).unwrap();
    let new_font = synth.channels[0].font.unwrap();
    assert_ne!(old_font, new_font);
    assert!(synth.channels.iter().all(|c| c.font != Some(old_font)));
    synth.note_on(0, 64, 100).unwrap();
    let mut pcm = [0.; 9600];
    synth.render(&mut pcm[..512], Channels::Stereo).unwrap();
    let voices: Vec<_> = synth.voices.iter().flatten().collect();
    assert_eq!(voices.len(), 2);
    assert!(voices.iter().all(|voice| voice.amp.segment < RELEASE));
    assert_eq!(voices[0].font, old_font);
    assert_eq!(voices[1].font, new_font);

    synth.all_notes_off().unwrap();
    assert!(
        synth
            .voices
            .iter()
            .flatten()
            .all(|v| v.amp.segment == RELEASE)
    );
    synth.render(&mut pcm, Channels::Stereo).unwrap();
    assert!(pcm[..512].iter().any(|sample| *sample != 0.));
    assert!(pcm[4800..].iter().all(|sample| *sample == 0.));
    assert!(synth.voices.iter().all(Option::is_none));
}

#[test]
fn reference_quantization_truncates_toward_zero_and_saturates() {
    for (input, expected) in [
        (0., 0),
        (0.5, 16383),
        (-0.5, -16383),
        (1., 32767),
        (-1., -32767),
        (2., 32767),
        (-2., -32768),
    ] {
        assert_eq!(quantize_i16(input), expected);
    }
    // C's casts at nonfinite/overflow edges have no safe portable contract.
    assert_eq!(quantize_i16(f32::NAN), 0);
    assert_eq!(quantize_i16(f32::INFINITY), 32767);
    assert_eq!(quantize_i16(f32::NEG_INFINITY), -32768);
}

#[test]
fn partial_band_update_preserves_other_channels_and_font_control_state() {
    let original = band();
    let mut synth = Synth::new(48000, 16, 16).unwrap();
    synth.band(&original).unwrap();
    synth.control(0, 10, 0., None).unwrap();
    let source = &original.instruments[0];
    let mut assignment = source.assignment.clone();
    assignment.channel = 1;
    let partial = Arc::new(PreparedBand {
        file: original.file.clone(),
        instruments: vec![PreparedInstrument {
            assignment,
            collection: source.collection.clone(),
            selection: source.selection.clone(),
        }],
    });
    synth.band(&partial).unwrap();
    assert!(Arc::ptr_eq(
        synth.channels[0].preset.as_ref().unwrap(),
        source.selection.candidate().unwrap()
    ));
    assert_eq!(synth.controls(0).unwrap().1.pan, 0.);
    assert_eq!(synth.controls(1).unwrap().1.pan, 64. / 127.);
    synth.note_on(0, 60, 100).unwrap();
    synth.note_on(1, 64, 100).unwrap();
    assert_eq!(synth.voices.iter().flatten().count(), 2);
    synth.all_notes_off().unwrap();
    assert!(
        synth
            .voices
            .iter()
            .flatten()
            .all(|v| v.amp.segment == RELEASE)
    );
}

fn fallback_collection() -> (Arc<PreparedDls>, [Arc<PreparedPreset>; 2]) {
    let mut file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/original.dls")).unwrap();
    let mut second = file.instruments[0].clone();
    second.patch = 1;
    second.regions[0].sample.as_mut().unwrap().unity_note = 72;
    file.instruments.push(second);
    let samples = file
        .waves
        .iter()
        .map(|wave| Arc::<[f32]>::from(wave.decode().unwrap()))
        .collect::<Vec<_>>();
    let presets = std::array::from_fn(|index| {
        Arc::new(PreparedPreset::from_dls(&file, &samples, index).unwrap())
    });
    (Arc::new(PreparedDls { file, samples }), presets)
}

fn selection_band(
    collection: Arc<PreparedDls>,
    selection: PresetSelection,
    channel: u32,
) -> Arc<PreparedBand> {
    let mut file =
        BandFile::parse(include_bytes!("../../fixtures/synthetic/original.bnd")).unwrap();
    file.instruments[0].channel = channel;
    Arc::new(PreparedBand {
        instruments: vec![PreparedInstrument {
            assignment: file.instruments[0].clone(),
            collection,
            selection,
        }],
        file,
    })
}

#[test]
fn missing_preset_uses_default_then_retains_selection_independently_per_channel() {
    let (collection, [default, chosen]) = fallback_collection();
    let mut synth = Synth::new(48000, 16, 2).unwrap();
    let missing = selection_band(
        collection.clone(),
        PresetSelection::RetainOrDefault(Some(default.clone())),
        0,
    );
    synth.band(&missing).unwrap();
    assert!(Arc::ptr_eq(
        synth.channels[0].preset.as_ref().unwrap(),
        &default
    ));
    synth
        .band(&selection_band(
            collection.clone(),
            PresetSelection::Exact(chosen.clone()),
            0,
        ))
        .unwrap();
    synth.band(&missing).unwrap();
    synth
        .band(&selection_band(
            collection,
            PresetSelection::RetainOrDefault(Some(default.clone())),
            1,
        ))
        .unwrap();
    assert!(Arc::ptr_eq(
        synth.channels[0].preset.as_ref().unwrap(),
        &chosen
    ));
    assert!(Arc::ptr_eq(
        synth.channels[1].preset.as_ref().unwrap(),
        &default
    ));
    synth.note_on(0, 60, 100).unwrap();
    synth.note_on(1, 60, 100).unwrap();
    let roots: Vec<_> = synth
        .voices
        .iter()
        .flatten()
        .map(|voice| (voice.channel, voice.region.root))
        .collect();
    assert_eq!(roots, [(0, 72), (1, 60)]);
}

#[test]
fn missing_preset_restores_destination_font_history_after_a_font_switch() {
    let (a, [a_default, a_chosen]) = fallback_collection();
    let (b, [b_default, _]) = fallback_collection();
    let mut synth = Synth::new(48000, 16, 2).unwrap();
    synth
        .band(&selection_band(
            a.clone(),
            PresetSelection::Exact(a_chosen.clone()),
            0,
        ))
        .unwrap();
    let a_slot = synth.channels[0].font;
    synth
        .band(&selection_band(b, PresetSelection::Exact(b_default), 0))
        .unwrap();
    assert_ne!(synth.channels[0].font, a_slot);
    synth
        .band(&selection_band(
            a,
            PresetSelection::RetainOrDefault(Some(a_default)),
            0,
        ))
        .unwrap();
    assert_eq!(synth.channels[0].font, a_slot);
    assert!(Arc::ptr_eq(
        synth.channels[0].preset.as_ref().unwrap(),
        &a_chosen
    ));
    synth.note_on(0, 60, 100).unwrap();
    assert_eq!(
        synth.voices.iter().flatten().next().unwrap().region.root,
        72
    );
}

#[test]
fn missing_preset_still_applies_band_controls_and_transposition() {
    let (collection, [default, chosen]) = fallback_collection();
    let mut synth = Synth::new(48000, 16, 1).unwrap();
    synth
        .band(&selection_band(
            collection.clone(),
            PresetSelection::Exact(chosen),
            0,
        ))
        .unwrap();
    let mut missing = selection_band(
        collection,
        PresetSelection::RetainOrDefault(Some(default)),
        0,
    );
    let assignment = &mut Arc::get_mut(&mut missing).unwrap().instruments[0].assignment;
    assignment.options |= 32 | 64 | 128;
    assignment.pan = 127;
    assignment.volume = 64;
    assignment.transpose = 12;
    synth.band(&missing).unwrap();
    let controls = synth.controls(0).unwrap().1;
    assert_eq!(controls.pan, 1.);
    assert_eq!(
        controls.gain_hundredths_db,
        controller_hundredths_db(64. / 127.)
    );
    synth.note_on(0, 60, 100).unwrap();
    assert_eq!(synth.voices.iter().flatten().next().unwrap().key, 72);
    let mut audio = [0.; 512];
    synth.render(&mut audio, Channels::Stereo).unwrap();
    assert!(
        audio
            .as_chunks::<2>()
            .0
            .iter()
            .all(|frame| (frame[0] - frame[1] * gain(-25.)).abs() < 1e-6)
    );
    assert!(
        audio
            .as_chunks::<2>()
            .0
            .iter()
            .any(|frame| frame[1].abs() > 0.001)
    );
    synth.control(0, 10, 0., None).unwrap();
    synth.control(0, 7, 0., None).unwrap();
    synth.reset().unwrap();
    assert_eq!(synth.controls(0).unwrap().1.pan, 1.);
    assert_eq!(
        synth.controls(0).unwrap().1.gain_hundredths_db,
        controller_hundredths_db(64. / 127.)
    );
}

#[test]
fn empty_collection_binds_silence_instead_of_the_previous_font_preset() {
    let (collection, [default, chosen]) = fallback_collection();
    let mut synth = Synth::new(48000, 16, 1).unwrap();
    synth
        .band(&selection_band(
            collection.clone(),
            PresetSelection::Exact(chosen.clone()),
            0,
        ))
        .unwrap();
    let previous_font = synth.channels[0].font;
    let empty = Arc::new(PreparedDls {
        file: DlsFile::default(),
        samples: Vec::new(),
    });
    synth
        .band(&selection_band(
            empty,
            PresetSelection::RetainOrDefault(None),
            0,
        ))
        .unwrap();
    assert_ne!(synth.channels[0].font, previous_font);
    assert!(synth.channels[0].preset.is_none());
    synth.note_on(0, 60, 100).unwrap();
    let mut audio = [1.; 512];
    synth.render(&mut audio, Channels::Stereo).unwrap();
    assert!(audio.iter().all(|sample| *sample == 0.));
    synth
        .band(&selection_band(
            collection,
            PresetSelection::RetainOrDefault(Some(default)),
            0,
        ))
        .unwrap();
    assert!(Arc::ptr_eq(
        synth.channels[0].preset.as_ref().unwrap(),
        &chosen
    ));
}

#[test]
fn fallback_candidates_and_replaced_presets_remain_retained_until_synth_drop() {
    let (collection, [default, chosen]) = fallback_collection();
    let weak_default = Arc::downgrade(&default);
    let weak_chosen = Arc::downgrade(&chosen);
    let mut synth = Synth::new(48000, 16, 1).unwrap();
    synth
        .band(&selection_band(
            collection.clone(),
            PresetSelection::Exact(chosen),
            0,
        ))
        .unwrap();
    // Keep the fallback preset alive even when the previous preset is retained.
    synth
        .band(&selection_band(
            collection.clone(),
            PresetSelection::RetainOrDefault(Some(default.clone())),
            0,
        ))
        .unwrap();
    assert_eq!(synth.retained_presets.iter().flatten().count(), 2);
    synth
        .band(&selection_band(
            collection,
            PresetSelection::Exact(default),
            0,
        ))
        .unwrap();
    assert!(weak_default.upgrade().is_some());
    assert!(weak_chosen.upgrade().is_some());
    drop(synth);
    assert!(weak_default.upgrade().is_none());
    assert!(weak_chosen.upgrade().is_none());
}

#[test]
fn fallback_capacity_errors_preserve_the_previously_bound_preset() {
    let (collection, [default, chosen]) = fallback_collection();
    let mut synth = Synth::new(48000, 16, 1).unwrap();
    synth.retained_presets.truncate(1);
    synth
        .band(&selection_band(
            collection.clone(),
            PresetSelection::Exact(chosen.clone()),
            0,
        ))
        .unwrap();
    let previous_font = synth.channels[0].font;
    let error = synth
        .band(&selection_band(
            collection,
            PresetSelection::RetainOrDefault(Some(default)),
            0,
        ))
        .unwrap_err();
    assert_eq!(
        error,
        PlaybackError::CapacityExceeded("retained synth presets")
    );
    assert_eq!(synth.channels[0].font, previous_font);
    assert!(Arc::ptr_eq(
        synth.channels[0].preset.as_ref().unwrap(),
        &chosen
    ));
    // Even an empty candidate still needs a bounded font slot.
    synth.fonts.truncate(1);
    let empty = Arc::new(PreparedDls {
        file: DlsFile::default(),
        samples: Vec::new(),
    });
    let error = synth
        .band(&selection_band(
            empty,
            PresetSelection::RetainOrDefault(None),
            0,
        ))
        .unwrap_err();
    assert_eq!(error, PlaybackError::CapacityExceeded("synth collections"));
    assert_eq!(synth.channels[0].font, previous_font);
    assert!(Arc::ptr_eq(
        synth.channels[0].preset.as_ref().unwrap(),
        &chosen
    ));
}

#[test]
fn key_and_velocity_ranges_select_layers_and_exclusive_group_releases_old_voices() {
    let mut file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/original.dls")).unwrap();
    let mut second = file.instruments[0].regions[0].clone();
    file.instruments[0].regions[0].range_high = 60;
    file.instruments[0].regions[0].velocity_high = 63;
    second.range_low = 61;
    second.velocity_low = 64;
    second.key_group = 1;
    file.instruments[0].regions.push(second);
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = Arc::new(PreparedPreset::from_dls(&file, &samples, 0).unwrap());
    let collection = Arc::new(PreparedDls { file, samples });
    let file = BandFile::parse(include_bytes!("../../fixtures/synthetic/original.bnd")).unwrap();
    let band = Arc::new(PreparedBand {
        instruments: vec![PreparedInstrument {
            assignment: file.instruments[0].clone(),
            collection,
            selection: PresetSelection::Exact(preset),
        }],
        file,
    });
    let mut synth = Synth::new(48000, 16, 16).unwrap();
    synth.band(&band).unwrap();
    synth.note_on(0, 60, 100).unwrap();
    assert!(synth.voices.iter().all(Option::is_none));
    synth.note_on(0, 61, 100).unwrap();
    synth.note_on(0, 62, 100).unwrap();
    let voices = synth.voices.iter().flatten().collect::<Vec<_>>();
    assert_eq!(voices.len(), 2);
    assert_eq!(voices[0].key, 61);
    assert_eq!(voices[0].amp.segment, RELEASE);
    assert_eq!(voices[0].amp.parameters.release, 0.);
    assert_eq!(voices[1].key, 62);
    assert!(voices[1].amp.segment < RELEASE);
}

#[test]
fn pitch_bend_updates_existing_voice_pitch_without_restarting_sample() {
    let mut synth = synth(1);
    synth.note_on(0, 60, 100).unwrap();
    synth.render(&mut [0.; 100], Channels::Mono).unwrap();
    let v = synth.voices.iter().flatten().next().unwrap();
    let original = v.pitch_input;
    let position = v.position;
    synth.pitch_bend(0, 16383, None).unwrap();
    let v = synth.voices.iter().flatten().next().unwrap();
    assert_eq!(v.pitch_input - original, 200.);
    assert_eq!(v.position, position);
    synth.reset().unwrap();
    assert_eq!(
        synth.voices.iter().flatten().next().unwrap().pitch_input,
        original
    );
}

// Pan gains recorded from the Windows DirectMusic synth at a master volume of
// -600 hundredths of a dB, for all 128 pan positions.
fn measured_pan_table() -> Vec<[i32; 2]> {
    include_str!("../../fixtures/synthetic/dm-pan.csv")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| {
            let v = line
                .split(',')
                .map(|n| n.parse::<i32>().unwrap())
                .collect::<Vec<_>>();
            [v[1], v[2]]
        })
        .collect()
}

fn dm_pan_band(authored: i32) -> Arc<PreparedBand> {
    let mut file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/dm-pan.dls")).unwrap();
    file.instruments[0].articulators[0]
        .connections
        .push(crate::formats::Connection {
            source: 0,
            control: 0,
            destination: 4,
            transform: 0,
            scale: authored * 65536,
        });
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = Arc::new(PreparedPreset::from_dls(&file, &samples, 0).unwrap());
    let collection = Arc::new(PreparedDls { file, samples });
    Arc::new(PreparedBand {
        file: BandFile::default(),
        instruments: vec![PreparedInstrument {
            assignment: crate::formats::BandInstrument {
                channel: 0,
                options: 0x61,
                volume: 127,
                pan: 64,
                ..Default::default()
            },
            collection,
            selection: PresetSelection::Exact(preset),
        }],
    })
}

#[test]
fn static_pan_and_authored_offsets_match_directmusic_pulses() {
    let expected = measured_pan_table();
    for authored in [-500, -375, -250, -123, -1, 0, 1, 123, 250, 375, 500] {
        let band = dm_pan_band(authored);
        for pan in 0..128 {
            let mut synth = Synth::new(22050, 16, 16).unwrap();
            synth.band(&band).unwrap();
            synth.control(0, 10, pan as f32 / 127., None).unwrap();
            synth.note_on(0, 60, 127).unwrap();
            let mut pcm = [0i16; 2000];
            synth.render_i16(&mut pcm, Channels::Stereo).unwrap();
            let mut peaks = [0i32; 2];
            for frame in pcm.as_chunks::<2>().0 {
                for ch in 0..2 {
                    peaks[ch] = peaks[ch].max(i32::from(frame[ch]).abs());
                }
            }
            let coordinate = (pan + authored * 128 / 1000).clamp(0, 127) as usize;
            for ch in 0..2 {
                assert!(
                    (peaks[ch] - expected[coordinate][ch]).abs() <= 8,
                    "authored={authored}, CC10={pan}, channel={ch}: actual={}, expected={}",
                    peaks[ch],
                    expected[coordinate][ch]
                );
            }
        }
    }
}

#[test]
fn empty_render_does_not_consume_a_pending_pan_ramp() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-pan-held.dls"),
        include_bytes!("../../fixtures/synthetic/dm-pan.bnd"),
    );
    let mut synths = [
        Synth::new(22050, 16, 16).unwrap(),
        Synth::new(22050, 16, 16).unwrap(),
    ];
    for synth in &mut synths {
        synth.band(&b).unwrap();
        synth.note_on(0, 60, 127).unwrap();
        synth.render_i16(&mut [0; 2000], Channels::Stereo).unwrap();
        synth.control(0, 10, 0., None).unwrap();
    }
    synths[1].render_i16(&mut [], Channels::Stereo).unwrap();
    let mut a = [0; 512];
    let mut b = [0; 512];
    synths[0].render_i16(&mut a, Channels::Stereo).unwrap();
    synths[1].render_i16(&mut b, Channels::Stereo).unwrap();
    assert_eq!(a, b);
}

#[test]
fn event_and_integer_scratch_splits_keep_one_pan_span() {
    let band = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-pan-held.dls"),
        include_bytes!("../../fixtures/synthetic/dm-pan.bnd"),
    );
    let mut a = Synth::new(22050, 16, 16).unwrap();
    let mut b = Synth::new(22050, 16, 16).unwrap();
    for synth in [&mut a, &mut b] {
        synth.band(&band).unwrap();
        synth.note_on(0, 60, 127).unwrap();
        synth.render_i16(&mut [0; 2000], Channels::Stereo).unwrap();
        synth.begin_control_block(768, 0);
        synth.preview_pan(0, 0., 100, 0);
    }
    let mut full = [0i16; 1536];
    let mut split = [0i16; 1536];
    a.render_i16(&mut full, Channels::Stereo).unwrap();
    let mut offset = 0;
    for frames in [1, 3, 17, 256, 491] {
        b.render_i16(
            &mut split[offset * 2..(offset + frames) * 2],
            Channels::Stereo,
        )
        .unwrap();
        offset += frames;
    }
    assert_eq!(offset, 768);
    assert_eq!(full, split);
    a.end_control_block();
    b.end_control_block();
}

#[test]
fn volume_and_expression_match_directmusic_independent_controls() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-pan-held.dls"),
        include_bytes!("../../fixtures/synthetic/dm-pan.bnd"),
    );
    for line in include_str!("../../fixtures/synthetic/dm-gain.csv")
        .lines()
        .filter(|s| !s.starts_with('#'))
    {
        let v = line
            .split(',')
            .map(|s| s.parse::<i32>().unwrap())
            .collect::<Vec<_>>();
        let mut synth = Synth::new(22050, 16, 16).unwrap();
        synth.band(&b).unwrap();
        let controls = if v[2] == 0 {
            [(7, v[0]), (11, v[1])]
        } else {
            [(11, v[1]), (7, v[0])]
        };
        for (cc, value) in controls {
            synth.control(0, cc, value as f32 / 127., None).unwrap();
        }
        synth.note_on(0, 60, 127).unwrap();
        let mut pcm = [0; 2000];
        synth.render_i16(&mut pcm, Channels::Stereo).unwrap();
        for ch in 0..2 {
            assert!(
                (i32::from(pcm[1998 + ch]) - v[3 + ch]).abs() <= 16,
                "CC7={}, CC11={}, reverse={}, channel={ch}: Rust={}, expected={}",
                v[0],
                v[1],
                v[2],
                pcm[1998 + ch],
                v[3 + ch]
            );
        }
    }
}

#[test]
fn curve_resets_preserve_independent_defaults_and_channel_isolation() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-pan-held.dls"),
        include_bytes!("../../fixtures/synthetic/dm-pan.bnd"),
    );
    let mut synth = Synth::new(22050, 16, 16).unwrap();
    synth.band(&b).unwrap();
    synth.control(0, 7, 96. / 127., Some(64. / 127.)).unwrap();
    synth.control(0, 11, 127. / 127., Some(32. / 127.)).unwrap();
    let assignment = &b.instruments[0];
    let mut other = assignment.assignment.clone();
    other.channel = 1;
    let other_band = Arc::new(crate::loader::PreparedBand {
        file: BandFile::default(),
        instruments: vec![crate::loader::PreparedInstrument {
            assignment: other,
            collection: assignment.collection.clone(),
            selection: assignment.selection.clone(),
        }],
    });
    synth.band(&other_band).unwrap();
    synth.control(1, 11, 0., Some(0.)).unwrap();
    synth.reset().unwrap();
    synth.note_on(0, 60, 127).unwrap();
    let mut pcm = [0; 2000];
    synth.render_i16(&mut pcm, Channels::Stereo).unwrap();
    // Windows DirectMusic renders static CC7=64 / CC11=32 at 136/136; the
    // other channel's controls do not affect it.
    for sample in &pcm[1800..] {
        assert!((i32::from(*sample) - 136).abs() <= 16);
    }
    synth.control(0, 7, 0., None).unwrap();
    synth.control(0, 11, 1., None).unwrap();
    synth.render_i16(&mut pcm, Channels::Stereo).unwrap();
    synth.render_i16(&mut pcm, Channels::Stereo).unwrap();
    assert!(pcm.iter().all(|v| *v == 0));
}

#[test]
fn midi_reset_differs_from_score_curve_default_reset() {
    let mut synth = synth(16);
    synth.control(0, 7, 64. / 127., Some(32. / 127.)).unwrap();
    synth.control(0, 11, 32. / 127., Some(16. / 127.)).unwrap();
    synth.control(0, 10, 0., Some(1.)).unwrap();
    synth.pitch_bend(0, 16383, Some(0)).unwrap();
    synth.control(0, 121, 0., None).unwrap();
    let c = synth.controls(0).unwrap().1;
    assert_eq!(
        (c.volume, c.expression, c.pan, c.pitch),
        (64. / 127., 1., 0., 8192)
    );
    synth.reset().unwrap();
    let c = synth.controls(0).unwrap().1;
    assert_eq!(
        (c.volume, c.expression, c.pan, c.pitch),
        (32. / 127., 16. / 127., 1., 0)
    );
}

// Region WSMP is used, including explicit zero settings, and absent region
// WSMP is zero-filled. A conflicting wave WSMP is never inherited.
#[test]
fn region_wsmp_precedence_and_missing_zero_defaults() {
    let original =
        DlsFile::parse(include_bytes!("../../fixtures/synthetic/dm-tuning.dls")).unwrap();
    for fine in [i16::MIN, -99, 0, 50, i16::MAX] {
        let mut file = original.clone();
        file.instruments[0].regions[0]
            .sample
            .as_mut()
            .unwrap()
            .fine_tune = fine;
        let samples = file
            .waves
            .iter()
            .map(|w| Arc::from(w.decode().unwrap()))
            .collect::<Vec<_>>();
        let preset = PreparedPreset::from_dls(&file, &samples, 0).unwrap();
        assert_eq!(preset.regions[0].tune, i32::from(fine));
        assert_eq!(preset.regions[0].root, 60);
        assert!(!preset.diagnostics.iter().any(|d| d.contains("fine-tune")));
    }
    let mut file = original.clone();
    file.instruments[0].regions[0].sample = None;
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = PreparedPreset::from_dls(&file, &samples, 0).unwrap();
    let region = &preset.regions[0];
    assert_eq!((region.root, region.tune, region.attenuation), (0, 0, 0.));
    assert!(!region.looping);
    assert_eq!((region.loop_start, region.loop_end), (0, 0));
}

#[test]
fn loop_bounds_exclude_guard_frame_and_clamp_to_own_wave() {
    let original = DlsFile::parse(include_bytes!(
        "../../fixtures/synthetic/dm-loops/slot0-start7-length100-key60.dls"
    ))
    .unwrap();
    let frames = original.waves[0].decode().unwrap().len();
    for (start, length, expected_end, looping) in [
        (7, 100, 106, true),
        (0, frames as u32, frames - 1, true),
        (0, frames as u32 + 1, frames - 1, true),
        (0, u32::MAX, frames - 1, true),
        (u32::MAX, u32::MAX, frames - 1, false),
        (7, 0, 6, false),
    ] {
        let mut file = original.clone();
        let sample = file.instruments[0].regions[0].sample.as_mut().unwrap();
        sample.loops[0].start = start;
        sample.loops[0].length = length;
        let samples = file
            .waves
            .iter()
            .map(|w| Arc::from(w.decode().unwrap()))
            .collect::<Vec<_>>();
        let preset = PreparedPreset::from_dls(&file, &samples, 0).unwrap();
        let region = &preset.regions[0];
        assert_eq!(region.loop_end, expected_end);
        assert_eq!(region.looping, looping);
        assert_eq!(region.loop_start, start as usize);
    }
}

#[test]
fn short_release_keeps_oldest_same_key_off_identity() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-release/r-1200-b256.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.note_on(0, 60, 127).unwrap();
    s.note_on(0, 60, 127).unwrap();
    // First-caller release forecasting must keep musical dispatch order
    // and must not consume a different overlapping same-key note.
    s.voices
        .iter_mut()
        .flatten()
        .min_by_key(|v| v.play_index)
        .unwrap()
        .amp
        .parameters
        .dm_release = 0.001;
    s.voices
        .iter_mut()
        .flatten()
        .min_by_key(|v| v.play_index)
        .unwrap()
        .amp
        .parameters
        .release = 0.001;
    s.begin_control_block(256, 0);
    s.preview_note_off(0, 60, 34);
    let mut prefix = [0i16; 68];
    s.render_i16(&mut prefix, Channels::Stereo).unwrap();
    let first = s
        .voices
        .iter()
        .flatten()
        .min_by_key(|v| v.play_index)
        .unwrap();
    assert!(first.release.unwrap().dm_loop_exit);
    assert_eq!(first.amp.segment, 5);
    s.note_off(0, 60).unwrap();
    let held = s
        .voices
        .iter()
        .flatten()
        .max_by_key(|v| v.play_index)
        .unwrap();
    assert_eq!(held.amp.segment, 5);
    assert!(held.release.is_none());
    let mut suffix = [0i16; 444];
    s.render_i16(&mut suffix, Channels::Stereo).unwrap();
    s.end_control_block();
    assert_eq!(s.voices.iter().flatten().count(), 1);
    assert!(suffix.iter().all(|v| *v > 3000));
}

#[test]
fn release_during_attack_or_reduced_sustain_uses_generic_path() {
    let b = band();
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.note_on(0, 60, 127).unwrap();
    let voice = s.voices.iter_mut().flatten().next().unwrap();
    voice.amp.segment = 2;
    voice.amp.level = 0.5;
    voice.plan_note_off(34, 22050.);
    assert!(voice.release.is_none());
    voice.amp.segment = 5;
    voice.plan_note_off(34, 22050.);
    assert!(voice.release.is_none());
}

#[test]
fn empty_render_does_not_initialize_a_pending_release_span() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-release/r-1200-b256.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.note_on(0, 60, 127).unwrap();
    s.render(&mut [0.; 128], Channels::Stereo).unwrap();
    s.note_off(0, 60).unwrap();
    let before = s.voices.iter().flatten().next().unwrap().release.unwrap();
    assert_eq!(before.first_call_end, 0);
    s.render(&mut [], Channels::Stereo).unwrap();
    let after = s.voices.iter().flatten().next().unwrap().release.unwrap();
    assert_eq!(after.first_call_end, 0);
    assert_eq!(before.at, after.at);
    s.render(&mut [0.; 128], Channels::Stereo).unwrap();
    assert_eq!(
        s.voices
            .iter()
            .flatten()
            .next()
            .unwrap()
            .release
            .unwrap()
            .first_call_end,
        128
    );
}

#[test]
fn actual_earlier_off_supersedes_a_known_future_release_forecast() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-release/r-1200-b256.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.note_on(0, 60, 127).unwrap();
    s.begin_control_block(256, 0);
    s.preview_note_off(0, 60, 200);
    s.render(&mut [0.; 128], Channels::Stereo).unwrap();
    s.note_off(0, 60).unwrap();
    let voice = s.voices.iter().flatten().next().unwrap();
    assert_eq!(voice.amp.segment, RELEASE);
    assert_eq!(voice.release.unwrap().at, 64);
}

#[test]
fn short_release_crossing_first_caller_keeps_forecast_until_actual_off() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-retirement/dc100.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.note_on(0, 60, 127).unwrap();
    s.begin_control_block(256, 0);
    s.preview_note_off(0, 60, 250);
    assert_eq!(
        s.voices
            .iter()
            .flatten()
            .next()
            .unwrap()
            .release
            .unwrap()
            .at,
        250
    );
    s.render(&mut [0.; 500], Channels::Stereo).unwrap();
    s.note_off(0, 60).unwrap();
    assert_eq!(
        s.voices
            .iter()
            .flatten()
            .next()
            .unwrap()
            .release
            .unwrap()
            .at,
        250
    );
}

#[test]
fn pending_short_release_uses_actual_next_caller_and_empty_calls_preserve_it() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-retirement/dc100.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.note_on(0, 60, 127).unwrap();
    s.render(&mut [0.; 128], Channels::Stereo).unwrap();
    s.note_off(0, 60).unwrap();
    assert_eq!(
        s.voices
            .iter()
            .flatten()
            .next()
            .unwrap()
            .release
            .unwrap()
            .first_call_end,
        0
    );
    s.render(&mut [], Channels::Stereo).unwrap();
    assert_eq!(
        s.voices
            .iter()
            .flatten()
            .next()
            .unwrap()
            .release
            .unwrap()
            .first_call_end,
        0
    );
    let mut output = [0.; 512];
    s.render(&mut output, Channels::Stereo).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 0);
    assert!(output.iter().any(|v| *v != 0.));
    assert!(output[80..].iter().all(|v| *v == 0.));
}

#[test]
fn forecast_cutoff_before_off_preserves_overlapping_note_identity() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-retirement/dc100.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.note_on(0, 60, 127).unwrap();
    s.note_on(0, 60, 127).unwrap();
    s.render(&mut [0.; 180], Channels::Stereo).unwrap();
    s.begin_control_block(256, 0);
    s.preview_note_off(0, 60, 124);
    s.render(&mut [0.; 68], Channels::Stereo).unwrap();
    // The first source ends before its actual musical off. Keep that note's
    // identity until dispatch so its off cannot release the other held note.
    assert_eq!(s.voices.iter().flatten().count(), 2);
    assert!(s.voices.iter().flatten().all(|v| v.clock == 124));
    s.note_off(0, 60).unwrap();
    let second = s
        .voices
        .iter()
        .flatten()
        .max_by_key(|v| v.play_index)
        .unwrap();
    assert_eq!(second.amp.segment, 5);
    assert!(second.release.is_none());
    let mut out = [0.; 444];
    s.render(&mut out, Channels::Stereo).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 1);
    assert!(out.iter().all(|v| *v > 0.09));
}

#[test]
fn pitch_forecast_survives_empty_render_without_clock_or_ramp_mutation() {
    let mut synth = Synth::new(22050, 16, 16).unwrap();
    synth
        .band(&band_from_bytes(
            include_bytes!("../../fixtures/synthetic/dm-pitch-bend/pan.dls"),
            include_bytes!("../../fixtures/synthetic/original.bnd"),
        ))
        .unwrap();
    synth.begin_render_block(256);
    synth.begin_control_block(256, 0);
    synth.note_on(0, 60, 127).unwrap();
    synth.preview_timed_pitch(0, 16383, 128, 1);
    let snapshot = |s: &Synth| {
        let v = s.voices.iter().flatten().next().unwrap();
        (
            v.position,
            v.clock,
            v.bend_from,
            v.bend_begin,
            v.bend_end,
            v.bend_forecast,
            v.pan_stride,
        )
    };
    let before = snapshot(&synth);
    assert!(before.5.is_some());
    synth.render(&mut [], Channels::Stereo).unwrap();
    synth.render_i16(&mut [], Channels::Stereo).unwrap();
    assert_eq!(snapshot(&synth), before);
    synth.clear_timed_control_preview();
    assert!(snapshot(&synth).5.is_none());
    assert_eq!(synth.voices.iter().flatten().count(), 1);
    synth.preview_timed_pitch(0, 0, 64, 3);
    synth.preview_timed_pitch(0, 16383, 32, 9);
    assert_eq!(snapshot(&synth).5, Some((64, 3, 0)));
    synth.preview_timed_pitch(0, 12000, 64, 4);
    assert_eq!(snapshot(&synth).5, Some((64, 4, 12000)));
}

#[test]
fn release_forecasts_reserve_same_key_voices_cancel_and_survive_empty_calls() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-release/r-1200-b256.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.begin_render_block(1536);
    s.begin_control_block(1102, 0);
    s.note_on(0, 60, 127).unwrap();
    s.note_on(0, 60, 127).unwrap();
    s.render(&mut [0.; 44], Channels::Stereo).unwrap();
    s.begin_note_off_preview();
    s.preview_note_off(0, 60, 500);
    s.preview_note_off(0, 60, 900);
    s.end_note_off_preview();
    let snapshot = |s: &Synth| {
        s.voices
            .iter()
            .flatten()
            .map(|v| {
                (
                    v.play_index,
                    v.clock,
                    v.position,
                    v.release.map(|r| r.at),
                    v.deferred_off,
                    v.first_caller_off,
                    v.release_span_end,
                    v.scope_end,
                )
            })
            .collect::<Vec<_>>()
    };
    let before = snapshot(&s);
    assert_eq!(before.len(), 2);
    assert_eq!(
        before.iter().map(|v| v.3.or(v.4)).collect::<Vec<_>>(),
        [Some(500), Some(900)]
    );
    s.begin_render_block(0);
    s.begin_control_block(0, 0);
    s.render(&mut [], Channels::Stereo).unwrap();
    s.render_i16(&mut [], Channels::Stereo).unwrap();
    assert_eq!(snapshot(&s), before);
    // A new horizon can remove the later off without consuming either voice.
    s.begin_note_off_preview();
    s.preview_note_off(0, 60, 500);
    s.end_note_off_preview();
    let changed = snapshot(&s);
    assert_eq!(changed[0].3.or(changed[0].4), Some(500));
    assert_eq!(changed[1].3, None);
    assert_eq!(changed[1].4, None);
    assert_eq!(changed[1].5, None);
    // An immediate request between calls supersedes the forecast at actual time.
    s.note_off(0, 60).unwrap();
    let voices = s.voices.iter().flatten().collect::<Vec<_>>();
    assert_eq!(voices[0].amp.segment, RELEASE);
    assert_eq!(voices[0].release.unwrap().at, 22);
    assert!(voices[1].amp.segment < RELEASE);
    assert!(voices[1].release.is_none());
}

#[test]
fn cancelled_first_caller_off_restores_unrendered_attack_plan() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-attack-slices/source.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.band(&b).unwrap();
    s.begin_render_block(4096);
    s.begin_control_block(1102, 0);
    s.note_on(0, 60, 127).unwrap();
    let snapshot = |s: &Synth| {
        let v = s.voices.iter().flatten().next().unwrap();
        (
            v.attack_span_end,
            v.attack_target_db,
            v.pan_duration,
            v.pan_position,
            v.pan_target,
        )
    };
    let before = snapshot(&s);
    s.begin_note_off_preview();
    s.preview_note_off(0, 60, 500);
    s.end_note_off_preview();
    assert_eq!(snapshot(&s).0, 501);
    s.begin_note_off_preview();
    s.end_note_off_preview();
    assert_eq!(snapshot(&s), before);
}

#[test]
fn source44100_live_bend_expires_profile_without_erasing_history() {
    let band = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-source44100-startup/dc16000.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut synth = Synth::new(44100, 16, 16).unwrap();
    synth.enable_dm_coefficients();
    synth.band(&band).unwrap();
    synth.begin_render_block(4096);
    synth.begin_control_block(2205, 0);
    synth.note_on(0, 60, 127).unwrap();
    let voice = synth.voices.iter_mut().flatten().next().unwrap();
    assert!(voice.source44100_profile(44100));
    assert!(voice.release_actual_slices);
    assert_eq!(voice.dm_release_slice_frames(), 2205);
    assert!(voice.attack_actual_slices);
    voice.plan_note_off(100, 44100.);
    let history = (voice.clock, voice.position, format!("{:?}", voice.release));
    voice.set_pitch(0, 44100.);
    assert_eq!(
        voice.controls.pitch, 8192,
        "cached controller state is stale"
    );
    assert!(!voice.source44100_profile(44100));
    assert!(!voice.minimum_startup_source(44100));
    assert!(!voice.higher_minimum_startup());
    assert_eq!(voice.dm_release_slice_frames(), 1103);
    assert!(!voice.release_actual_slices);
    assert!(!voice.attack_actual_slices);
    assert_eq!(
        history,
        (voice.clock, voice.position, format!("{:?}", voice.release))
    );
}

#[test]
fn short_loop_consumption_survives_profile_exit_and_empty_calls() {
    for bend in [false, true] {
        let b = band_from_bytes(
            include_bytes!("../../fixtures/synthetic/dm-short-loops/loop2.dls"),
            include_bytes!("../../fixtures/synthetic/original.bnd"),
        );
        let mut s = Synth::new(22050, 16, 16).unwrap();
        s.enable_dm_coefficients();
        s.band(&b).unwrap();
        s.begin_render_block(256);
        s.begin_control_block(256, 0);
        s.note_on(0, 60, 127).unwrap();
        assert!(
            s.voices
                .iter()
                .flatten()
                .next()
                .unwrap()
                .short_loop_passthrough(22050., 2)
        );
        s.render(&mut [0.; 512], Channels::Stereo).unwrap();
        s.end_control_block();
        assert_eq!(
            s.voices.iter().flatten().count(),
            1,
            "consumed source must keep identity"
        );
        let v = s.voices.iter().flatten().next().unwrap();
        assert!(v.position >= 129.);
        assert!(v.amp.segment < RELEASE);
        let previous = (v.clock, v.position);
        s.render(&mut [], Channels::Stereo).unwrap();
        let v = s.voices.iter().flatten().next().unwrap();
        assert_eq!((v.clock, v.position), previous);
        if bend {
            s.pitch_bend(0, 0, None).unwrap();
        }
        s.begin_render_block(if bend { 256 } else { 512 });
        s.begin_control_block(if bend { 256 } else { 512 }, 0);
        assert!(
            !s.voices
                .iter()
                .flatten()
                .next()
                .unwrap()
                .short_loop_passthrough(22050., 2)
        );
        let mut out = vec![0.; if bend { 512 } else { 1024 }];
        s.render(&mut out, Channels::Stereo).unwrap();
        s.end_control_block();
        assert!(
            out.iter().all(|x| *x == 0.),
            "profile exit must not restart a consumed source"
        );
        assert_eq!(
            s.voices.iter().flatten().next().unwrap().position,
            previous.1
        );
        s.note_off(0, 60).unwrap();
        s.render(&mut [0.; 512], Channels::Stereo).unwrap();
        assert_eq!(s.voices.iter().flatten().count(), 0);
    }
}
#[test]
fn consumed_short_loop_identity_receives_pending_off_before_new_same_key() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-short-loops/loop2.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.enable_dm_coefficients();
    s.band(&b).unwrap();
    s.begin_render_block(256);
    s.begin_control_block(256, 0);
    s.note_on(0, 60, 127).unwrap();
    s.render(&mut [0.; 512], Channels::Stereo).unwrap();
    s.end_control_block();
    assert_eq!(
        s.voices.iter().flatten().count(),
        1,
        "first consumed voice survives until musical off"
    );
    s.begin_render_block(256);
    s.begin_control_block(256, 0);
    s.note_on(0, 60, 127).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 2);
    s.begin_note_off_preview();
    s.preview_note_off(0, 60, 300);
    s.end_note_off_preview();
    let latest = s
        .voices
        .iter()
        .flatten()
        .max_by_key(|v| v.play_index)
        .unwrap();
    assert!(!latest.off_previewed);
    assert!(latest.release.is_none());
    s.render(&mut [0.; 88], Channels::Stereo).unwrap();
    s.note_off(0, 60).unwrap();
    let latest = s
        .voices
        .iter()
        .flatten()
        .max_by_key(|v| v.play_index)
        .unwrap();
    assert!(latest.amp.segment < RELEASE);
    assert!(latest.release.is_none());
    let mut out = [0.; 64];
    s.render(&mut out, Channels::Stereo).unwrap();
    assert!(out.iter().any(|x| *x != 0.));
    assert_eq!(s.voices.iter().flatten().count(), 1);
}

#[test]
fn consumed_short_loop_empty_after_off_preserves_state_until_next_samples() {
    let b = band_from_bytes(
        include_bytes!("../../fixtures/synthetic/dm-short-loops/loop2.dls"),
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.enable_dm_coefficients();
    s.band(&b).unwrap();
    s.begin_render_block(256);
    s.begin_control_block(256, 0);
    s.note_on(0, 60, 127).unwrap();
    s.render(&mut [0.; 512], Channels::Stereo).unwrap();
    s.end_control_block();
    s.note_off(0, 60).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 1);
    let v = s.voices.iter().flatten().next().unwrap();
    let before = (v.clock, v.position, v.amp.segment);
    s.render(&mut [], Channels::Stereo).unwrap();
    assert_eq!(
        s.voices.iter().flatten().count(),
        1,
        "empty render cannot retire consumed identity"
    );
    let v = s.voices.iter().flatten().next().unwrap();
    assert_eq!(before, (v.clock, v.position, v.amp.segment));
    s.render(&mut [0.; 512], Channels::Stereo).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 0);
}

#[test]
fn short_loop_guard_uses_authored_sustain_after_runtime_normalization() {
    let mut dls = include_bytes!("../../fixtures/synthetic/dm-short-loops/loop2.dls").to_vec();
    let mut connection = vec![0, 0, 0, 0, 0x0a, 0x02, 0, 0];
    connection.extend_from_slice(&(1000i32 << 16).to_le_bytes());
    let matches: Vec<_> = dls
        .windows(connection.len())
        .enumerate()
        .filter_map(|(i, v)| (v == connection).then_some(i))
        .collect();
    assert_eq!(matches.len(), 1);
    dls[matches[0] + 8..matches[0] + 12].copy_from_slice(&(850i32 << 16).to_le_bytes());
    let b = band_from_bytes(
        &dls,
        include_bytes!("../../fixtures/synthetic/original.bnd"),
    );
    let mut s = Synth::new(22050, 16, 16).unwrap();
    s.enable_dm_coefficients();
    s.band(&b).unwrap();
    s.begin_render_block(256);
    s.begin_control_block(256, 0);
    s.note_on(0, 60, 127).unwrap();
    let voice = s.voices.iter().flatten().next().unwrap();
    assert_eq!(voice.dm_sustain_units, Some(150));
    assert_eq!(voice.amp.parameters.sustain, 1.);
    assert!(voice.region.amp.sustain < 1.);
    assert!(
        !voice.short_loop_passthrough(22050., 2),
        "authored reduced sustain must not use the full-sustain short-loop path"
    );
}

// Private voice-state test: replacing a pending note-off preview on an
// authored-envelope voice.
fn authored_eg_preview_voice() -> Voice {
    let file = crate::DlsFile::parse(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/synthetic/dm_authored_eg/tone.dls"
    )))
    .unwrap();
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = Arc::new(PreparedPreset::from_dls(&file, &samples, 0).unwrap());
    let mut v = Voice::new(
        preset.regions[0].clone(),
        preset,
        0,
        0,
        60,
        127,
        0,
        Controls::default(),
        0.,
        22050.,
        true,
        true,
    );
    let bias = 1;
    for count in include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/synthetic/dm_authored_eg/callers.txt"
    ))
    .split_whitespace()
    .map(|n| n.parse::<u64>().unwrap())
    {
        if v.clock == 8242 {
            break;
        }
        assert!(v.clock + count <= 8242);
        v.begin_bend_span(v.clock, v.clock + count, count);
        v.begin_pan(count, 22050., bias, 0, count, v.clock + count);
        let controls = v.controls;
        assert!(v.render(&mut vec![0.; count as usize * 2], 2, 22050., controls));
    }
    assert_eq!(v.clock, 8242);
    v.begin_bend_span(8242, 8434, 192);
    v.begin_pan(192, 22050., bias, 0, 192, 8434);
    v
}
pub(super) fn assert_authored_eg_preview_replacement() {
    {
        for replacement in [Some(8435), Some(8241), None] {
            let v = authored_eg_preview_voice();
            let ordinary = v.decay_target_db;
            let clock = (
                v.clock,
                v.pan_position,
                v.pan_duration,
                v.pan_bias,
                v.pan_continuation,
            );
            let emitted = (
                v.pan_left,
                v.pan_right,
                v.pan_mono,
                v.pan_from,
                v.ramp_raw_from,
            );
            let envelope = format!("{:?}", v.amp);
            let mut synth = Synth::new(22050, 4, 1).unwrap();
            synth.voices[0] = Some(v);
            synth.begin_note_off_preview();
            synth.preview_note_off(0, 60, 8298);
            synth.end_note_off_preview();
            assert_eq!(
                synth.voices[0].as_ref().unwrap().pending_decay_off,
                Some(8298)
            );
            synth.begin_note_off_preview();
            if let Some(at) = replacement {
                synth.preview_note_off(0, 60, at);
            }
            synth.end_note_off_preview();
            let v = synth.voices[0].as_mut().unwrap();
            assert!(
                v.pending_decay_off.is_none(),
                "stale pending-off horizon survived replacement"
            );
            assert_eq!(v.decay_target_db, ordinary);
            assert_eq!(
                (
                    v.clock,
                    v.pan_position,
                    v.pan_duration,
                    v.pan_bias,
                    v.pan_continuation
                ),
                clock
            );
            assert_eq!(
                (
                    v.pan_left,
                    v.pan_right,
                    v.pan_mono,
                    v.pan_from,
                    v.ramp_raw_from
                ),
                emitted
            );
            assert_eq!(format!("{:?}", v.amp), envelope);
            assert!(v.decay.is_some() && v.release.is_none() && v.dm_eg_owned);
            let controls = v.controls;
            assert!(v.render(&mut [], 2, 22050., controls));
            assert_eq!(v.clock, clock.0);
        }
    }
}
#[test]
fn owned_decay_preview_replacement_clears_stale_horizon() {
    assert_authored_eg_preview_replacement();
}

// Builds a voice from the authored-envelope tone with an optional extra route.
fn authored_eg_voice(route: Option<crate::formats::Connection>, immediate: bool) -> Voice {
    let mut file = crate::DlsFile::parse(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixtures/synthetic/dm_authored_eg/tone.dls"
    )))
    .unwrap();
    if immediate {
        let instrument = &mut file.instruments[0];
        for art in instrument
            .articulators
            .iter_mut()
            .chain(instrument.regions[0].articulators.iter_mut())
        {
            for c in &mut art.connections {
                if matches!(c.destination, 0x206 | 0x207) {
                    c.scale = i32::MIN;
                }
            }
        }
    }
    if let Some(c) = route {
        let instrument = &mut file.instruments[0];
        let arts = if instrument.regions[0].articulators.is_empty() {
            &mut instrument.articulators
        } else {
            &mut instrument.regions[0].articulators
        };
        assert!(!arts.is_empty());
        arts.last_mut().unwrap().connections.push(c);
    }
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = Arc::new(PreparedPreset::from_dls(&file, &samples, 0).unwrap());
    Voice::new(
        preset.regions[0].clone(),
        preset,
        0,
        0,
        60,
        127,
        0,
        Controls::default(),
        0.,
        22050.,
        true,
        true,
    )
}
fn pitch_route(
    source: u16,
    control: u16,
    scale: i32,
    transform: u16,
) -> crate::formats::Connection {
    crate::formats::Connection {
        source,
        control,
        destination: 3,
        scale,
        transform,
    }
}

#[test]
fn authored_eg_excludes_dynamic_pitch_routes_without_changing_immediate_sustain() {
    {
        let pure = authored_eg_voice(None, false);
        assert!(pure.dm_eg_owned && pure.dm_decay_duration.is_some());
        for source in [0, 3] {
            let v = authored_eg_voice(Some(pitch_route(source, 0, 350 << 16, 0)), false);
            assert!(v.region.dm_decay_connections && v.dm_eg_owned);
        }
        for source in [1, 5, 9] {
            for control in [0, 0x81] {
                for scale in [0, 350 << 16] {
                    for transform in [0, 1] {
                        let v = authored_eg_voice(
                            Some(pitch_route(source, control, scale, transform)),
                            false,
                        );
                        assert!(!v.region.dm_decay_connections && !v.dm_eg_owned);
                        assert!(v.dm_sustain_units.is_none());
                    }
                }
            }
            let v = authored_eg_voice(Some(pitch_route(source, 0x81, 350 << 16, 0)), true);
            assert!(!v.dm_eg_owned);
            assert_eq!(v.dm_sustain_units, Some(299));
        }
    }
}

// Voice whose first-caller note-off can cross the attack->decay boundary.
fn cross_stage_voice() -> Voice {
    let file = crate::DlsFile::parse(include_bytes!(
        "../../fixtures/synthetic/dm_cross_stage_eg/tone.dls"
    ))
    .unwrap();
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = Arc::new(PreparedPreset::from_dls(&file, &samples, 0).unwrap());
    let mut v = Voice::new(
        preset.regions[0].clone(),
        preset,
        0,
        0,
        60,
        127,
        0,
        Controls::default(),
        0.,
        22050.,
        true,
        true,
    );
    v.begin_bend_span(0, 128, 128);
    v.begin_pan(128, 22050., 1, 0, 128, 128);
    v
}
fn cross_stage_consume(v: &mut Voice, frames: u64) -> bool {
    let controls = v.controls;
    let mut audio = vec![0.; frames as usize * 2];
    let alive = v.render(&mut audio, 2, 22050., controls);
    assert!(audio.iter().all(|v| v.is_finite()));
    alive
}
fn cross_stage_retirement(v: &mut Voice) {
    for _ in 0..300 {
        let count = if v.clock < 128 { 128 - v.clock } else { 192 };
        if v.clock >= 128 {
            v.begin_bend_span(v.clock, v.clock + count, count);
            v.begin_pan(count, 22050., 1, 0, count, v.clock + count);
        }
        if !cross_stage_consume(v, count) {
            return;
        }
    }
    panic!("actual-off voice did not retire in bounded state test");
}
#[test]
fn cross_stage_actual_off_preserves_span_and_retires() {
    {
        for off in [42, 43, 44, 100, 127, 128] {
            let mut v = cross_stage_voice();
            v.plan_note_off(off, 22050.);
            let before = (v.clock, v.pan_position, v.pan_duration, v.pending_decay_off);
            assert!(cross_stage_consume(&mut v, 0));
            assert_eq!(
                before,
                (v.clock, v.pan_position, v.pan_duration, v.pending_decay_off)
            );
            assert!(cross_stage_consume(&mut v, off));
            if off == 128 {
                v.snap_pan();
                v.begin_bend_span(128, 320, 192);
                v.begin_pan(192, 22050., 1, 0, 192, 320);
            }
            let clock = (
                v.pan_from,
                v.ramp_raw_from,
                v.pan_position,
                v.pan_duration,
                v.pan_bias,
                v.pan_continuation,
            );
            v.end(22050., false);
            assert_eq!(v.amp.segment, RELEASE);
            assert!(!v.dm_eg_owned);
            if off == 43 {
                // An off at the attack boundary releases from the completed attack.
                assert_eq!(v.release.unwrap().at, off);
                assert_eq!(v.release.unwrap().first_boundary, 172);
                assert_eq!(v.release_span_end, 87);
                assert_eq!(v.release_step_frames, 44);
                assert_eq!((v.pan_position, v.pan_duration), (0, 44));
                assert!(v.decay_carry_db.is_none());
            } else if off == 44 {
                // Retarget the consumed decay anchor to its actual release slice.
                assert_eq!(v.release.unwrap().first_boundary, 173);
                assert_eq!(v.release_span_end, 88);
                assert_eq!(v.release_step_frames, 44);
                let mut expected = clock;
                expected.3 = 45;
                assert_eq!(
                    expected,
                    (
                        v.pan_from,
                        v.ramp_raw_from,
                        v.pan_position,
                        v.pan_duration,
                        v.pan_bias,
                        v.pan_continuation
                    )
                );
            } else if [100, 127].contains(&off) {
                assert_eq!(v.release.unwrap().first_boundary, off + 128 + 1);
                assert_eq!(v.release_span_end, 128);
                assert_eq!(
                    clock,
                    (
                        v.pan_from,
                        v.ramp_raw_from,
                        v.pan_position,
                        v.pan_duration,
                        v.pan_bias,
                        v.pan_continuation
                    )
                );
            } else if off == 42 {
                // An off before the attack boundary releases at the off frame.
                assert_eq!(v.release.unwrap().at, off);
                assert_eq!(v.release_span_end, off + 1);
                assert_eq!(v.release_step_frames, off + 1);
                assert!(v.decay_carry_db.is_none());
            } else {
                assert_eq!(v.release.unwrap().first_boundary, 320);
            }
            let installed = v
                .release
                .map(|r| (r.at, r.duration, r.first_boundary, r.initial_units));
            v.end(22050., false);
            assert_eq!(
                installed,
                v.release
                    .map(|r| (r.at, r.duration, r.first_boundary, r.initial_units))
            );
            cross_stage_retirement(&mut v);
        }
    }
}
#[test]
fn cross_stage_preview_replacement_and_empty_calls() {
    {
        for replacement in [None, Some(43), Some(100), Some(129)] {
            let v = cross_stage_voice();
            let mut s = Synth::new(22050, 4, 1).unwrap();
            s.voices[0] = Some(v);
            s.begin_note_off_preview();
            s.preview_note_off(0, 60, 100);
            s.end_note_off_preview();
            assert_eq!(s.voices[0].as_ref().unwrap().pending_decay_off, Some(100));
            s.begin_note_off_preview();
            if let Some(at) = replacement {
                s.preview_note_off(0, 60, at);
            }
            s.end_note_off_preview();
            let v = s.voices[0].as_mut().unwrap();
            assert_eq!(v.pending_decay_off, replacement.filter(|at| *at <= 128));
            assert!(v.release.is_none());
            assert!(v.attack.is_some());
            let state = (v.clock, v.pan_position, v.pan_duration, v.pending_decay_off);
            assert!(cross_stage_consume(v, 0));
            assert_eq!(
                state,
                (v.clock, v.pan_position, v.pan_duration, v.pending_decay_off)
            );
        }
    }
}
#[test]
fn cross_stage_request_after_attack_boundary_keeps_horizon() {
    {
        let mut v = cross_stage_voice();
        assert!(cross_stage_consume(&mut v, 43));
        assert!(v.attack.is_some());
        assert!(v.decay.is_none());
        v.plan_note_off(100, 22050.);
        assert_eq!(v.pending_decay_off, Some(100));
        assert!(v.release.is_none());
        assert!(cross_stage_consume(&mut v, 57));
        assert!(v.decay.is_some());
        v.end(22050., false);
        assert_eq!(v.release.unwrap().first_boundary, 229);
        assert!(!v.dm_eg_owned);
        cross_stage_retirement(&mut v);
    }
}
#[test]
fn cross_stage_installed_release_survives_unsupported_changes() {
    {
        let mut v = cross_stage_voice();
        v.plan_note_off(100, 22050.);
        assert!(cross_stage_consume(&mut v, 100));
        v.end(22050., false);
        let r = v.release.unwrap();
        for bend in [8193, 4096, 8192] {
            v.set_pitch(bend, 22050.);
            for gain in [0., 64. / 127., 1.] {
                let mut c = v.controls;
                c.expression = gain;
                c.volume = gain;
                c.pan = if gain == 0. { 0. } else { 1. };
                c.update_gain();
                v.set_controls(c);
                assert!(cross_stage_consume(&mut v, 0));
            }
            v.begin_bend_span(v.clock, v.clock + 17, 17);
            v.begin_pan(17, 22050., 1, 0, 17, v.clock + 17);
            assert!(cross_stage_consume(&mut v, 17));
            let next = v.release.unwrap();
            assert_eq!(
                (next.at, next.duration, next.initial_units),
                (r.at, r.duration, r.initial_units)
            );
            assert!(!v.dm_eg_owned);
            assert_eq!(v.amp.segment, RELEASE);
        }
        cross_stage_retirement(&mut v);
    }
}
#[test]
fn cross_stage_same_key_and_quick_stop_keep_actual_identity() {
    {
        let mut s = Synth::new(22050, 4, 1).unwrap();
        for slot in 0..2 {
            let mut v = cross_stage_voice();
            v.play_index = slot as u64;
            v.plan_note_off(100, 22050.);
            assert!(cross_stage_consume(&mut v, 100));
            s.voices[slot] = Some(v);
        }
        s.note_off(0, 60).unwrap();
        assert_eq!(s.voices[0].as_ref().unwrap().amp.segment, RELEASE);
        assert!(s.voices[1].as_ref().unwrap().amp.segment < RELEASE);
        s.note_off(0, 60).unwrap();
        assert_eq!(s.voices[1].as_ref().unwrap().amp.segment, RELEASE);
        for slot in 0..2 {
            cross_stage_retirement(s.voices[slot].as_mut().unwrap());
        }
        let mut v = cross_stage_voice();
        v.plan_note_off(100, 22050.);
        assert!(cross_stage_consume(&mut v, 16));
        v.end(22050., true);
        assert!(v.pending_decay_off.is_none());
        assert_eq!(v.amp.segment, RELEASE);
        assert!(!v.dm_eg_owned);
        cross_stage_retirement(&mut v);
    }
}

// Expectations are the retirements measured on the original synthesizer port
// at its default of 32 voices (tools/music_fidelity/check_polyphony.py).
#[test]
fn voice_limit_retires_voices_like_the_original_port() {
    fn limited() -> Synth {
        let one = band();
        let source = &one.instruments[0];
        let on = |channel| {
            let mut assignment = source.assignment.clone();
            assignment.channel = channel;
            PreparedInstrument {
                assignment,
                collection: source.collection.clone(),
                selection: PresetSelection::Exact(source.selection.candidate().unwrap().clone()),
            }
        };
        let two = Arc::new(PreparedBand {
            instruments: vec![on(0), on(15)],
            file: one.file.clone(),
        });
        let mut synth = Synth::new(22050, 64, 16).unwrap();
        synth.band(&two).unwrap();
        synth
    }
    fn retired(synth: &Synth) -> Vec<(u32, u8)> {
        let mut out = synth
            .voices
            .iter()
            .flatten()
            .filter(|v| v.stolen.is_some())
            .map(|v| (v.channel, v.midi_note))
            .collect::<Vec<_>>();
        out.sort_unstable();
        out
    }
    // One channel: the voice started earliest goes, whatever its velocity.
    let mut s = limited();
    for key in 60..92 {
        s.note_on(0, key, if key < 76 { 127 } else { 40 }).unwrap();
    }
    assert!(retired(&s).is_empty());
    s.note_on(0, 92, 100).unwrap();
    s.note_on(0, 93, 100).unwrap();
    assert_eq!(retired(&s), [(0, 60), (0, 61)]);

    // A note outranked by every sounding voice retires itself.
    let mut s = limited();
    for key in 60..92 {
        s.note_on(0, key, 100).unwrap();
    }
    s.note_on(15, 92, 100).unwrap();
    assert_eq!(retired(&s), [(15, 92)]);

    // The lowest-priority channel loses its earliest voice first, even to newer
    // notes of its own channel and although the other channel's voices are older.
    let mut s = limited();
    for key in 60..76 {
        s.note_on(0, key, 100).unwrap();
    }
    for key in 76..92 {
        s.note_on(15, key, 100).unwrap();
    }
    s.note_on(0, 92, 100).unwrap();
    s.note_on(15, 94, 100).unwrap();
    assert_eq!(retired(&s), [(15, 76), (15, 77)]);

    // Within one priority a released voice goes before a held one, and the voice
    // released earliest first, not the one started earliest.
    let mut s = limited();
    for key in 60..92 {
        s.note_on(0, key, 100).unwrap();
    }
    for key in (80..92).rev() {
        s.note_off(0, key).unwrap();
    }
    s.note_on(0, 92, 100).unwrap();
    s.note_on(0, 93, 100).unwrap();
    assert_eq!(retired(&s), [(0, 90), (0, 91)]);

    // Channel priority outweighs the release state.
    let mut s = limited();
    for key in 60..76 {
        s.note_on(0, key, 100).unwrap();
        s.note_off(0, key).unwrap();
    }
    for key in 76..92 {
        s.note_on(15, key, 100).unwrap();
    }
    s.note_on(0, 92, 100).unwrap();
    assert_eq!(retired(&s), [(15, 76)]);

    // A retired voice plays on at full level to the end of the next 20 ms
    // period, fades out over the following one and then frees its slot.
    let mut s = limited();
    for key in 60..92 {
        s.note_on(0, key, 100).unwrap();
    }
    let mut block = vec![0f32; 2 * 200];
    s.render(&mut block, Channels::Stereo).unwrap();
    s.note_on(0, 92, 100).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 33);
    let victim = s.voices.iter().flatten().find(|v| v.stolen.is_some());
    assert_eq!(victim.unwrap().stolen, Some((882, 1323)));
    let mut block = vec![0f32; 2 * 1122];
    s.render(&mut block, Channels::Stereo).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 33);
    let mut block = vec![0f32; 2];
    s.render(&mut block, Channels::Stereo).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 32);
    assert!(retired(&s).is_empty());

    // A released voice gives up its place after five sixths of its release
    // time (here 6 s), so the 33rd note then retires nothing.
    let mut file = DlsFile::parse(include_bytes!("../../fixtures/synthetic/original.dls")).unwrap();
    file.instruments[0].articulators = vec![crate::formats::Articulator {
        level: 1,
        connections: vec![crate::formats::Connection {
            source: 0,
            control: 0,
            destination: 0x0209,
            transform: 0,
            scale: (1200. * 6f64.log2() * 65536.) as i32,
        }],
    }];
    let samples = file
        .waves
        .iter()
        .map(|w| Arc::<[f32]>::from(w.decode().unwrap()))
        .collect::<Vec<_>>();
    let preset = Arc::new(PreparedPreset::from_dls(&file, &samples, 0).unwrap());
    let collection = Arc::new(PreparedDls { file, samples });
    let one = band();
    let slow = Arc::new(PreparedBand {
        instruments: vec![PreparedInstrument {
            assignment: one.instruments[0].assignment.clone(),
            collection,
            selection: PresetSelection::Exact(preset),
        }],
        file: one.file.clone(),
    });
    let channel = one.instruments[0].assignment.channel;
    let mut s = Synth::new(22050, 64, 16).unwrap();
    s.band(&slow).unwrap();
    for key in 60..92 {
        s.note_on(channel, key, 100).unwrap();
    }
    for key in 60..92 {
        s.note_off(channel, key).unwrap();
    }
    let mut block = vec![0f32; 2 * 1050];
    for _ in 0..104 {
        s.render(&mut block, Channels::Stereo).unwrap();
    }
    assert_eq!(s.voices.iter().flatten().count(), 32);
    s.render(&mut block, Channels::Stereo).unwrap();
    s.render(&mut block, Channels::Stereo).unwrap();
    s.note_on(channel, 92, 100).unwrap();
    assert_eq!(s.voices.iter().flatten().count(), 1);
    assert!(retired(&s).is_empty());
}
