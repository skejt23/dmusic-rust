use dmusic::{BandFile, DlsFile, ParseLimits, SegmentFile, StyleFile};

fn random(state: &mut u64) -> u32 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*state >> 32) as u32
}

fn parse_each(bytes: &[u8]) {
    let limits = ParseLimits {
        max_file_bytes: 8192,
        max_chunk_bytes: 8192,
        max_chunks: 64,
        max_depth: 8,
        max_records: 64,
        max_string_bytes: 512,
        max_decoded_bytes: 8192,
    };
    let _ = SegmentFile::parse_with_limits(bytes, "arbitrary segment", limits.clone());
    let _ = StyleFile::parse_with_limits(bytes, "arbitrary style", limits.clone());
    let _ = BandFile::parse_with_limits(bytes, "arbitrary band", limits.clone());
    if let Ok(collection) = DlsFile::parse_with_limits(bytes, "arbitrary DLS", limits) {
        for wave in collection.waves {
            let _ = wave.decode();
        }
    }
}

#[test]
fn structured_and_unstructured_bounded_inputs_do_not_panic() {
    let forms = [*b"DMSG", *b"DMST", *b"DMBD", *b"DLS "];
    let ids = [
        *b"segh", *b"styh", *b"ptbl", *b"colh", *b"LIST", *b"RIFF", *b"guid", *b"vers",
    ];
    let mut state = 0x19_87_06_23u64;
    for iteration in 0..2000 {
        let length = (random(&mut state) % 256) as usize;
        let mut bytes = (0..length)
            .map(|_| random(&mut state) as u8)
            .collect::<Vec<_>>();
        if iteration % 2 == 0 {
            let mut child = Vec::new();
            child.extend(ids[iteration % ids.len()]);
            let declared = match iteration % 7 {
                0 => 0,
                1 => u32::MAX,
                _ => bytes.len() as u32,
            };
            child.extend(declared.to_le_bytes());
            child.append(&mut bytes);
            if child.len() % 2 != 0 {
                child.push(0);
            }
            bytes.extend(b"RIFF");
            bytes.extend(((child.len() + 4) as u32).to_le_bytes());
            bytes.extend(forms[iteration % forms.len()]);
            bytes.extend(child);
        }
        parse_each(&bytes);
    }
}

#[test]
fn every_original_fixture_prefix_and_small_mutation_is_bounded() {
    let fixtures: [&[u8]; 4] = [
        include_bytes!("../fixtures/synthetic/original.sgt"),
        include_bytes!("../fixtures/synthetic/original.sty"),
        include_bytes!("../fixtures/synthetic/original.dls"),
        include_bytes!("../fixtures/synthetic/original.bnd"),
    ];
    for fixture in fixtures {
        for length in 0..fixture.len() {
            parse_each(&fixture[..length]);
        }
        for offset in (0..fixture.len()).step_by(7) {
            let mut bytes = fixture.to_vec();
            bytes[offset] ^= 0xff;
            parse_each(&bytes);
        }
    }
}

/// A deterministic mutation campaign, distinct from coverage-guided fuzzing.
#[test]
#[ignore = "explicit bounded 100000-case parser and wave-decoder mutation campaign"]
fn deterministic_fixture_mutation_campaign() {
    let fixtures: [&[u8]; 8] = [
        include_bytes!("../fixtures/synthetic/original.sgt"),
        include_bytes!("../fixtures/synthetic/original.sty"),
        include_bytes!("../fixtures/synthetic/original.dls"),
        include_bytes!("../fixtures/synthetic/original.bnd"),
        include_bytes!("../fixtures/synthetic/decisions.sgt"),
        include_bytes!("../fixtures/synthetic/decisions.sty"),
        include_bytes!("../fixtures/synthetic/articulated.dls"),
        include_bytes!("../fixtures/synthetic/two-font-a.dls"),
    ];
    let seed = 0x4d_55_53_49_43_u64;
    let mut state = seed;
    for iteration in 0..100_000 {
        let source = fixtures[random(&mut state) as usize % fixtures.len()];
        let mut bytes = source.to_vec();
        match iteration % 4 {
            0 => {
                let length = random(&mut state) as usize % bytes.len();
                bytes.truncate(length);
            }
            1 => {
                for _ in 0..1 + random(&mut state) % 8 {
                    let offset = random(&mut state) as usize % bytes.len();
                    bytes[offset] ^= random(&mut state) as u8;
                }
            }
            2 => {
                let offset = random(&mut state) as usize % (bytes.len() - 4);
                let value = match iteration % 5 {
                    0 => 0,
                    1 => u32::MAX,
                    _ => random(&mut state),
                };
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            _ => {
                let offset = random(&mut state) as usize % bytes.len();
                let length = random(&mut state) as usize % (bytes.len() - offset);
                bytes.drain(offset..offset + length);
            }
        }
        assert!(
            std::panic::catch_unwind(|| parse_each(&bytes)).is_ok(),
            "mutation panic: seed {seed:#x}, case {iteration}, RNG state {state:#x}"
        );
    }
    println!(
        "Mutation campaign: 100000 cases, seed {seed:#x}, four parsers and successful wave decodes"
    );
}
