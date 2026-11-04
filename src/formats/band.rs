use super::*;
use crate::metadata::{Metadata, ObjectReference, parse_reference};
use crate::riff::ParseLimits;

/// A band owns channel assignments and references to external DLS collections.
#[derive(Clone, Debug, Default)]
pub struct BandFile {
    pub metadata: Metadata,
    pub instruments: Vec<BandInstrument>,
}

/// Raw band options remain available for inspecting unsupported flag bits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BandInstrument {
    pub patch: u32,
    pub assign_patch: u32,
    pub note_ranges: [u32; 4],
    pub channel: u32,
    pub options: u32,
    pub pan: u8,
    pub volume: u8,
    pub transpose: i16,
    pub channel_priority: u32,
    pub reference: Option<ObjectReference>,
}

impl BandFile {
    pub fn parse(bytes: &[u8]) -> Result<Self, ParseError> {
        Self::parse_with_limits(bytes, "<band>", ParseLimits::default())
    }
    pub fn parse_with_limits(
        bytes: &[u8],
        asset: impl Into<String>,
        limits: ParseLimits,
    ) -> Result<Self, ParseError> {
        let ctx = ParseContext::new(asset, limits);
        let root = ctx.root(bytes)?;
        Self::from_chunk(&ctx, &root)
    }
    pub(crate) fn from_chunk(ctx: &ParseContext, root: &Chunk<'_>) -> Result<Self, ParseError> {
        require_form(ctx, root, b"DMBD")?;
        let mut out = Self::default();
        for chunk in ctx.children(root)? {
            let chunk = chunk?;
            if out.metadata.read_chunk(ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"LIST") && form(&chunk, b"lbil") {
                for instrument in ctx.children(&chunk)? {
                    let instrument = instrument?;
                    if !is(&instrument, b"LIST") || !form(&instrument, b"lbin") {
                        out.metadata.diagnostics.push(instrument.unknown());
                        continue;
                    }
                    count(ctx, &instrument, out.instruments.len() + 1)?;
                    reserve::<BandInstrument>(ctx, &instrument, 1)?;
                    out.instruments
                        .push(BandInstrument::from_chunk(ctx, &instrument)?);
                }
            } else {
                out.metadata.diagnostics.push(chunk.unknown());
            }
        }
        Ok(out)
    }
}

impl BandInstrument {
    fn from_chunk(ctx: &ParseContext, root: &Chunk<'_>) -> Result<Self, ParseError> {
        let mut out = Self::default();
        let mut header = false;
        for chunk in ctx.children(root)? {
            let chunk = chunk?;
            if is(&chunk, b"bins") {
                let mut r = chunk.reader(ctx);
                out.patch = r.u32()?;
                out.assign_patch = r.u32()?;
                for range in &mut out.note_ranges {
                    *range = r.u32()?;
                }
                out.channel = r.u32()?;
                out.options = r.u32()?;
                out.pan = r.u8()?.min(127);
                out.volume = r.u8()?.min(127);
                out.transpose = r.i16()?;
                out.channel_priority = r.u32()?;
                header = true;
            } else if is(&chunk, b"LIST") && form(&chunk, b"DMRF") {
                out.reference = Some(parse_reference(ctx, &chunk)?);
            }
        }
        if !header {
            return Err(missing(ctx, root, "band instrument bins"));
        }
        Ok(out)
    }
}
