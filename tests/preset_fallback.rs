//! Public-loader regressions for the C library's preset-retention fallback.
use dmusic::{
    DiagnosticKind, LoadErrorKind, Loader, MemoryResolver, ParseContext, ParseLimits, Performance,
    Timing, TraceKind, riff::Chunk,
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local! {
    static COUNTS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}
struct MeasuredSystem;
fn count(alloc: bool, free: bool) {
    let _ = COUNTS.try_with(|counts| {
        if let Some((allocs, frees)) = counts.get() {
            counts.set(Some((
                allocs + usize::from(alloc),
                frees + usize::from(free),
            )));
        }
    });
}
// Safety: each operation forwards its original pointer/layout to System. The
// constant-initialized thread-local counter never allocates or inspects memory.
unsafe impl GlobalAlloc for MeasuredSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(true, false);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(true, false);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(true, true);
        unsafe { System.realloc(pointer, layout, size) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        count(false, true);
        unsafe { System.dealloc(pointer, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: MeasuredSystem = MeasuredSystem;

const DLS: &[u8] = include_bytes!("../fixtures/synthetic/parity/control.dls");
const STYLE: &[u8] = include_bytes!("../fixtures/synthetic/parity/control.sty");

fn chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = tag.to_vec();
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(data);
    if !data.len().is_multiple_of(2) {
        out.push(0);
    }
    out
}
fn container(tag: &[u8; 4], form: &[u8; 4], data: &[u8]) -> Vec<u8> {
    chunk(tag, &[form.as_slice(), data].concat())
}
fn rewrite(bytes: &[u8], mut change: impl FnMut(&Chunk<'_>) -> Option<Vec<u8>>) -> Vec<u8> {
    fn visit(
        ctx: &ParseContext,
        source: &Chunk<'_>,
        change: &mut impl FnMut(&Chunk<'_>) -> Option<Vec<u8>>,
    ) -> Vec<u8> {
        if let Some(replacement) = change(source) {
            return replacement;
        }
        if let Some(form) = source.form {
            let mut children = Vec::new();
            for child in ctx.children(source).unwrap() {
                children.extend(visit(ctx, &child.unwrap(), change));
            }
            container(&source.id.0, &form.0, &children)
        } else {
            chunk(&source.id.0, source.data)
        }
    }
    let ctx = ParseContext::new("fallback fixture", ParseLimits::default());
    visit(&ctx, &ctx.root(bytes).unwrap(), &mut change)
}

// Keep the original synthetic triangle wave; clone its original instrument to
// give each bank/patch a distinct audible unity-note root without external data.
fn collection(presets: &[(u32, u32, u16)]) -> Vec<u8> {
    let mut template = Vec::new();
    rewrite(DLS, |source| {
        if source.form.is_some_and(|form| form.0 == *b"ins ") {
            template = container(b"LIST", b"ins ", source.data);
        }
        None
    });
    assert!(!template.is_empty());
    let mut instruments = Vec::new();
    for &(bank, patch, root) in presets {
        instruments.extend(
            rewrite(
                &container(b"RIFF", b"wrap", &template),
                |source| match source.id.0 {
                    [b'i', b'n', b's', b'h'] => {
                        let mut data = source.data.to_vec();
                        data[4..8].copy_from_slice(&bank.to_le_bytes());
                        data[8..12].copy_from_slice(&patch.to_le_bytes());
                        Some(chunk(b"insh", &data))
                    }
                    [b'w', b's', b'm', b'p'] => {
                        let mut data = source.data.to_vec();
                        data[4..6].copy_from_slice(&root.to_le_bytes());
                        Some(chunk(b"wsmp", &data))
                    }
                    _ => None,
                },
            )[12..]
                .iter()
                .copied(),
        );
    }
    rewrite(DLS, |source| {
        if source.id.0 == *b"colh" {
            Some(chunk(b"colh", &(presets.len() as u32).to_le_bytes()))
        } else if source.form.is_some_and(|form| form.0 == *b"lins") {
            Some(container(b"LIST", b"lins", &instruments))
        } else {
            None
        }
    })
}

fn reference(name: &str) -> Vec<u8> {
    container(
        b"LIST",
        b"DMRF",
        &[
            chunk(
                b"refh",
                &[vec![0; 16], 16_u32.to_le_bytes().to_vec()].concat(),
            ),
            chunk(
                b"file",
                &name
                    .encode_utf16()
                    .chain([0])
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            ),
        ]
        .concat(),
    )
}
type Assignment<'a> = (u32, u32, &'a str);
fn band(assignments: &[Assignment<'_>]) -> Vec<u8> {
    let mut instruments = Vec::new();
    for &(channel, patch, name) in assignments {
        let mut bins = [0_u8; 40];
        bins[..4].copy_from_slice(&patch.to_le_bytes());
        bins[24..28].copy_from_slice(&channel.to_le_bytes());
        bins[28..32].copy_from_slice(&97_u32.to_le_bytes());
        bins[32] = if channel % 2 == 0 { 0 } else { 127 };
        bins[33] = 127;
        instruments.extend(container(
            b"LIST",
            b"lbin",
            &[chunk(b"bins", &bins), reference(name)].concat(),
        ));
    }
    container(b"RIFF", b"DMBD", &container(b"LIST", b"lbil", &instruments))
}
fn style(channels: u16) -> Vec<u8> {
    rewrite(STYLE, |source| {
        if source.form.is_some_and(|form| form.0 == *b"DMBD") {
            Some(Vec::new())
        } else if source.id.0 == *b"note" {
            let mut notes = 22_u32.to_le_bytes().to_vec();
            for grid in [0_u32, 4, 8, 12, 16, 20] {
                let mut note = source.data[4..].to_vec();
                note[..4].copy_from_slice(&grid.to_le_bytes());
                notes.extend(note);
            }
            Some(chunk(b"note", &notes))
        } else if source.form.is_some_and(|form| form.0 == *b"pref") {
            let mut references = Vec::new();
            for channel in 0..channels {
                let mut data = source.data.to_vec();
                // The original pref contains a single prfc: header + GUID.
                data[8 + 16..8 + 18].copy_from_slice(&channel.to_le_bytes());
                references.extend(container(b"LIST", b"pref", &data));
            }
            Some(references)
        } else {
            None
        }
    })
}
fn segment(events: &[(i32, Vec<Assignment<'_>>)]) -> Vec<u8> {
    let style = container(
        b"LIST",
        b"sttr",
        &container(
            b"LIST",
            b"strf",
            &[
                chunk(b"stmp", &(-1_i32).to_le_bytes()),
                reference("audit.sty"),
            ]
            .concat(),
        ),
    );
    let mut bands = Vec::new();
    for (time, assignments) in events {
        bands.extend(container(
            b"LIST",
            b"lbnd",
            &[chunk(b"bdih", &time.to_le_bytes()), band(assignments)].concat(),
        ));
    }
    let bands = container(b"RIFF", b"DMBT", &container(b"LIST", b"lbdl", &bands));
    let tempo = chunk(
        b"tetr",
        &[
            16_u32.to_le_bytes().to_vec(),
            (-1_i32).to_le_bytes().to_vec(),
            vec![0; 4],
            120_f64.to_le_bytes().to_vec(),
        ]
        .concat(),
    );
    let tracks = [style, bands, tempo]
        .into_iter()
        .flat_map(|data| container(b"RIFF", b"DMTK", &data))
        .collect::<Vec<_>>();
    container(
        b"RIFF",
        b"DMSG",
        &[
            chunk(
                b"segh",
                &[0_u32, 6144, 0, 0, 0, 0]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect::<Vec<_>>(),
            ),
            container(b"LIST", b"trkl", &tracks),
        ]
        .concat(),
    )
}
fn loader(segment: Vec<u8>, channels: u16, collections: &[(&str, Vec<u8>)]) -> Loader {
    let mut files = MemoryResolver::new();
    files.insert("audit.sgt", segment);
    files.insert("audit.sty", style(channels));
    for (name, bytes) in collections {
        files.insert(*name, bytes.clone());
    }
    let mut loader = Loader::new();
    loader.add_resolver(files);
    loader
}
fn performance(segment: dmusic::Segment, trace_capacity: usize) -> Performance {
    let mut p = Performance::builder()
        .sample_rate(48000)
        .trace_capacity(trace_capacity)
        .scripted_rng(vec![0; 128])
        .build()
        .unwrap();
    p.play(segment, Timing::Instant).unwrap();
    p
}
fn pcm(mut p: Performance, integer: bool, frames: usize) -> (Vec<u8>, Performance) {
    let mut bytes = Vec::new();
    let mut floats = [0.; 512];
    let mut shorts = [0_i16; 512];
    let mut remaining = frames;
    while remaining != 0 {
        let count = remaining.min(256) * 2;
        if integer {
            p.render_i16(&mut shorts[..count]).unwrap();
            bytes.extend(shorts[..count].iter().flat_map(|value| value.to_le_bytes()));
        } else {
            p.render(&mut floats[..count]).unwrap();
            assert!(floats[..count].iter().all(|value| value.is_finite()));
            bytes.extend(floats[..count].iter().flat_map(|value| value.to_le_bytes()));
        }
        remaining -= count / 2;
    }
    (bytes, p)
}
fn fallback_count(segment: &dmusic::Segment) -> usize {
    segment
        .diagnostics()
        .iter()
        .filter(|diagnostic| {
            matches!(&diagnostic.kind,
                DiagnosticKind::Unsupported(why) if why.contains("missing DLS bank")
            )
        })
        .count()
}

#[test]
fn fresh_missing_presets_use_the_sorted_converted_table_and_source_order_for_ties() {
    type InstrumentSpec = (u32, u32, u16);
    let cases: &[(&[InstrumentSpec], u16)] = &[
        (&[(0, 5, 72), (0, 2, 60)], 60),
        (&[(2, 0, 72), (1, 0, 60)], 60),
        (&[(2, 0, 72), (0x10001, 0, 60)], 60),
        (&[(0, 0x10002, 60), (0, 1, 72)], 72),
        (&[(0x80000001, 0, 72), (1, 0, 60)], 60),
        (&[(0x80000001, 0, 60), (0x80000000, 0, 72)], 60),
        (&[(0, 2, 60), (0, 2, 72)], 60),
    ];
    for &(presets, expected_root) in cases {
        let mut actual_loader = loader(
            segment(&[(0, vec![(0, 99, "a.dls")])]),
            1,
            &[("a.dls", collection(presets))],
        );
        let actual = actual_loader.load_segment("audit.sgt").unwrap();
        assert_eq!(fallback_count(&actual), 1);
        let mut expected_loader = loader(
            segment(&[(0, vec![(0, 0, "a.dls")])]),
            1,
            &[("a.dls", collection(&[(0, 0, expected_root)]))],
        );
        let expected = expected_loader.load_segment("audit.sgt").unwrap();
        for integer in [false, true] {
            let (actual, _) = pcm(performance(actual.clone(), 0), integer, 12000);
            let (expected, _) = pcm(performance(expected.clone(), 0), integer, 12000);
            assert!(actual.iter().any(|value| *value != 0));
            assert_eq!(actual, expected, "presets={presets:?}, integer={integer}");
        }
    }
}

fn history_events(missing: bool) -> Vec<(i32, Vec<Assignment<'static>>)> {
    vec![
        (0, vec![(0, 1, "a.dls"), (1, 0, "a.dls")]),
        (768, vec![(0, 1, "b.dls"), (1, 1, "b.dls")]),
        (
            1536,
            vec![
                (0, if missing { 99 } else { 1 }, "a.dls"),
                (1, if missing { 99 } else { 0 }, "a.dls"),
            ],
        ),
        (2304, vec![(0, if missing { 99 } else { 1 }, "a.dls")]),
        (
            3072,
            vec![
                (0, if missing { 99 } else { 1 }, "b.dls"),
                (1, if missing { 99 } else { 1 }, "b.dls"),
            ],
        ),
    ]
}
fn history_loader(missing: bool) -> Loader {
    loader(
        segment(&history_events(missing)),
        2,
        &[
            ("a.dls", collection(&[(0, 0, 60), (0, 1, 72)])),
            ("b.dls", collection(&[(0, 0, 48), (0, 1, 84)])),
        ],
    )
}

#[test]
fn missing_presets_retain_independent_logical_channel_history_in_each_font() {
    let actual = history_loader(true).load_segment("audit.sgt").unwrap();
    let expected = history_loader(false).load_segment("audit.sgt").unwrap();
    assert_eq!(fallback_count(&actual), 5);
    assert_eq!(fallback_count(&expected), 0);
    for integer in [false, true] {
        let (actual_pcm, actual_p) = pcm(performance(actual.clone(), 1000), integer, 144000);
        let (expected_pcm, expected_p) = pcm(performance(expected.clone(), 1000), integer, 144000);
        assert_eq!(actual_pcm, expected_pcm, "integer={integer}");
        assert_eq!(actual_p.trace(), expected_p.trace());
        for frame in [0, 24000, 48000, 72000, 96000, 120000] {
            for channel in [0, 1] {
                assert!(actual_p.trace().iter().any(|event| event.frame.0 == frame
                    && matches!(event.kind, TraceKind::NoteOn { channel: value, .. } if value == channel)));
            }
        }
    }
}

#[test]
fn missing_collection_files_still_fail_with_dependency_context() {
    let mut loader = loader(segment(&[(0, vec![(0, 99, "absent.dls")])]), 1, &[]);
    let error = loader.load_segment("audit.sgt").unwrap_err();
    assert!(matches!(error.kind, LoadErrorKind::NotFound));
    assert_eq!(error.chain, ["audit.sgt", "absent.dls"]);
}

#[test]
fn loader_dropped_fallback_and_font_rebinding_render_without_allocating_or_freeing() {
    for integer in [false, true] {
        let mut loader = history_loader(true);
        let segment = loader.load_segment("audit.sgt").unwrap();
        assert_eq!(fallback_count(&segment), 5);
        let mut p = performance(segment, 0);
        drop(loader);
        let mut floats = [0.; 512];
        let mut shorts = [0_i16; 512];
        COUNTS.with(|counts| counts.set(Some((0, 0))));
        let mut result = Ok(());
        // Covers all rebinds, score end at frame 192000, and release tails.
        for _ in 0..800 {
            result = if integer {
                p.render_i16(&mut shorts)
            } else {
                p.render(&mut floats)
            };
            if result.is_err() {
                break;
            }
        }
        let counts = COUNTS.with(|counts| counts.replace(None).unwrap());
        result.unwrap();
        assert_eq!(counts, (0, 0), "integer={integer}");
        assert!(!p.is_playing());
        p.release_stopped_assets().unwrap();
    }
}
