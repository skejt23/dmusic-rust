use super::*;
use crate::Guid;
use crate::metadata::Metadata;
use crate::riff::ParseLimits;

#[derive(Clone, Debug, Default)]
pub struct StyleFile {
    pub metadata: Metadata,
    pub time_signature: TimeSignature,
    pub tempo: f64,
    pub bands: Vec<BandFile>,
    pub parts: Vec<Part>,
    pub patterns: Vec<Pattern>,
}

#[derive(Clone, Debug, Default)]
pub struct Part {
    pub metadata: Metadata,
    pub time_signature: TimeSignature,
    pub variation_choices: [u32; 32],
    pub part_id: Guid,
    pub length_measures: u16,
    pub play_mode_flags: u8,
    pub invert_upper: u8,
    pub invert_lower: u8,
    pub notes: Vec<Note>,
    pub curves: Vec<Curve>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub grid_start: u32,
    pub variation: u32,
    pub duration: u32,
    pub time_offset: i16,
    pub music_value: u16,
    pub velocity: u8,
    pub time_range: u32,
    pub duration_range: u32,
    pub velocity_range: u8,
    pub inversion_id: u8,
    pub play_mode_flags: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Curve {
    pub grid_start: u32,
    pub variation: u32,
    pub duration: u32,
    pub reset_duration: u32,
    pub time_offset: i16,
    pub start_value: i16,
    pub end_value: i16,
    pub reset_value: i16,
    pub event_type: u8,
    pub curve_shape: u8,
    pub cc_data: u8,
    pub flags: u8,
}

#[derive(Clone, Debug, Default)]
pub struct Pattern {
    pub metadata: Metadata,
    pub time_signature: TimeSignature,
    pub groove_bottom: u8,
    pub groove_top: u8,
    pub embellishment: u16,
    pub length_measures: u16,
    pub rhythm: Vec<u32>,
    pub parts: Vec<PartReference>,
}

#[derive(Clone, Debug, Default)]
pub struct PartReference {
    pub metadata: Metadata,
    pub part_id: Guid,
    pub logical_part_id: u16,
    pub variation_lock_id: u8,
    pub subchord_level: u8,
    pub priority: u8,
    /// DirectMusic variation selection code, kept for forward compatibility.
    pub random_variation: u8,
}

/// Decode DirectMusic's compressed note timing/duration randomization range.
pub fn corrected_note_range(value: u8) -> u32 {
    match value {
        0..=190 => u32::from(value),
        191..=212 => (u32::from(value) - 190) * 5 + 190,
        213..=232 => (u32::from(value) - 212) * 10 + 300,
        _ => (u32::from(value) - 232) * 50 + 500,
    }
}

impl StyleFile {
    pub fn parse(bytes: &[u8]) -> Result<Self, ParseError> {
        Self::parse_with_limits(bytes, "<style>", ParseLimits::default())
    }
    pub fn parse_with_limits(
        bytes: &[u8],
        asset: impl Into<String>,
        limits: ParseLimits,
    ) -> Result<Self, ParseError> {
        let ctx = ParseContext::new(asset, limits);
        let root = ctx.root(bytes)?;
        require_form(&ctx, &root, b"DMST")?;
        let mut out = Self::default();
        let mut header = false;
        for chunk in ctx.children(&root)? {
            let chunk = chunk?;
            if out.metadata.read_chunk(&ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"styh") {
                let mut r = chunk.reader(&ctx);
                out.time_signature = TimeSignature::read(&mut r)?;
                out.tempo = r.f64()?;
                if !out.tempo.is_finite() || out.tempo <= 0.0 {
                    return Err(invalid(&ctx, &chunk, "tempo must be finite and positive"));
                }
                header = true;
            } else if is(&chunk, b"RIFF") && form(&chunk, b"DMBD") {
                count(&ctx, &chunk, out.bands.len() + 1)?;
                reserve::<BandFile>(&ctx, &chunk, 1)?;
                out.bands.push(BandFile::from_chunk(&ctx, &chunk)?);
            } else if is(&chunk, b"LIST") && form(&chunk, b"part") {
                count(&ctx, &chunk, out.parts.len() + 1)?;
                reserve::<Part>(&ctx, &chunk, 1)?;
                out.parts.push(Part::from_chunk(&ctx, &chunk)?);
            } else if is(&chunk, b"LIST") && form(&chunk, b"pttn") {
                count(&ctx, &chunk, out.patterns.len() + 1)?;
                reserve::<Pattern>(&ctx, &chunk, 1)?;
                out.patterns.push(Pattern::from_chunk(&ctx, &chunk)?);
            } else {
                out.metadata.diagnostics.push(chunk.unknown());
            }
        }
        if !header {
            return Err(missing(&ctx, &root, "style styh"));
        }
        for pattern in &out.patterns {
            for reference in &pattern.parts {
                if !out.parts.iter().any(|p| p.part_id == reference.part_id) {
                    return Err(invalid(
                        &ctx,
                        &root,
                        "pattern references a missing style part",
                    ));
                }
            }
        }
        Ok(out)
    }
}

impl Part {
    fn from_chunk(ctx: &ParseContext, root: &Chunk<'_>) -> Result<Self, ParseError> {
        let mut out = Self::default();
        let mut header = false;
        for chunk in ctx.children(root)? {
            let chunk = chunk?;
            if out.metadata.read_chunk(ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"prth") {
                let mut r = chunk.reader(ctx);
                out.time_signature = TimeSignature::read(&mut r)?;
                for choice in &mut out.variation_choices {
                    *choice = r.u32()?;
                }
                out.part_id = Guid::parse(&mut r)?;
                out.length_measures = r.u16()?;
                out.play_mode_flags = r.u8()?;
                out.invert_upper = r.u8()?;
                out.invert_lower = r.u8()?;
                header = true;
            } else if is(&chunk, b"note") {
                let mut r = chunk.reader(ctx);
                let size = r.u32()? as usize;
                let records = r.record_count(size, 22)?;
                count(ctx, &chunk, out.notes.len() + records)?;
                reserve::<Note>(ctx, &chunk, records)?;
                for _ in 0..records {
                    let mut item = r.take_reader(size)?;
                    out.notes.push(Note {
                        grid_start: item.u32()?,
                        variation: item.u32()?,
                        duration: item.u32()?,
                        time_offset: item.i16()?,
                        music_value: item.u16()?,
                        velocity: item.u8()?,
                        time_range: corrected_note_range(item.u8()?),
                        duration_range: corrected_note_range(item.u8()?),
                        velocity_range: item.u8()?,
                        inversion_id: item.u8()?,
                        play_mode_flags: item.u8()?,
                    });
                }
            } else if is(&chunk, b"crve") {
                let mut r = chunk.reader(ctx);
                let size = r.u32()? as usize;
                let records = r.record_count(size, 28)?;
                count(ctx, &chunk, out.curves.len() + records)?;
                reserve::<Curve>(ctx, &chunk, records)?;
                for _ in 0..records {
                    let mut item = r.take_reader(size)?;
                    out.curves.push(Curve {
                        grid_start: item.u32()?,
                        variation: item.u32()?,
                        duration: item.u32()?,
                        reset_duration: item.u32()?,
                        time_offset: item.i16()?,
                        start_value: item.i16()?,
                        end_value: item.i16()?,
                        reset_value: item.i16()?,
                        event_type: item.u8()?,
                        curve_shape: item.u8()?,
                        cc_data: item.u8()?,
                        flags: item.u8()?,
                    });
                }
            } else {
                out.metadata.diagnostics.push(chunk.unknown());
            }
        }
        if !header {
            return Err(missing(ctx, root, "part prth"));
        }
        Ok(out)
    }
}

impl Pattern {
    fn from_chunk(ctx: &ParseContext, root: &Chunk<'_>) -> Result<Self, ParseError> {
        let mut out = Self::default();
        let mut header = false;
        for chunk in ctx.children(root)? {
            let chunk = chunk?;
            if out.metadata.read_chunk(ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"ptnh") {
                let mut r = chunk.reader(ctx);
                out.time_signature = TimeSignature::read(&mut r)?;
                out.groove_bottom = r.u8()?;
                out.groove_top = r.u8()?;
                out.embellishment = r.u16()?;
                out.length_measures = r.u16()?;
                header = true;
            } else if is(&chunk, b"rhtm") {
                let mut r = chunk.reader(ctx);
                let records = r.record_count(4, 4)?;
                count(ctx, &chunk, out.rhythm.len() + records)?;
                reserve::<u32>(ctx, &chunk, records)?;
                for _ in 0..records {
                    out.rhythm.push(r.u32()?);
                }
            } else if is(&chunk, b"LIST") && form(&chunk, b"pref") {
                count(ctx, &chunk, out.parts.len() + 1)?;
                reserve::<PartReference>(ctx, &chunk, 1)?;
                let mut reference = PartReference::default();
                let mut reference_header = false;
                for sub in ctx.children(&chunk)? {
                    let sub = sub?;
                    if reference.metadata.read_chunk(ctx, &sub)? {
                        continue;
                    }
                    if is(&sub, b"prfc") {
                        let mut r = sub.reader(ctx);
                        reference.part_id = Guid::parse(&mut r)?;
                        reference.logical_part_id = r.u16()?;
                        reference.variation_lock_id = r.u8()?;
                        reference.subchord_level = r.u8()?;
                        reference.priority = r.u8()?;
                        reference.random_variation = if r.remaining() > 0 { r.u8()? } else { 0 };
                        reference_header = true;
                    }
                }
                if !reference_header {
                    return Err(missing(ctx, &chunk, "part reference prfc"));
                }
                out.parts.push(reference);
            }
        }
        if !header {
            return Err(missing(ctx, root, "pattern ptnh"));
        }
        Ok(out)
    }
}
