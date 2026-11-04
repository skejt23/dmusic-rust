use super::*;
use crate::Guid;
use crate::metadata::{Metadata, ObjectReference, parse_reference};
use crate::riff::ParseLimits;

#[derive(Clone, Debug, Default)]
pub struct SegmentFile {
    pub metadata: Metadata,
    pub header: SegmentHeader,
    /// Tracks and their events preserve file order, including equal-time events.
    pub tracks: Vec<Track>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentHeader {
    pub repeats: u32,
    pub length: u32,
    pub play_start: u32,
    pub loop_start: u32,
    pub loop_end: u32,
    pub resolution: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Track {
    pub header: Option<TrackHeader>,
    pub events: Vec<TrackEvent>,
    /// Unsupported track payload identifiers are visible to the caller.
    pub unsupported_chunks: Vec<FourCc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackHeader {
    pub class_id: Guid,
    pub position: u32,
    pub group: u32,
    pub chunk_id: FourCc,
    pub chunk_type: FourCc,
}

#[derive(Clone, Debug)]
pub enum TrackEvent {
    Tempo {
        time: i32,
        beats_per_minute: f64,
    },
    Command(Command),
    Chord(Chord),
    Style {
        time: i32,
        reference: ObjectReference,
    },
    Band {
        time: i32,
        band: BandFile,
    },
}

impl TrackEvent {
    /// Musical ticks; -1 is the reference's startup sentinel.
    pub fn time(&self) -> i32 {
        match self {
            Self::Tempo { time, .. } | Self::Style { time, .. } | Self::Band { time, .. } => *time,
            Self::Command(c) => c.time,
            Self::Chord(c) => c.time,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub time: i32,
    pub measure: u16,
    pub beat: u8,
    pub command: u8,
    pub groove_level: u8,
    pub groove_range: u8,
    pub repeat_mode: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chord {
    /// Global key root from the chord-track header, independent of subchord roots.
    pub key: u8,
    pub name: String,
    pub time: i32,
    pub measure: u16,
    pub beat: u8,
    pub silent: bool,
    pub subchords: Vec<SubChord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubChord {
    pub chord_pattern: u32,
    pub scale_pattern: u32,
    pub inversion_points: u32,
    pub levels: u32,
    pub chord_root: u8,
    pub scale_root: u8,
}

impl SegmentFile {
    pub fn parse(bytes: &[u8]) -> Result<Self, ParseError> {
        Self::parse_with_limits(bytes, "<segment>", ParseLimits::default())
    }
    pub fn parse_with_limits(
        bytes: &[u8],
        asset: impl Into<String>,
        limits: ParseLimits,
    ) -> Result<Self, ParseError> {
        let ctx = ParseContext::new(asset, limits);
        let root = ctx.root(bytes)?;
        require_form(&ctx, &root, b"DMSG")?;
        let mut out = Self::default();
        let mut header = false;
        for chunk in ctx.children(&root)? {
            let chunk = chunk?;
            if out.metadata.read_chunk(&ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"segh") {
                let mut r = chunk.reader(&ctx);
                out.header = SegmentHeader {
                    repeats: r.u32()?,
                    length: r.u32()?,
                    play_start: r.u32()?,
                    loop_start: r.u32()?,
                    loop_end: r.u32()?,
                    resolution: r.u32()?,
                };
                header = true;
            } else if is(&chunk, b"LIST") && form(&chunk, b"trkl") {
                for track in ctx.children(&chunk)? {
                    let track = track?;
                    if is(&track, b"RIFF") && form(&track, b"DMTK") {
                        count(&ctx, &track, out.tracks.len() + 1)?;
                        reserve::<Track>(&ctx, &track, 1)?;
                        out.tracks.push(Track::from_chunk(&ctx, &track)?);
                    } else {
                        out.metadata.diagnostics.push(track.unknown());
                    }
                }
            } else {
                out.metadata.diagnostics.push(chunk.unknown());
            }
        }
        if !header {
            return Err(missing(&ctx, &root, "segment segh"));
        }
        let h = out.header;
        if h.play_start > h.length
            || h.loop_start > h.length
            || h.loop_end > h.length
            || (h.loop_end != 0 && h.loop_start > h.loop_end)
        {
            return Err(invalid(
                &ctx,
                &root,
                "segment playback or loop offsets exceed length",
            ));
        }
        Ok(out)
    }
}

impl Track {
    fn from_chunk(ctx: &ParseContext, root: &Chunk<'_>) -> Result<Self, ParseError> {
        let mut out = Self::default();
        for chunk in ctx.children(root)? {
            let chunk = chunk?;
            if is(&chunk, b"trkh") {
                let mut r = chunk.reader(ctx);
                out.header = Some(TrackHeader {
                    class_id: Guid::parse(&mut r)?,
                    position: r.u32()?,
                    group: r.u32()?,
                    chunk_id: FourCc(r.u32()?.to_le_bytes()),
                    chunk_type: FourCc(r.u32()?.to_le_bytes()),
                });
            } else if is(&chunk, b"tetr") {
                let mut r = chunk.reader(ctx);
                let size = r.u32()? as usize;
                let records = r.record_count(size, 16)?;
                count(ctx, &chunk, out.events.len() + records)?;
                reserve::<TrackEvent>(ctx, &chunk, records)?;
                for _ in 0..records {
                    let mut item = r.take_reader(size)?;
                    let time = item.i32()?;
                    item.skip(4)?;
                    let tempo = item.f64()?;
                    if !tempo.is_finite() || tempo <= 0.0 {
                        return Err(invalid(ctx, &chunk, "tempo must be finite and positive"));
                    }
                    out.events.push(TrackEvent::Tempo {
                        time,
                        beats_per_minute: tempo,
                    });
                }
            } else if is(&chunk, b"cmnd") {
                let mut r = chunk.reader(ctx);
                let size = r.u32()? as usize;
                let records = r.record_count(size, 11)?;
                count(ctx, &chunk, out.events.len() + records)?;
                reserve::<TrackEvent>(ctx, &chunk, records)?;
                for _ in 0..records {
                    let mut item = r.take_reader(size)?;
                    let mut command = Command {
                        time: item.i32()?,
                        measure: item.u16()?,
                        beat: item.u8()?,
                        command: item.u8()?,
                        groove_level: item.u8()?,
                        groove_range: item.u8()?,
                        repeat_mode: item.u8()?,
                    };
                    if command.groove_range > 100 {
                        command.groove_range = 0;
                    }
                    command.groove_range &= !1;
                    if command.repeat_mode > 5 {
                        command.repeat_mode = 0;
                    }
                    out.events.push(TrackEvent::Command(command));
                }
            } else if is(&chunk, b"LIST") && form(&chunk, b"cord") {
                let mut key = 0;
                for item in ctx.children(&chunk)? {
                    let item = item?;
                    if is(&item, b"crdh") {
                        key = (item.reader(ctx).u32()? >> 24) as u8;
                    }
                }
                for chord in ctx.children(&chunk)? {
                    let chord = chord?;
                    if is(&chord, b"crdb") {
                        count(ctx, &chord, out.events.len() + 1)?;
                        reserve::<TrackEvent>(ctx, &chord, 1)?;
                        out.events
                            .push(TrackEvent::Chord(parse_chord(ctx, &chord, key)?));
                    }
                }
            } else if is(&chunk, b"LIST") && form(&chunk, b"sttr") {
                for style in ctx.children(&chunk)? {
                    let style = style?;
                    if !is(&style, b"LIST") || !form(&style, b"strf") {
                        continue;
                    }
                    let mut time = 0;
                    let mut reference = None;
                    for sub in ctx.children(&style)? {
                        let sub = sub?;
                        if is(&sub, b"stmp") {
                            time = sub.reader(ctx).i32()?;
                        } else if is(&sub, b"LIST") && form(&sub, b"DMRF") {
                            reference = Some(parse_reference(ctx, &sub)?);
                        }
                    }
                    let reference =
                        reference.ok_or_else(|| missing(ctx, &style, "style object reference"))?;
                    count(ctx, &style, out.events.len() + 1)?;
                    reserve::<TrackEvent>(ctx, &style, 1)?;
                    out.events.push(TrackEvent::Style { time, reference });
                }
            } else if is(&chunk, b"RIFF") && form(&chunk, b"DMBT") {
                for list in ctx.children(&chunk)? {
                    let list = list?;
                    if !is(&list, b"LIST") || !form(&list, b"lbdl") {
                        continue;
                    }
                    for band in ctx.children(&list)? {
                        let band = band?;
                        if !is(&band, b"LIST") || !form(&band, b"lbnd") {
                            continue;
                        }
                        let mut time = 0;
                        let mut value = None;
                        for sub in ctx.children(&band)? {
                            let sub = sub?;
                            if is(&sub, b"bdih") {
                                time = sub.reader(ctx).i32()?;
                            } else if is(&sub, b"RIFF") && form(&sub, b"DMBD") {
                                value = Some(BandFile::from_chunk(ctx, &sub)?);
                            }
                        }
                        let band_value =
                            value.ok_or_else(|| missing(ctx, &band, "embedded band"))?;
                        count(ctx, &band, out.events.len() + 1)?;
                        reserve::<TrackEvent>(ctx, &band, 1)?;
                        out.events.push(TrackEvent::Band {
                            time,
                            band: band_value,
                        });
                    }
                }
            } else {
                count(ctx, &chunk, out.unsupported_chunks.len() + 1)?;
                reserve::<FourCc>(ctx, &chunk, 1)?;
                out.unsupported_chunks.push(chunk.form.unwrap_or(chunk.id));
            }
        }
        Ok(out)
    }
}

fn parse_chord(ctx: &ParseContext, chunk: &Chunk<'_>, key: u8) -> Result<Chord, ParseError> {
    let mut r = chunk.reader(ctx);
    let size = r.u32()? as usize;
    if size < 40 {
        return Err(invalid(ctx, chunk, "chord record shorter than 40 bytes"));
    }
    let mut item = r.take_reader(size)?;
    let mut units = Vec::with_capacity(16);
    for _ in 0..16 {
        units.push(item.u16()?);
    }
    let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
    let name = String::from_utf16(&units[..end])
        .map_err(|_| chunk.error(ctx, ParseErrorKind::InvalidUtf16))?;
    let mut out = Chord {
        key,
        name,
        time: item.i32()?,
        measure: item.u16()?,
        beat: item.u8()?,
        silent: item.u8()? == 1,
        subchords: Vec::new(),
    };
    let records = r.u32()? as usize;
    let size = r.u32()? as usize;
    if size < 18 || records > 4 {
        return Err(invalid(ctx, chunk, "invalid subchord record size or count"));
    }
    count(ctx, chunk, records)?;
    reserve::<SubChord>(ctx, chunk, records)?;
    for _ in 0..records {
        let mut item = r.take_reader(size)?;
        out.subchords.push(SubChord {
            chord_pattern: item.u32()?,
            scale_pattern: item.u32()?,
            inversion_points: item.u32()?,
            levels: item.u32()?,
            chord_root: item.u8()?,
            scale_root: item.u8()?,
        });
    }
    Ok(out)
}
