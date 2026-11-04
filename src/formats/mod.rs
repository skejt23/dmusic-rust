//! Owned, filesystem-independent DirectMusic and DLS file inspection.
//!
//! Translated from GothicKit dmusic b73b270b94714b8ec8d9d0b2a9f3a5c445da52d1,
//! src/io/{Segment,Style,Band,Dls}.c and src/Dls.c. See THIRD_PARTY_NOTICES.md.

mod band;
mod dls;
mod segment;
mod style;

pub use band::*;
pub use dls::*;
pub use segment::*;
pub use style::*;

use crate::error::{ParseError, ParseErrorKind};
use crate::riff::{Chunk, FourCc, ParseContext, Reader};

/// A DirectMusic time signature. `beat == 0` encodes 256 as in the reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeSignature {
    pub beats_per_measure: u8,
    pub beat: u8,
    pub grids_per_beat: u16,
}

impl Default for TimeSignature {
    fn default() -> Self {
        Self {
            beats_per_measure: 4,
            beat: 4,
            grids_per_beat: 4,
        }
    }
}

impl TimeSignature {
    fn read(reader: &mut Reader<'_, '_>) -> Result<Self, ParseError> {
        Ok(Self {
            beats_per_measure: reader.u8()?,
            beat: reader.u8()?,
            grids_per_beat: reader.u16()?,
        })
    }
}

fn is(chunk: &Chunk<'_>, id: &[u8; 4]) -> bool {
    chunk.id == FourCc(*id)
}
fn form(chunk: &Chunk<'_>, id: &[u8; 4]) -> bool {
    chunk.form == Some(FourCc(*id))
}
fn invalid(ctx: &ParseContext, chunk: &Chunk<'_>, text: &str) -> ParseError {
    chunk.error(ctx, ParseErrorKind::InvalidValue(text.to_owned()))
}
fn missing(ctx: &ParseContext, chunk: &Chunk<'_>, text: &str) -> ParseError {
    chunk.error(ctx, ParseErrorKind::MissingRequired(text.to_owned()))
}
fn require_form(
    ctx: &ParseContext,
    chunk: &Chunk<'_>,
    expected: &[u8; 4],
) -> Result<(), ParseError> {
    if !is(chunk, b"RIFF") || !form(chunk, expected) {
        return Err(invalid(ctx, chunk, "unexpected RIFF file form"));
    }
    Ok(())
}
fn count(ctx: &ParseContext, chunk: &Chunk<'_>, value: usize) -> Result<(), ParseError> {
    ctx.check_records(value, chunk.offset)
}
fn reserve<T>(ctx: &ParseContext, chunk: &Chunk<'_>, value: usize) -> Result<(), ParseError> {
    let bytes = std::mem::size_of::<T>()
        .checked_mul(value)
        .ok_or_else(|| invalid(ctx, chunk, "retained record size overflow"))?;
    ctx.reserve_decoded(bytes, chunk.offset)
}
