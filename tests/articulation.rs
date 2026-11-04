//! Original, programmatically generated DLS fixtures. Playback uses the packaged
//! synthetic segment/style and a generated looping triangle, with no game assets.
use dmusic::formats::{Articulator, DlsFile};
use dmusic::{Channels, Loader, MemoryResolver, ParseErrorKind, ParseLimits, Performance, Timing};

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut bytes = id.to_vec();
    bytes.extend((data.len() as u32).to_le_bytes());
    bytes.extend(data);
    if !data.len().is_multiple_of(2) {
        bytes.push(0);
    }
    bytes
}

fn list(form: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
    container(b"LIST", form, children)
}

fn container(id: &[u8; 4], form: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
    let mut data = form.to_vec();
    data.extend(children.iter().flatten());
    chunk(id, &data)
}

fn dwords(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn art(level: u8, pan: Option<i32>) -> Vec<u8> {
    let mut data = dwords(&[8, u32::from(pan.is_some())]);
    if let Some(pan) = pan {
        for word in [0u16, 0, 4, 0] {
            data.extend(word.to_le_bytes());
        }
        data.extend((pan * 65536).to_le_bytes());
    }
    chunk(if level == 1 { b"art1" } else { b"art2" }, &data)
}

fn arts(level: u8, pans: &[Option<i32>]) -> Vec<u8> {
    list(
        if level == 1 { b"lart" } else { b"lar2" },
        &pans.iter().map(|pan| art(level, *pan)).collect::<Vec<_>>(),
    )
}

fn dls(instrument_arts: &[Vec<u8>], region_arts: &[Vec<u8>]) -> Vec<u8> {
    // Keep the identity referenced by the packaged synthetic segment/style.
    let original = DlsFile::parse(include_bytes!("../fixtures/synthetic/original.dls")).unwrap();
    let mut region = vec![chunk(
        b"rgnh",
        &[0u16, 127, 0, 127, 0, 0]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )];
    region.push(chunk(b"wlnk", &[0; 12]));
    let mut sample = 20u32.to_le_bytes().to_vec();
    sample.extend(60u16.to_le_bytes());
    sample.extend(0i16.to_le_bytes());
    sample.extend(dwords(&[0, 0, 1, 16, 0, 0, 256]));
    region.push(chunk(b"wsmp", &sample));
    region.extend_from_slice(region_arts);
    let mut instrument = vec![
        chunk(
            b"insh",
            &dwords(&[
                1,
                original.instruments[0].bank,
                original.instruments[0].patch,
            ]),
        ),
        list(
            b"INFO",
            &[chunk(b"INAM", b"Synthetic articulation instrument\0")],
        ),
        list(b"lrgn", &[list(b"rgn ", &region)]),
    ];
    instrument.extend_from_slice(instrument_arts);
    let mut format = vec![];
    format.extend(1u16.to_le_bytes());
    format.extend(1u16.to_le_bytes());
    format.extend(dwords(&[22050, 44100]));
    format.extend(2u16.to_le_bytes());
    format.extend(16u16.to_le_bytes());
    let triangle = (0..256)
        .flat_map(|i| {
            let value = if i < 128 {
                -12000 + i * 187
            } else {
                12000 - (i - 128) * 187
            };
            (value as i16).to_le_bytes()
        })
        .collect::<Vec<_>>();
    container(
        b"RIFF",
        b"DLS ",
        &[
            chunk(b"dlid", &original.metadata.guid.unwrap().to_bytes_le()),
            chunk(b"colh", &dwords(&[1])),
            chunk(b"ptbl", &dwords(&[8, 1, 0])),
            list(b"lins", &[list(b"ins ", &instrument)]),
            list(
                b"wvpl",
                &[list(
                    b"wave",
                    &[
                        list(b"INFO", &[chunk(b"INAM", b"Synthetic triangle\0")]),
                        chunk(b"fmt ", &format),
                        chunk(b"data", &triangle),
                    ],
                )],
            ),
        ],
    )
}

#[test]
fn instrument_and_region_selection_matches_reference_count_sensitive_precedence() {
    let cases = [
        (
            "first lart wins",
            vec![arts(1, &[Some(-500)]), arts(1, &[Some(500)])],
            1,
            vec![Some(-500)],
        ),
        (
            "empty lart permits lart",
            vec![arts(1, &[]), arts(1, &[Some(500)])],
            1,
            vec![Some(500)],
        ),
        (
            "lar2 replaces lart",
            vec![arts(1, &[Some(-500)]), arts(2, &[Some(500)])],
            2,
            vec![Some(500)],
        ),
        (
            "lart cannot replace lar2",
            vec![arts(2, &[Some(-500)]), arts(1, &[Some(500)])],
            2,
            vec![Some(-500)],
        ),
        (
            "last lar2 wins",
            vec![arts(2, &[Some(-500)]), arts(2, &[Some(500)])],
            2,
            vec![Some(500)],
        ),
        (
            "empty lar2 permits lart",
            vec![arts(2, &[]), arts(1, &[Some(500)])],
            1,
            vec![Some(500)],
        ),
        (
            "empty lar2 clears lart",
            vec![arts(1, &[Some(-500)]), arts(2, &[])],
            0,
            vec![],
        ),
        (
            "empty lar2 clears lar2 and permits lart",
            vec![arts(2, &[Some(-500)]), arts(2, &[]), arts(1, &[Some(500)])],
            1,
            vec![Some(500)],
        ),
        (
            "zero-connection articulator still blocks lart",
            vec![arts(1, &[None]), arts(1, &[Some(500)])],
            1,
            vec![None],
        ),
        (
            "all articulators in first list retained",
            vec![arts(1, &[Some(-500), Some(200)]), arts(1, &[Some(500)])],
            1,
            vec![Some(-500), Some(200)],
        ),
    ];
    for (name, lists, level, pans) in cases {
        for region_scope in [false, true] {
            let bytes = if region_scope {
                dls(&[], &lists)
            } else {
                dls(&lists, &[])
            };
            let file = DlsFile::parse(&bytes).unwrap();
            let selected: &[Articulator] = if region_scope {
                &file.instruments[0].regions[0].articulators
            } else {
                &file.instruments[0].articulators
            };
            assert_eq!(selected.len(), pans.len(), "{name}, region={region_scope}");
            for (art, pan) in selected.iter().zip(pans.iter()) {
                assert_eq!(art.level, level, "{name}");
                assert_eq!(art.connections.len(), usize::from(pan.is_some()), "{name}");
                if let Some(pan) = pan {
                    assert_eq!(art.connections[0].scale, pan * 65536, "{name}");
                }
            }
        }
    }
}

fn energies(instrument: &[Vec<u8>], region: &[Vec<u8>]) -> (f64, f64) {
    let mut resolver = MemoryResolver::new();
    resolver.insert(
        "original.sgt",
        include_bytes!("../fixtures/synthetic/original.sgt").to_vec(),
    );
    resolver.insert(
        "original.sty",
        include_bytes!("../fixtures/synthetic/original.sty").to_vec(),
    );
    resolver.insert("original.dls", dls(instrument, region));
    let mut loader = Loader::new();
    loader.add_resolver(resolver);
    let segment = loader.load_segment("original.sgt").unwrap();
    let mut performance = Performance::builder()
        .sample_rate(48000)
        .channels(Channels::Stereo)
        .seed(0)
        .build()
        .unwrap();
    performance.play(segment, Timing::Instant).unwrap();
    let mut output = vec![0.; 48000];
    performance.render(&mut output).unwrap();
    assert!(output.iter().all(|value| value.is_finite()));
    output
        .as_chunks::<2>()
        .0
        .iter()
        .fold((0., 0.), |(left, right), frame| {
            (
                left + f64::from(frame[0]).powi(2),
                right + f64::from(frame[1]).powi(2),
            )
        })
}

#[test]
fn repeated_lart_and_empty_lar2_have_reference_pan_in_public_playback() {
    for region_scope in [false, true] {
        for (lists, rightward) in [
            (vec![arts(1, &[Some(-500)]), arts(1, &[Some(500)])], false),
            (vec![arts(2, &[]), arts(1, &[Some(500)])], true),
        ] {
            let (left, right) = if region_scope {
                energies(&[], &lists)
            } else {
                energies(&lists, &[])
            };
            let (dominant, quiet) = if rightward {
                (right, left)
            } else {
                (left, right)
            };
            assert!(
                dominant > 1. && dominant > quiet * 100.,
                "region={region_scope}, left={left}, right={right}"
            );
        }
    }
}

#[test]
fn empty_region_lar2_inherits_instrument_until_a_later_lart_supplies_articulation() {
    let instrument = [arts(1, &[Some(-500)])];
    for before_empty in [
        vec![],
        vec![arts(1, &[Some(500)])],
        vec![arts(2, &[Some(500)])],
    ] {
        let mut region = before_empty;
        region.push(arts(2, &[]));
        let file = DlsFile::parse(&dls(&instrument, &region)).unwrap();
        assert!(file.instruments[0].regions[0].articulators.is_empty());
        let (left, right) = energies(&instrument, &region);
        assert!(
            left > 1. && left > right * 100.,
            "left={left}, right={right}"
        );
        region.push(arts(1, &[Some(500)]));
        let (left, right) = energies(&instrument, &region);
        assert!(
            right > 1. && right > left * 100.,
            "left={left}, right={right}"
        );
    }
}

#[test]
fn selected_articulation_lists_still_validate_headers_connections_and_limits() {
    let malformed = [
        chunk(b"art1", &dwords(&[4, 0])),
        chunk(b"art1", &dwords(&[8, 1])),
        chunk(b"art1", &dwords(&[u32::MAX, 0])),
    ];
    for art in malformed {
        for region_scope in [false, true] {
            // Empty lar2 must reopen lart selection without bypassing validation.
            let lists = [arts(2, &[]), list(b"lart", std::slice::from_ref(&art))];
            let bytes = if region_scope {
                dls(&[], &lists)
            } else {
                dls(&lists, &[])
            };
            assert!(DlsFile::parse(&bytes).is_err());
            // A replacing lar2 must also validate its accepted child payload.
            let lists = [
                arts(1, &[Some(-500)]),
                list(b"lar2", std::slice::from_ref(&art)),
            ];
            let bytes = if region_scope {
                dls(&[], &lists)
            } else {
                dls(&lists, &[])
            };
            assert!(DlsFile::parse(&bytes).is_err());
        }
    }
    let bytes = dls(&[arts(2, &[]), arts(1, &[Some(-500), Some(500)])], &[]);
    let limits = ParseLimits {
        max_records: 1,
        ..ParseLimits::default()
    };
    let error = DlsFile::parse_with_limits(&bytes, "articulation limits", limits).unwrap_err();
    assert!(matches!(error.kind, ParseErrorKind::LimitExceeded { .. }));
}
