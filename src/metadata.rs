//! Strict UTF-16/UTF-8 metadata and object references with owned strings.
//!
//! INFO strings use UTF-8 when valid, otherwise Windows-1252, with a diagnostic
//! and original legacy bytes retained in entries. Strings require a terminator
//! within their chunk and ignore bytes
//! after that terminator, matching the reference's metadata behavior. UNFO names
//! take precedence over INFO names. Original field ordering is retained.
use crate::{
    error::{Diagnostic, ParseError, ParseErrorKind},
    guid::Guid,
    riff::{Chunk, FourCc, ParseContext},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Version {
    pub ms: u32,
    pub ls: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataEntry {
    pub id: FourCc,
    pub value: String,
    /// Original legacy INFO bytes, excluding the terminator.
    pub source_bytes: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Metadata {
    pub guid: Option<Guid>,
    pub version: Option<Version>,
    pub name: Option<String>,
    pub comment: Option<String>,
    pub copyright: Option<String>,
    pub engineer: Option<String>,
    pub subject: Option<String>,
    pub software: Option<String>,
    pub date: Option<String>,
    pub entries: Vec<MetadataEntry>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Metadata {
    /// Consume one recognized metadata chunk, returning false for other data.
    pub fn read_chunk(
        &mut self,
        ctx: &ParseContext,
        chunk: &Chunk<'_>,
    ) -> Result<bool, ParseError> {
        match (chunk.id.0, chunk.form.map(|f| f.0)) {
            (id, None) if id == *b"guid" || id == *b"dlid" => {
                if chunk.data.len() != 16 {
                    return Err(chunk.error(
                        ctx,
                        ParseErrorKind::InvalidSize("GUID chunk must contain 16 bytes".into()),
                    ));
                }
                self.guid = Some(Guid::parse(&mut chunk.reader(ctx))?);
            }
            (id, None) if id == *b"vers" => {
                self.version = Some(parse_version(ctx, chunk)?);
            }
            (id, Some(form)) if id == *b"LIST" && (form == *b"INFO" || form == *b"UNFO") => {
                for item in ctx.children(chunk)? {
                    let item = item?;
                    let key = item.id.0;
                    let supported = if form == *b"UNFO" {
                        key == *b"UNAM"
                    } else {
                        [
                            *b"INAM", *b"ICMT", *b"ICOP", *b"IENG", *b"ISBJ", *b"ISFT", *b"DATE",
                        ]
                        .contains(&key)
                    };
                    if !supported || item.form.is_some() {
                        self.diagnostics.push(item.unknown());
                        continue;
                    }
                    let value = if form == *b"UNFO" {
                        decode_utf16(ctx, &item)?
                    } else {
                        decode_info_string(ctx, &item)?
                    };
                    ctx.check_records(self.entries.len().saturating_add(1), item.offset)?;
                    let source_bytes = if form == *b"INFO" {
                        let end = item
                            .data
                            .iter()
                            .position(|b| *b == 0)
                            .expect("decoded terminated string");
                        if std::str::from_utf8(&item.data[..end]).is_err() {
                            ctx.reserve_decoded(end, item.data_offset())?;
                            self.diagnostics.push(item.diagnostic(
                                crate::error::DiagnosticKind::LegacyEncoding("windows-1252"),
                            ));
                            Some(item.data[..end].to_vec())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    // The field and ordered entry each retain an owned copy.
                    ctx.reserve_decoded(value.len(), item.data_offset())?;
                    match &key {
                        b"UNAM" => self.name = Some(value.clone()),
                        b"INAM" => {
                            if !self.entries.iter().any(|entry| entry.id.0 == *b"UNAM") {
                                self.name = Some(value.clone());
                            }
                        }
                        b"ICMT" => self.comment = Some(value.clone()),
                        b"ICOP" => self.copyright = Some(value.clone()),
                        b"IENG" => self.engineer = Some(value.clone()),
                        b"ISBJ" => self.subject = Some(value.clone()),
                        b"ISFT" => self.software = Some(value.clone()),
                        b"DATE" => self.date = Some(value.clone()),
                        _ => unreachable!("supported field list"),
                    }
                    self.entries.push(MetadataEntry {
                        id: item.id,
                        value,
                        source_bytes,
                    });
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

pub fn parse_metadata(ctx: &ParseContext, container: &Chunk<'_>) -> Result<Metadata, ParseError> {
    let mut metadata = Metadata::default();
    if metadata.read_chunk(ctx, container)? {
        return Ok(metadata);
    }
    for chunk in ctx.children(container)? {
        let chunk = chunk?;
        if !metadata.read_chunk(ctx, &chunk)? {
            metadata.diagnostics.push(chunk.unknown());
        }
    }
    Ok(metadata)
}

pub fn parse_version(ctx: &ParseContext, chunk: &Chunk<'_>) -> Result<Version, ParseError> {
    if chunk.data.len() != 8 {
        return Err(chunk.error(
            ctx,
            ParseErrorKind::InvalidSize("version requires two 32-bit fields".into()),
        ));
    }
    let mut reader = chunk.reader(ctx);
    Ok(Version {
        ms: reader.u32()?,
        ls: reader.u32()?,
    })
}

/// Decode a terminated UTF-16LE string without an intermediate allocation.
pub fn decode_utf16(ctx: &ParseContext, chunk: &Chunk<'_>) -> Result<String, ParseError> {
    if !chunk.data.len().is_multiple_of(2) {
        return Err(chunk.error(
            ctx,
            ParseErrorKind::InvalidSize("UTF-16 byte length is odd".into()),
        ));
    }
    let maximum = ctx.limits.max_string_bytes;
    let mut end = None;
    for (index, pair) in chunk.data.as_chunks::<2>().0.iter().enumerate() {
        let consumed = index * 2 + 2;
        if consumed > maximum {
            return Err(chunk.error(
                ctx,
                ParseErrorKind::LimitExceeded {
                    limit: "string bytes".into(),
                    value: consumed,
                    maximum,
                },
            ));
        }
        if *pair == [0, 0] {
            end = Some(index * 2);
            break;
        }
    }
    let end = end.ok_or_else(|| {
        chunk.error(
            ctx,
            ParseErrorKind::MissingRequired("UTF-16 terminator".into()),
        )
    })?;
    let units = || {
        chunk.data[..end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
    };
    let mut output_len = 0_usize;
    for decoded in char::decode_utf16(units()) {
        let ch = decoded.map_err(|_| chunk.error(ctx, ParseErrorKind::InvalidUtf16))?;
        output_len = output_len.checked_add(ch.len_utf8()).ok_or_else(|| {
            chunk.error(
                ctx,
                ParseErrorKind::InvalidSize("string size overflow".into()),
            )
        })?;
    }
    ctx.reserve_decoded(output_len, chunk.data_offset())?;
    let mut output = String::with_capacity(output_len);
    for decoded in char::decode_utf16(units()) {
        output.push(decoded.map_err(|_| chunk.error(ctx, ParseErrorKind::InvalidUtf16))?);
    }
    Ok(output)
}

pub fn decode_info_string(ctx: &ParseContext, chunk: &Chunk<'_>) -> Result<String, ParseError> {
    let search = chunk.data.len().min(ctx.limits.max_string_bytes);
    let end = chunk.data[..search]
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| {
            if chunk.data.len() > search {
                chunk.error(
                    ctx,
                    ParseErrorKind::LimitExceeded {
                        limit: "string bytes".into(),
                        value: chunk.data.len(),
                        maximum: ctx.limits.max_string_bytes,
                    },
                )
            } else {
                chunk.error(
                    ctx,
                    ParseErrorKind::MissingRequired("string terminator".into()),
                )
            }
        })?;
    if let Ok(value) = std::str::from_utf8(&chunk.data[..end]) {
        ctx.reserve_decoded(value.len(), chunk.data_offset())?;
        return Ok(value.to_owned());
    }
    // Undefined Windows-1252 entries preserve their C1 control values.
    const C1: [char; 32] = [
        '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}',
        '\u{8f}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}',
        '\u{2014}', '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{9d}', '\u{17e}',
        '\u{178}',
    ];
    let decode = |byte: u8| {
        if (0x80..=0x9f).contains(&byte) {
            C1[usize::from(byte - 0x80)]
        } else {
            char::from(byte)
        }
    };
    let bytes = &chunk.data[..end];
    let decoded_bytes = bytes.iter().map(|byte| decode(*byte).len_utf8()).sum();
    ctx.reserve_decoded(decoded_bytes, chunk.data_offset())?;
    Ok(bytes.iter().map(|byte| decode(*byte)).collect())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectReference {
    pub class_id: Guid,
    pub valid_data: u32,
    pub guid: Option<Guid>,
    pub name: Option<String>,
    pub file: Option<String>,
    pub version: Option<Version>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Parse a LIST DMRF object reference. Unknown subchunks are diagnosed and skipped.
pub fn parse_reference(
    ctx: &ParseContext,
    container: &Chunk<'_>,
) -> Result<ObjectReference, ParseError> {
    if !container.is(*b"LIST", Some(*b"DMRF")) {
        return Err(container.error(
            ctx,
            ParseErrorKind::InvalidValue("expected LIST DMRF object reference".into()),
        ));
    }
    let mut reference = ObjectReference::default();
    let mut header = false;
    for chunk in ctx.children(container)? {
        let chunk = chunk?;
        match (chunk.id.0, chunk.form) {
            (id, None) if id == *b"refh" => {
                if chunk.data.len() < 20 {
                    return Err(chunk.error(
                        ctx,
                        ParseErrorKind::InvalidSize("reference header requires 20 bytes".into()),
                    ));
                }
                let mut reader = chunk.reader(ctx);
                reference.class_id = Guid::parse(&mut reader)?;
                reference.valid_data = reader.u32()?;
                header = true;
                if reader.remaining() > 0 {
                    reference.diagnostics.push(chunk.diagnostic(
                        crate::error::DiagnosticKind::TrailingBytes(reader.remaining()),
                    ));
                }
            }
            (id, None) if id == *b"guid" => {
                if chunk.data.len() != 16 {
                    return Err(chunk.error(
                        ctx,
                        ParseErrorKind::InvalidSize("GUID chunk requires 16 bytes".into()),
                    ));
                }
                reference.guid = Some(Guid::parse(&mut chunk.reader(ctx))?);
            }
            (id, None) if id == *b"name" => reference.name = Some(decode_utf16(ctx, &chunk)?),
            (id, None) if id == *b"file" => reference.file = Some(decode_utf16(ctx, &chunk)?),
            (id, None) if id == *b"vers" => reference.version = Some(parse_version(ctx, &chunk)?),
            _ => reference.diagnostics.push(chunk.unknown()),
        }
    }
    if !header {
        return Err(container.error(
            ctx,
            ParseErrorKind::MissingRequired("object reference header refh".into()),
        ));
    }
    Ok(reference)
}
