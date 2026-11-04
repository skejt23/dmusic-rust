use dmusic::{
    Guid, ParseContext, ParseErrorKind, ParseLimits,
    metadata::{decode_utf16, parse_metadata, parse_reference},
    riff::{FourCc, Reader, validate},
};

fn chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut bytes = id.to_vec();
    bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    bytes.extend_from_slice(payload);
    if payload.len() & 1 != 0 {
        bytes.push(0);
    }
    bytes
}
fn container(id: &[u8; 4], form: &[u8; 4], children: &[u8]) -> Vec<u8> {
    let mut payload = form.to_vec();
    payload.extend_from_slice(children);
    chunk(id, &payload)
}
fn utf16(value: &str) -> Vec<u8> {
    value
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}
fn context() -> ParseContext {
    ParseContext::new("synthetic.sgt", ParseLimits::default())
}

#[test]
fn nested_padding_offsets_and_unknown_identifiers() {
    let inner = container(b"LIST", b"INFO", &chunk(b"INAM", b"ab\0"));
    let bytes = container(b"RIFF", b"DMSG", &inner);
    let ctx = context();
    let root = ctx.root(&bytes).unwrap();
    assert_eq!(root.id, FourCc::RIFF);
    assert_eq!(root.form, Some(FourCc(*b"DMSG")));
    let list = ctx.children(&root).unwrap().next().unwrap().unwrap();
    assert_eq!(list.offset, 12);
    assert_eq!(list.data_offset(), 24);
    let name = ctx.children(&list).unwrap().next().unwrap().unwrap();
    assert_eq!(name.offset, 24);
    assert_eq!(name.data, b"ab\0");
    assert_eq!(name.data_offset(), 32);
    validate(&bytes, ParseLimits::default()).unwrap();
    assert_eq!(FourCc([0, 255, b'A', b' ']).to_string(), "\\x00\\xffA ");
}

#[test]
fn scalar_endianness_signed_values_and_failed_read_position() {
    let ctx = context();
    let mut data = vec![255];
    data.extend_from_slice(&0x1234_u16.to_le_bytes());
    data.extend_from_slice(&(-300_i16).to_le_bytes());
    data.extend_from_slice(&0x11223344_u32.to_le_bytes());
    data.extend_from_slice(&(-80_000_i32).to_le_bytes());
    data.extend_from_slice(&1.5_f32.to_le_bytes());
    data.extend_from_slice(&(-3.25_f64).to_le_bytes());
    let mut read = Reader::new(&ctx, &data, 101);
    assert_eq!(read.u8().unwrap(), 255);
    assert_eq!(read.u16().unwrap(), 0x1234);
    assert_eq!(read.i16().unwrap(), -300);
    assert_eq!(read.u32().unwrap(), 0x11223344);
    assert_eq!(read.i32().unwrap(), -80_000);
    assert_eq!(read.f32().unwrap(), 1.5);
    assert_eq!(read.f64().unwrap(), -3.25);
    let position = read.position();
    let error = read.u16().unwrap_err();
    assert_eq!(error.offset, position);
    assert_eq!(read.position(), position);
}

#[test]
fn all_container_prefixes_and_declared_overflow_are_rejected() {
    let bytes = container(b"RIFF", b"DMSG", &chunk(b"data", &[1, 2, 3]));
    for length in 0..bytes.len() {
        assert!(context().root(&bytes[..length]).is_err(), "prefix {length}");
    }
    let mut malicious = b"RIFF\x04\x00\x00\x00DMSG".to_vec();
    malicious[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        context().root(&malicious).unwrap_err().kind,
        ParseErrorKind::LimitExceeded { .. }
    ));
    let limits = ParseLimits {
        max_chunk_bytes: usize::MAX,
        ..ParseLimits::default()
    };
    assert!(matches!(
        ParseContext::new("overflow", limits)
            .root(&malicious)
            .unwrap_err()
            .kind,
        ParseErrorKind::Truncated { .. } | ParseErrorKind::InvalidSize(_)
    ));
    let bad = chunk(b"RIFF", b"x");
    assert!(context().root(&bad).is_err());
}

#[test]
fn child_must_fit_parent_even_when_bytes_exist_after_parent() {
    let mut child = b"data".to_vec();
    child.extend_from_slice(&4_u32.to_le_bytes());
    child.push(1);
    let bytes = container(b"RIFF", b"DMSG", &child);
    let ctx = context();
    let root = ctx.root(&bytes).unwrap();
    let mut children = ctx.children(&root).unwrap();
    let error = children.next().unwrap().unwrap_err();
    assert_eq!(error.asset, "synthetic.sgt");
    assert_eq!(error.offset, 12);
    assert_eq!(
        error.context,
        vec![FourCc(*b"RIFF"), FourCc(*b"DMSG"), FourCc(*b"data")]
    );
    assert!(matches!(error.kind, ParseErrorKind::Truncated { .. }));
    assert!(children.next().is_none());
    assert!(children.next().is_none());
}

#[test]
fn missing_child_padding_and_extra_root_bytes_are_errors() {
    let mut children = chunk(b"data", b"x");
    children.pop();
    let bytes = container(b"RIFF", b"DMSG", &children);
    assert!(validate(&bytes, ParseLimits::default()).is_err());
    let mut bytes = container(b"RIFF", b"DMSG", &[]);
    bytes.push(0);
    assert!(context().root(&bytes).is_err());
}

#[test]
fn budgets_for_bytes_counts_depth_records_and_strings() {
    let bytes = container(
        b"RIFF",
        b"DMSG",
        &container(b"LIST", b"INFO", &chunk(b"INAM", b"ab\0")),
    );
    let limits = ParseLimits {
        max_file_bytes: bytes.len() - 1,
        ..ParseLimits::default()
    };
    assert!(ParseContext::new("limits", limits).root(&bytes).is_err());
    let limits = ParseLimits {
        max_chunks: 1,
        ..ParseLimits::default()
    };
    let ctx = ParseContext::new("limits", limits);
    let root = ctx.root(&bytes).unwrap();
    assert!(ctx.children(&root).unwrap().next().unwrap().is_err());
    let limits = ParseLimits {
        max_depth: 1,
        ..ParseLimits::default()
    };
    assert!(validate(&bytes, limits).is_err());
    let ctx = context();
    let reader = Reader::new(&ctx, &[0; 4], 0);
    assert!(reader.record_count(0, 0).is_err());
    assert!(reader.record_count(1, 2).is_err());
    assert!(reader.record_count(3, 1).is_err());
    assert_eq!(reader.record_count(2, 2).unwrap(), 2);
    let ctx = ParseContext::new(
        "records",
        ParseLimits {
            max_records: 1,
            ..ParseLimits::default()
        },
    );
    assert!(Reader::new(&ctx, &[0; 4], 0).record_count(2, 2).is_err());
    let ctx = ParseContext::new(
        "strings",
        ParseLimits {
            max_string_bytes: 2,
            ..ParseLimits::default()
        },
    );
    let root = ctx.root(&bytes).unwrap();
    assert!(parse_metadata(&ctx, &root).is_err());
}

#[test]
fn unicode_metadata_precedence_duplicates_and_input_immutability() {
    let mut info = chunk(b"INAM", b"legacy\0");
    info.extend(chunk(b"INAM", b"last\0"));
    info.extend(chunk(b"ICMT", b"comment\0"));
    info.extend(chunk(b"????", b"unknown"));
    let mut children = container(b"LIST", b"UNFO", &chunk(b"UNAM", &utf16("Polska: Łódź 🎵")));
    children.extend(container(b"LIST", b"INFO", &info));
    let bytes = container(b"RIFF", b"DMSG", &children);
    let snapshot = bytes.clone();
    let ctx = context();
    let root = ctx.root(&bytes).unwrap();
    let metadata = parse_metadata(&ctx, &root).unwrap();
    assert_eq!(metadata.name.as_deref(), Some("Polska: Łódź 🎵"));
    assert_eq!(metadata.comment.as_deref(), Some("comment"));
    assert_eq!(metadata.entries.len(), 4);
    assert_eq!(metadata.entries[1].value, "legacy");
    assert_eq!(metadata.entries[2].value, "last");
    assert_eq!(metadata.diagnostics.len(), 1);
    assert_eq!(bytes, snapshot);
}

#[test]
fn invalid_strings_and_cumulative_decoded_budget() {
    for invalid in [vec![0, 0xd8, 0, 0], vec![1], vec![b'a', 0]] {
        let bytes = container(b"RIFF", b"DMSG", &chunk(b"UNAM", &invalid));
        let ctx = context();
        let root = ctx.root(&bytes).unwrap();
        let child = ctx.children(&root).unwrap().next().unwrap().unwrap();
        assert!(decode_utf16(&ctx, &child).is_err());
    }
    let bytes = container(
        b"RIFF",
        b"DMSG",
        &container(b"LIST", b"INFO", &chunk(b"INAM", &[255, 0])),
    );
    let ctx = context();
    let root = ctx.root(&bytes).unwrap();
    let metadata = parse_metadata(&ctx, &root).unwrap();
    assert_eq!(metadata.name.as_deref(), Some("ÿ"));
    assert_eq!(
        metadata.entries[0].source_bytes.as_deref(),
        Some(&[255][..])
    );
    assert!(matches!(
        metadata.diagnostics[0].kind,
        dmusic::DiagnosticKind::LegacyEncoding("windows-1252")
    ));
    let bytes = container(
        b"RIFF",
        b"DMSG",
        &container(b"LIST", b"INFO", &chunk(b"INAM", b"abc\0")),
    );
    let ctx = ParseContext::new(
        "alloc",
        ParseLimits {
            max_decoded_bytes: 5,
            ..ParseLimits::default()
        },
    );
    let root = ctx.root(&bytes).unwrap();
    assert!(matches!(
        parse_metadata(&ctx, &root).unwrap_err().kind,
        ParseErrorKind::LimitExceeded { .. }
    ));
}

#[test]
fn guid_binary_layout_canonical_strings_and_invalid_forms() {
    let guid: Guid = "12345678-9abc-def0-1122-334455667788".parse().unwrap();
    assert_eq!(
        guid.to_bytes_le(),
        [
            0x78, 0x56, 0x34, 0x12, 0xbc, 0x9a, 0xf0, 0xde, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88
        ]
    );
    assert_eq!(guid.to_string(), "12345678-9abc-def0-1122-334455667788");
    assert_eq!(
        "12345678-9ABC-DEF0-1122-334455667788"
            .parse::<Guid>()
            .unwrap(),
        guid
    );
    assert!(Guid::NIL.is_nil());
    for invalid in [
        "",
        "123456789abcdef01122334455667788",
        "g2345678-9abc-def0-1122-334455667788",
        "12345678-9abc-def0-1122-33445566778🎵",
    ] {
        assert!(invalid.parse::<Guid>().is_err());
    }
}

#[test]
fn references_are_bounded_owned_and_require_headers() {
    let guid: Guid = "12345678-9abc-def0-1122-334455667788".parse().unwrap();
    let mut header = guid.to_bytes_le().to_vec();
    header.extend(7_u32.to_le_bytes());
    let mut children = chunk(b"refh", &header);
    children.extend(chunk(b"guid", &guid.to_bytes_le()));
    children.extend(chunk(b"file", &utf16("shared.sty")));
    children.extend(chunk(b"name", &utf16("style")));
    let bytes = container(b"RIFF", b"DMSG", &container(b"LIST", b"DMRF", &children));
    let ctx = context();
    let root = ctx.root(&bytes).unwrap();
    let reference = ctx.children(&root).unwrap().next().unwrap().unwrap();
    let parsed = parse_reference(&ctx, &reference).unwrap();
    assert_eq!(parsed.class_id, guid);
    assert_eq!(parsed.valid_data, 7);
    assert_eq!(parsed.file.as_deref(), Some("shared.sty"));
    assert_eq!(parsed.name.as_deref(), Some("style"));
    let bytes = container(b"RIFF", b"DMSG", &container(b"LIST", b"DMRF", &[]));
    let ctx = context();
    let root = ctx.root(&bytes).unwrap();
    let reference = ctx.children(&root).unwrap().next().unwrap().unwrap();
    assert!(matches!(
        parse_reference(&ctx, &reference).unwrap_err().kind,
        ParseErrorKind::MissingRequired(_)
    ));
}

#[test]
fn arbitrary_bounded_inputs_do_not_panic() {
    let mut state = 0x1729_u32;
    for len in 0..512 {
        let mut data = Vec::with_capacity(len);
        for _ in 0..len {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            data.push((state >> 24) as u8);
        }
        let _ = validate(&data, ParseLimits::default());
        if len >= 12 {
            data[..4].copy_from_slice(b"RIFF");
            data[4..8].copy_from_slice(&((len - 8) as u32).to_le_bytes());
            let _ = validate(&data, ParseLimits::default());
        }
    }
}
#[test]
fn guid_reference_text_preserves_raw_byte_order_without_changing_canonical_text() {
    let bytes = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let guid = dmusic::Guid::from_bytes_le(bytes);
    assert_eq!(guid.to_string(), "04030201-0605-0807-090a-0b0c0d0e0f10");
    assert_eq!(
        guid.display_raw_bytes().to_string(),
        "01020304-0506-0708-090a-0b0c0d0e0f10"
    );
    assert_eq!(guid.to_string().parse::<dmusic::Guid>().unwrap(), guid);
    assert_eq!(guid.to_bytes_le(), bytes);
}
