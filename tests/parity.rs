//! Public-loader regressions using synthetic fixtures.
use dmusic::{
    DlsFile, Frames, Loader, MemoryResolver, ParseContext, ParseLimits, Performance, Timing,
};

const SEGMENT: &[u8] = include_bytes!("../fixtures/synthetic/parity/control.sgt");
const STYLE: &[u8] = include_bytes!("../fixtures/synthetic/parity/control.sty");
const DLS: &[u8] = include_bytes!("../fixtures/synthetic/parity/control.dls");

fn load(segment: &[u8], style: &[u8], dls: &[u8]) -> dmusic::Segment {
    let mut files = MemoryResolver::new();
    files.insert("audit.sgt", segment);
    files.insert("audit.sty", style);
    files.insert("audit.dls", dls);
    let mut loader = Loader::new();
    loader.add_resolver(files);
    let segment = loader.load_segment("audit.sgt").unwrap();
    assert!(
        !segment.diagnostics().iter().any(|diagnostic| matches!(
            &diagnostic.kind, dmusic::DiagnosticKind::Unsupported(message)
            if message.contains("missing DLS bank")
        )),
        "exact-selection fixture must never use preset fallback: {:?}",
        segment.diagnostics()
    );
    segment
}

fn chunk(id: &[u8; 4], form: Option<[u8; 4]>, data: &[u8]) -> Vec<u8> {
    let size = data.len() + if form.is_some() { 4 } else { 0 };
    let mut out = id.to_vec();
    out.extend((size as u32).to_le_bytes());
    if let Some(form) = form {
        out.extend(form);
    }
    out.extend(data);
    if !size.is_multiple_of(2) {
        out.push(0);
    }
    out
}

// The fallback sorts ahead of the requested banks and has a different sample
// root. A missing exact match must fail both diagnostics and PCM assertions.
fn with_different_default(dls: &[u8]) -> Vec<u8> {
    let ctx = ParseContext::new("parity fixture", ParseLimits::default());
    let template = ctx.root(DLS).unwrap();
    let instruments = ctx
        .children(&template)
        .unwrap()
        .map(Result::unwrap)
        .find(|c| c.is(*b"LIST", Some(*b"lins")))
        .unwrap();
    let instrument = ctx.children(&instruments).unwrap().next().unwrap().unwrap();
    let mut default = chunk(b"LIST", Some(*b"ins "), instrument.data);
    let wsmp = default
        .windows(4)
        .position(|bytes| bytes == b"wsmp")
        .unwrap();
    default[wsmp + 12..wsmp + 14].copy_from_slice(&84u16.to_le_bytes());
    let root = ctx.root(dls).unwrap();
    let mut children = Vec::new();
    for child in ctx.children(&root).unwrap().map(Result::unwrap) {
        if child.id.0 == *b"colh" {
            let count = u32::from_le_bytes(child.data[..4].try_into().unwrap());
            children.extend(chunk(b"colh", None, &(count + 1).to_le_bytes()));
        } else if child.is(*b"LIST", Some(*b"lins")) {
            let mut data = default.clone();
            data.extend(child.data);
            children.extend(chunk(b"LIST", Some(*b"lins"), &data));
        } else {
            children.extend(chunk(
                &child.id.0,
                child.form.map(|form| form.0),
                child.data,
            ));
        }
    }
    let out = chunk(b"RIFF", Some(*b"DLS "), &children);
    let parsed = DlsFile::parse(&out).unwrap();
    assert_eq!(parsed.instruments[0].bank, 0);
    assert_eq!(parsed.instruments[0].patch, 0);
    out
}

fn with_bank(bytes: &[u8], bank: u32) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    let bins = bytes.windows(4).position(|v| v == b"bins").unwrap();
    bytes[bins + 8..bins + 12].copy_from_slice(&(bank << 8).to_le_bytes());
    bytes
}

fn default_audio() -> Vec<f32> {
    let mut default = DLS.to_vec();
    let wsmp = default.windows(4).position(|v| v == b"wsmp").unwrap();
    default[wsmp + 12..wsmp + 14].copy_from_slice(&84u16.to_le_bytes());
    audio(load(SEGMENT, STYLE, &default))
}

fn audio(segment: dmusic::Segment) -> Vec<f32> {
    let mut p = Performance::builder()
        .sample_rate(48000)
        .scripted_rng(vec![0; 128])
        .build()
        .unwrap();
    p.play(segment, Timing::Instant).unwrap();
    let mut output = vec![0.; 16000];
    for block in output.chunks_mut(512) {
        p.render(block).unwrap();
    }
    assert!(output.iter().any(|v| *v != 0.));
    output
}

#[test]
fn loader_playback_selects_first_duplicate_converted_preset() {
    let baseline = audio(load(SEGMENT, STYLE, DLS));
    let duplicate = include_bytes!("../fixtures/synthetic/parity/duplicate.dls");
    assert_eq!(audio(load(SEGMENT, STYLE, duplicate)), baseline);
    // Confirm that the alternate root actually produces different sound.
    let mut alternate = DLS.to_vec();
    let wsmp = alternate.windows(4).position(|v| v == b"wsmp").unwrap();
    alternate[wsmp + 12..wsmp + 14].copy_from_slice(&72u16.to_le_bytes());
    assert_ne!(audio(load(SEGMENT, STYLE, &alternate)), baseline);
}

#[test]
fn drum_flag_maps_to_bank_128_without_aliasing_melodic_bank_zero() {
    let baseline = audio(load(SEGMENT, STYLE, DLS));
    assert_ne!(default_audio(), baseline);
    assert_eq!(
        audio(load(
            SEGMENT,
            STYLE,
            include_bytes!("../fixtures/synthetic/parity/drum-collision.dls")
        )),
        baseline
    );
    assert_eq!(
        audio(load(
            include_bytes!("../fixtures/synthetic/parity/drum.sgt"),
            include_bytes!("../fixtures/synthetic/parity/drum.sty"),
            &with_different_default(include_bytes!("../fixtures/synthetic/parity/drum.dls"))
        )),
        baseline
    );
}

#[test]
fn high_melodic_bank_bits_are_preserved() {
    let mut dls = DLS.to_vec();
    let insh = dls.windows(4).position(|v| v == b"insh").unwrap();
    dls[insh + 12..insh + 16].copy_from_slice(&129u32.to_le_bytes());
    assert_ne!(default_audio(), audio(load(SEGMENT, STYLE, DLS)));
    assert_eq!(
        audio(load(
            &with_bank(SEGMENT, 129),
            &with_bank(STYLE, 129),
            &with_different_default(&dls)
        )),
        audio(load(SEGMENT, STYLE, DLS))
    );
    // The C conversion uses a 16-bit hydra bank field. Its defined
    // narrowing must be applied after drum conversion, not a seven-bit mask.
    dls[insh + 12..insh + 16].copy_from_slice(&0x10081u32.to_le_bytes());
    assert_eq!(
        audio(load(
            &with_bank(SEGMENT, 129),
            &with_bank(STYLE, 129),
            &with_different_default(&dls)
        )),
        audio(load(SEGMENT, STYLE, DLS))
    );
    dls[insh + 12..insh + 16].copy_from_slice(&129u32.to_le_bytes());
    dls[insh + 16..insh + 20].copy_from_slice(&0x10000u32.to_le_bytes());
    assert_eq!(
        audio(load(
            &with_bank(SEGMENT, 129),
            &with_bank(STYLE, 129),
            &with_different_default(&dls)
        )),
        audio(load(SEGMENT, STYLE, DLS))
    );
}

#[test]
fn unsupported_track_payload_is_visible_on_prepared_segment() {
    let segment = load(
        include_bytes!("../fixtures/synthetic/parity/unknown-track.sgt"),
        STYLE,
        DLS,
    );
    assert!(segment.diagnostics().iter().any(|d| matches!(
        &d.kind, dmusic::DiagnosticKind::Unsupported(message)
        if message.contains("zzzz") && message.contains("track")
    )));
    let mut p = Performance::builder().build().unwrap();
    p.play(segment, Timing::Instant).unwrap();
    p.advance_frames(Frames(1000)).unwrap();
}
