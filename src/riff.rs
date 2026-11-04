//! Bounded, little-endian RIFF traversal. No scalar reads use aligned casts.
use crate::error::{Diagnostic, DiagnosticKind, ParseError, ParseErrorKind};
use std::{cell::Cell, fmt};

/// An exact four-byte RIFF identifier. Identifiers need not be UTF-8.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FourCc(pub [u8; 4]);
impl FourCc {
    pub const RIFF: Self = Self(*b"RIFF");
    pub const LIST: Self = Self(*b"LIST");
    pub const fn new(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }
}
impl From<[u8; 4]> for FourCc {
    fn from(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }
}
impl fmt::Display for FourCc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            if byte.is_ascii_graphic() || byte == b' ' {
                write!(f, "{}", char::from(byte))?;
            } else {
                write!(f, "\\x{byte:02x}")?;
            }
        }
        Ok(())
    }
}

/// Resource ceilings are checked before allocating records or strings.
#[derive(Clone, Debug)]
pub struct ParseLimits {
    pub max_file_bytes: usize,
    pub max_chunk_bytes: usize,
    pub max_chunks: usize,
    pub max_depth: usize,
    pub max_records: usize,
    pub max_string_bytes: usize,
    pub max_decoded_bytes: usize,
}
impl Default for ParseLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 256 * 1024 * 1024,
            max_chunk_bytes: 256 * 1024 * 1024,
            max_chunks: 100_000,
            max_depth: 32,
            max_records: 1_000_000,
            max_string_bytes: 1024 * 1024,
            max_decoded_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Shared per-parse identity and budgets. Create a fresh context for each file.
#[derive(Debug)]
pub struct ParseContext {
    pub asset: String,
    pub limits: ParseLimits,
    chunks: Cell<usize>,
    decoded: Cell<usize>,
}
impl ParseContext {
    pub fn new(asset: impl Into<String>, limits: ParseLimits) -> Self {
        Self {
            asset: asset.into(),
            limits,
            chunks: Cell::new(0),
            decoded: Cell::new(0),
        }
    }
    pub fn error(&self, offset: u64, kind: ParseErrorKind) -> ParseError {
        ParseError {
            asset: self.asset.clone(),
            offset,
            context: Vec::new(),
            kind,
        }
    }
    pub fn check_limit(
        &self,
        name: &str,
        value: usize,
        maximum: usize,
        offset: u64,
    ) -> Result<(), ParseError> {
        if value > maximum {
            return Err(self.error(
                offset,
                ParseErrorKind::LimitExceeded {
                    limit: name.into(),
                    value,
                    maximum,
                },
            ));
        }
        Ok(())
    }
    pub fn check_records(&self, count: usize, offset: u64) -> Result<(), ParseError> {
        self.check_limit("records", count, self.limits.max_records, offset)
    }
    /// Charge retained decoded data against this file's cumulative budget.
    pub fn reserve_decoded(&self, bytes: usize, offset: u64) -> Result<(), ParseError> {
        let total = self.decoded.get().checked_add(bytes).ok_or_else(|| {
            self.error(
                offset,
                ParseErrorKind::InvalidSize("decoded byte count overflow".into()),
            )
        })?;
        self.check_limit(
            "decoded bytes",
            total,
            self.limits.max_decoded_bytes,
            offset,
        )?;
        self.decoded.set(total);
        Ok(())
    }
    /// Parse exactly one RIFF container. A final odd-size pad is required.
    pub fn root<'a>(&self, bytes: &'a [u8]) -> Result<Chunk<'a>, ParseError> {
        self.check_limit("file bytes", bytes.len(), self.limits.max_file_bytes, 0)?;
        let (chunk, used) = self.read_chunk(bytes, 0, 0, &[])?;
        if chunk.id != FourCc::RIFF {
            return Err(chunk.error(
                self,
                ParseErrorKind::InvalidValue("expected RIFF container".into()),
            ));
        }
        if used != bytes.len() {
            return Err(chunk.error(
                self,
                ParseErrorKind::InvalidSize("bytes follow the RIFF container".into()),
            ));
        }
        Ok(chunk)
    }
    pub fn children<'a, 'ctx>(
        &'ctx self,
        parent: &Chunk<'a>,
    ) -> Result<ChunkIter<'a, 'ctx>, ParseError> {
        if parent.form.is_none() {
            return Err(parent.error(
                self,
                ParseErrorKind::InvalidValue("expected a RIFF or LIST container".into()),
            ));
        }
        let depth = parent.depth.checked_add(1).ok_or_else(|| {
            parent.error(self, ParseErrorKind::InvalidSize("depth overflow".into()))
        })?;
        self.check_limit(
            "container depth",
            depth,
            self.limits.max_depth,
            parent.offset,
        )?;
        Ok(ChunkIter {
            ctx: self,
            data: parent.data,
            base: parent.data_offset(),
            position: 0,
            depth,
            path: parent.path.clone(),
            done: false,
        })
    }
    fn read_chunk<'a>(
        &self,
        bytes: &'a [u8],
        offset: u64,
        depth: usize,
        path: &[FourCc],
    ) -> Result<(Chunk<'a>, usize), ParseError> {
        let context_error = |kind| {
            let mut err = self.error(offset, kind);
            err.context = path.to_vec();
            err
        };
        if bytes.len() < 8 {
            return Err(context_error(ParseErrorKind::Truncated {
                needed: 8,
                remaining: bytes.len(),
            }));
        }
        let id = FourCc(bytes[..4].try_into().expect("checked four-byte slice"));
        let size =
            u32::from_le_bytes(bytes[4..8].try_into().expect("checked four-byte slice")) as usize;
        let mut child_path = path.to_vec();
        child_path.push(id);
        let error_path = child_path.clone();
        let fail = |kind| {
            let mut err = self.error(offset, kind);
            err.context = error_path.clone();
            err
        };
        if size > self.limits.max_chunk_bytes {
            return Err(fail(ParseErrorKind::LimitExceeded {
                limit: "chunk bytes".into(),
                value: size,
                maximum: self.limits.max_chunk_bytes,
            }));
        }
        let end = 8usize
            .checked_add(size)
            .ok_or_else(|| fail(ParseErrorKind::InvalidSize("chunk size overflow".into())))?;
        let used = end
            .checked_add(size & 1)
            .ok_or_else(|| fail(ParseErrorKind::InvalidSize("chunk padding overflow".into())))?;
        if used > bytes.len() {
            return Err(fail(ParseErrorKind::Truncated {
                needed: used,
                remaining: bytes.len(),
            }));
        }
        let container = id == FourCc::RIFF || id == FourCc::LIST;
        let (form, start) = if container {
            if size < 4 {
                return Err(fail(ParseErrorKind::InvalidSize(
                    "container has no four-byte form".into(),
                )));
            }
            let form = FourCc(bytes[8..12].try_into().expect("checked form size"));
            child_path.push(form);
            (Some(form), 12)
        } else {
            (None, 8)
        };
        let count = self
            .chunks
            .get()
            .checked_add(1)
            .ok_or_else(|| fail(ParseErrorKind::InvalidSize("chunk count overflow".into())))?;
        if count > self.limits.max_chunks {
            return Err(fail(ParseErrorKind::LimitExceeded {
                limit: "chunks".into(),
                value: count,
                maximum: self.limits.max_chunks,
            }));
        }
        self.chunks.set(count);
        Ok((
            Chunk {
                id,
                form,
                data: &bytes[start..end],
                offset,
                depth,
                path: child_path,
            },
            used,
        ))
    }
}

/// A slice proven to fit within its parent. Container data excludes its form.
#[derive(Clone, Debug)]
pub struct Chunk<'a> {
    pub id: FourCc,
    pub form: Option<FourCc>,
    pub data: &'a [u8],
    pub offset: u64,
    depth: usize,
    path: Vec<FourCc>,
}
impl<'a> Chunk<'a> {
    pub fn data_offset(&self) -> u64 {
        self.offset + if self.form.is_some() { 12 } else { 8 }
    }
    pub fn is(&self, id: [u8; 4], form: Option<[u8; 4]>) -> bool {
        self.id.0 == id && self.form.map(|f| f.0) == form
    }
    pub fn reader<'ctx>(&self, ctx: &'ctx ParseContext) -> Reader<'a, 'ctx> {
        Reader {
            ctx,
            data: self.data,
            base: self.data_offset(),
            position: 0,
            path: self.path.clone(),
        }
    }
    pub fn error(&self, ctx: &ParseContext, kind: ParseErrorKind) -> ParseError {
        ParseError {
            asset: ctx.asset.clone(),
            offset: self.offset,
            context: self.path.clone(),
            kind,
        }
    }
    pub fn diagnostic(&self, kind: DiagnosticKind) -> Diagnostic {
        Diagnostic {
            offset: self.offset,
            context: self.path.clone(),
            kind,
        }
    }
    pub fn unknown(&self) -> Diagnostic {
        self.diagnostic(DiagnosticKind::UnknownChunk {
            id: self.id,
            form: self.form,
        })
    }
}

pub struct ChunkIter<'a, 'ctx> {
    ctx: &'ctx ParseContext,
    data: &'a [u8],
    base: u64,
    position: usize,
    depth: usize,
    path: Vec<FourCc>,
    done: bool,
}
impl<'a> Iterator for ChunkIter<'a, '_> {
    type Item = Result<Chunk<'a>, ParseError>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.position == self.data.len() {
            return None;
        }
        match self.ctx.read_chunk(
            &self.data[self.position..],
            self.base + self.position as u64,
            self.depth,
            &self.path,
        ) {
            Ok((chunk, used)) => {
                self.position += used;
                Some(Ok(chunk))
            }
            Err(err) => {
                self.done = true;
                Some(Err(err))
            }
        }
    }
}
impl std::iter::FusedIterator for ChunkIter<'_, '_> {}

/// Cursor for explicit little-endian fields in a checked chunk or record.
#[derive(Clone, Debug)]
pub struct Reader<'a, 'ctx> {
    ctx: &'ctx ParseContext,
    data: &'a [u8],
    base: u64,
    position: usize,
    path: Vec<FourCc>,
}
impl<'a, 'ctx> Reader<'a, 'ctx> {
    pub fn new(ctx: &'ctx ParseContext, data: &'a [u8], offset: u64) -> Self {
        Self {
            ctx,
            data,
            base: offset,
            position: 0,
            path: Vec::new(),
        }
    }
    pub fn position(&self) -> u64 {
        self.base.saturating_add(self.position as u64)
    }
    pub fn remaining(&self) -> usize {
        self.data.len() - self.position
    }
    pub fn error(&self, kind: ParseErrorKind) -> ParseError {
        ParseError {
            asset: self.ctx.asset.clone(),
            offset: self.position(),
            context: self.path.clone(),
            kind,
        }
    }
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], ParseError> {
        if len > self.remaining() {
            return Err(self.error(ParseErrorKind::Truncated {
                needed: len,
                remaining: self.remaining(),
            }));
        }
        let start = self.position;
        self.position += len;
        Ok(&self.data[start..self.position])
    }
    pub fn skip(&mut self, len: usize) -> Result<(), ParseError> {
        self.take(len).map(|_| ())
    }
    pub fn take_reader(&mut self, len: usize) -> Result<Self, ParseError> {
        let base = self.position();
        let data = self.take(len)?;
        Ok(Self {
            ctx: self.ctx,
            data,
            base,
            position: 0,
            path: self.path.clone(),
        })
    }
    /// Validate a fixed-size record table before iterating or allocating it.
    pub fn record_count(&self, size: usize, minimum: usize) -> Result<usize, ParseError> {
        if size == 0 || size < minimum {
            return Err(self.error(ParseErrorKind::InvalidSize(
                "record size is zero or below its required prefix".into(),
            )));
        }
        if !self.remaining().is_multiple_of(size) {
            return Err(self.error(ParseErrorKind::InvalidSize(
                "partial trailing record".into(),
            )));
        }
        let count = self.remaining() / size;
        self.ctx
            .check_records(count, self.position())
            .map_err(|mut error| {
                error.context = self.path.clone();
                error
            })?;
        Ok(count)
    }
    pub fn u8(&mut self) -> Result<u8, ParseError> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16, ParseError> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().expect("checked scalar"),
        ))
    }
    pub fn i16(&mut self) -> Result<i16, ParseError> {
        Ok(i16::from_le_bytes(
            self.take(2)?.try_into().expect("checked scalar"),
        ))
    }
    pub fn u32(&mut self) -> Result<u32, ParseError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("checked scalar"),
        ))
    }
    pub fn i32(&mut self) -> Result<i32, ParseError> {
        Ok(i32::from_le_bytes(
            self.take(4)?.try_into().expect("checked scalar"),
        ))
    }
    pub fn u64(&mut self) -> Result<u64, ParseError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("checked scalar"),
        ))
    }
    pub fn i64(&mut self) -> Result<i64, ParseError> {
        Ok(i64::from_le_bytes(
            self.take(8)?.try_into().expect("checked scalar"),
        ))
    }
    pub fn f32(&mut self) -> Result<f32, ParseError> {
        Ok(f32::from_le_bytes(
            self.take(4)?.try_into().expect("checked scalar"),
        ))
    }
    pub fn f64(&mut self) -> Result<f64, ParseError> {
        Ok(f64::from_le_bytes(
            self.take(8)?.try_into().expect("checked scalar"),
        ))
    }
}

/// Dependency-free fuzz entry: recursively validate every container and field
/// boundary. Fuzz harnesses can call this with arbitrary byte slices.
pub fn validate(bytes: &[u8], limits: ParseLimits) -> Result<(), ParseError> {
    let ctx = ParseContext::new("<fuzz input>", limits);
    let root = ctx.root(bytes)?;
    fn walk(ctx: &ParseContext, parent: &Chunk<'_>) -> Result<(), ParseError> {
        for child in ctx.children(parent)? {
            let child = child?;
            if child.form.is_some() {
                walk(ctx, &child)?;
            }
        }
        Ok(())
    }
    walk(&ctx, &root)
}
