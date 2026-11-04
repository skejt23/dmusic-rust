use super::*;
use crate::metadata::Metadata;
use crate::riff::ParseLimits;

/// A DLS collection, with checked pool offsets and region links.
#[derive(Clone, Debug, Default)]
pub struct DlsFile {
    pub metadata: Metadata,
    pub instruments: Vec<DlsInstrument>,
    /// Byte offsets from the beginning of the wave-pool list's child data.
    pub pool_table: Vec<u32>,
    pub waves: Vec<Wave>,
}

#[derive(Clone, Debug, Default)]
pub struct DlsInstrument {
    pub metadata: Metadata,
    pub bank: u32,
    pub patch: u32,
    pub regions: Vec<Region>,
    /// The first nonempty articulation list is retained unless a later Level 2
    /// list replaces it. An empty Level 2 list clears the selection.
    pub articulators: Vec<Articulator>,
}

#[derive(Clone, Debug, Default)]
pub struct Region {
    pub metadata: Metadata,
    pub range_low: u16,
    pub range_high: u16,
    pub velocity_low: u16,
    pub velocity_high: u16,
    pub key_group: u16,
    pub nonexclusive: bool,
    /// Absent sampling information is preserved for the playback consumer's
    /// policy. The C synthesizer uses zero defaults in that case.
    pub sample: Option<WaveSample>,
    pub link: WaveLink,
    pub articulators: Vec<Articulator>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaveLink {
    pub phase_master: bool,
    pub multi_channel: bool,
    pub phase_group: u16,
    pub channel: u32,
    pub table_index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaveSample {
    pub unity_note: u16,
    /// Signed cents. The C model stores the same bits in an unsigned word.
    pub fine_tune: i16,
    pub gain: i32,
    pub options: u32,
    /// All loop records are preserved; the reference uses only the first.
    pub loops: Vec<SampleLoop>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampleLoop {
    /// 0 is forward, 1 is a loop with release.
    pub kind: u32,
    pub start: u32,
    pub length: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Articulator {
    pub level: u8,
    pub connections: Vec<Connection>,
}

/// Raw DLS source, control, destination and transform codes are lossless.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Connection {
    pub source: u16,
    pub control: u16,
    pub destination: u16,
    pub transform: u16,
    pub scale: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaveFormat {
    Pcm16,
    MicrosoftAdpcm {
        samples_per_block: u16,
        coefficients: Vec<(i16, i16)>,
    },
}

#[derive(Clone, Debug)]
pub struct Wave {
    pub metadata: Metadata,
    pub format: WaveFormat,
    pub channels: u16,
    pub samples_per_second: u32,
    pub avg_bytes_per_second: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
    pub sample: Option<WaveSample>,
    pub data: Vec<u8>,
    pub pool_offset: u32,
    asset: String,
    offset: u64,
    max_decoded_bytes: usize,
}

impl DlsFile {
    pub fn parse(bytes: &[u8]) -> Result<Self, ParseError> {
        Self::parse_with_limits(bytes, "<DLS>", ParseLimits::default())
    }
    pub fn parse_with_limits(
        bytes: &[u8],
        asset: impl Into<String>,
        limits: ParseLimits,
    ) -> Result<Self, ParseError> {
        let ctx = ParseContext::new(asset, limits);
        let root = ctx.root(bytes)?;
        require_form(&ctx, &root, b"DLS ")?;
        let mut out = Self::default();
        let mut declared_instruments = None;
        let mut decoded_bytes = 0usize;
        for chunk in ctx.children(&root)? {
            let chunk = chunk?;
            if out.metadata.read_chunk(&ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"dlid") {
                out.metadata.guid = Some(crate::Guid::parse(&mut chunk.reader(&ctx))?);
            } else if is(&chunk, b"colh") {
                let value = chunk.reader(&ctx).u32()? as usize;
                count(&ctx, &chunk, value)?;
                declared_instruments = Some(value);
            } else if is(&chunk, b"ptbl") {
                let mut r = chunk.reader(&ctx);
                let size = r.u32()? as usize;
                let records = r.u32()? as usize;
                if size < 8 {
                    return Err(invalid(
                        &ctx,
                        &chunk,
                        "pool-table header shorter than 8 bytes",
                    ));
                }
                r.skip(size - 8)?;
                count(&ctx, &chunk, records)?;
                reserve::<u32>(&ctx, &chunk, records)?;
                if r.remaining() / 4 < records {
                    return Err(invalid(&ctx, &chunk, "pool table count exceeds chunk"));
                }
                for _ in 0..records {
                    out.pool_table.push(r.u32()?);
                }
            } else if is(&chunk, b"LIST") && form(&chunk, b"lins") {
                for instrument in ctx.children(&chunk)? {
                    let instrument = instrument?;
                    if is(&instrument, b"LIST") && form(&instrument, b"ins ") {
                        count(&ctx, &instrument, out.instruments.len() + 1)?;
                        reserve::<DlsInstrument>(&ctx, &instrument, 1)?;
                        out.instruments
                            .push(DlsInstrument::from_chunk(&ctx, &instrument)?);
                    }
                }
            } else if is(&chunk, b"LIST") && form(&chunk, b"wvpl") {
                for wave in ctx.children(&chunk)? {
                    let wave = wave?;
                    if !is(&wave, b"LIST") || !form(&wave, b"wave") {
                        continue;
                    }
                    count(&ctx, &wave, out.waves.len() + 1)?;
                    reserve::<Wave>(&ctx, &wave, 1)?;
                    let offset = wave
                        .offset
                        .checked_sub(chunk.data_offset())
                        .and_then(|v| u32::try_from(v).ok())
                        .ok_or_else(|| invalid(&ctx, &wave, "wave-pool offset overflow"))?;
                    let value = Wave::from_chunk(&ctx, &wave, offset)?;
                    let bytes = value
                        .decoded_sample_count()?
                        .checked_mul(4)
                        .ok_or_else(|| invalid(&ctx, &wave, "decoded byte count overflow"))?;
                    decoded_bytes = decoded_bytes
                        .checked_add(bytes)
                        .ok_or_else(|| invalid(&ctx, &wave, "total decoded bytes overflow"))?;
                    ctx.check_limit(
                        "decoded DLS bytes",
                        decoded_bytes,
                        ctx.limits.max_decoded_bytes,
                        wave.offset,
                    )?;
                    ctx.reserve_decoded(bytes, wave.offset)?;
                    out.waves.push(value);
                }
            } else {
                out.metadata.diagnostics.push(chunk.unknown());
            }
        }
        if declared_instruments != Some(out.instruments.len()) {
            return Err(invalid(
                &ctx,
                &root,
                "missing or inconsistent collection instrument count",
            ));
        }
        for pool in &out.pool_table {
            if !out.waves.iter().any(|w| w.pool_offset == *pool) {
                return Err(invalid(
                    &ctx,
                    &root,
                    "pool table points outside a wave chunk",
                ));
            }
        }
        for instrument in &mut out.instruments {
            for region in &mut instrument.regions {
                let wave_offset = out
                    .pool_table
                    .get(region.link.table_index as usize)
                    .ok_or_else(|| {
                        invalid(&ctx, &root, "region references a missing pool index")
                    })?;
                let wave = out
                    .waves
                    .iter()
                    .find(|w| w.pool_offset == *wave_offset)
                    .ok_or_else(|| invalid(&ctx, &root, "region references a missing wave"))?;
                if let Some(sample) = &region.sample
                    && wave.validate_loops(sample)?
                {
                    region
                        .metadata
                        .diagnostics
                        .push(wave.loop_tail_diagnostic());
                }
            }
        }
        Ok(out)
    }
    /// Resolve a pool-table index through its byte offset rather than assuming
    /// that the pool table and wave list have the same ordering.
    pub fn wave_index(&self, pool_index: u32) -> Option<usize> {
        let offset = *self.pool_table.get(pool_index as usize)?;
        self.waves.iter().position(|w| w.pool_offset == offset)
    }
    pub fn wave_for_link(&self, link: &WaveLink) -> Option<&Wave> {
        self.wave_index(link.table_index)
            .and_then(|i| self.waves.get(i))
    }
}

impl DlsInstrument {
    fn from_chunk(ctx: &ParseContext, root: &Chunk<'_>) -> Result<Self, ParseError> {
        let mut out = Self::default();
        let mut declared_regions = None;
        for chunk in ctx.children(root)? {
            let chunk = chunk?;
            if out.metadata.read_chunk(ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"dlid") {
                out.metadata.guid = Some(crate::Guid::parse(&mut chunk.reader(ctx))?);
            } else if is(&chunk, b"insh") {
                let mut r = chunk.reader(ctx);
                let records = r.u32()? as usize;
                count(ctx, &chunk, records)?;
                declared_regions = Some(records);
                out.bank = r.u32()?;
                out.patch = r.u32()?;
            } else if is(&chunk, b"LIST") && form(&chunk, b"lrgn") {
                for region in ctx.children(&chunk)? {
                    let region = region?;
                    if is(&region, b"LIST") && (form(&region, b"rgn ") || form(&region, b"rgn2")) {
                        count(ctx, &region, out.regions.len() + 1)?;
                        reserve::<Region>(ctx, &region, 1)?;
                        out.regions.push(Region::from_chunk(ctx, &region)?);
                    }
                }
            } else {
                read_articulators(ctx, &chunk, &mut out.articulators)?;
            }
        }
        if declared_regions != Some(out.regions.len()) {
            return Err(invalid(
                ctx,
                root,
                "missing or inconsistent instrument region count",
            ));
        }
        Ok(out)
    }
}

impl Region {
    fn from_chunk(ctx: &ParseContext, root: &Chunk<'_>) -> Result<Self, ParseError> {
        let mut out = Self::default();
        let mut header = false;
        let mut link = false;
        for chunk in ctx.children(root)? {
            let chunk = chunk?;
            if out.metadata.read_chunk(ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"rgnh") {
                let mut r = chunk.reader(ctx);
                out.range_low = r.u16()?;
                out.range_high = r.u16()?;
                out.velocity_low = r.u16()?;
                out.velocity_high = r.u16()?;
                out.nonexclusive = r.u16()? & 1 != 0;
                out.key_group = r.u16()?;
                if out.range_low > out.range_high
                    || out.range_high > 127
                    || out.velocity_low > out.velocity_high
                    || out.velocity_high > 127
                {
                    return Err(invalid(ctx, &chunk, "invalid MIDI region range"));
                }
                header = true;
            } else if is(&chunk, b"wlnk") {
                let mut r = chunk.reader(ctx);
                let flags = r.u16()?;
                out.link = WaveLink {
                    phase_master: flags & 1 != 0,
                    multi_channel: flags & 2 != 0,
                    phase_group: r.u16()?,
                    channel: r.u32()?,
                    table_index: r.u32()?,
                };
                link = true;
            } else if is(&chunk, b"wsmp") {
                out.sample = Some(parse_sample(ctx, &chunk)?);
            } else {
                read_articulators(ctx, &chunk, &mut out.articulators)?;
            }
        }
        if !header || !link {
            return Err(missing(ctx, root, "region rgnh and wlnk"));
        }
        Ok(out)
    }
}

fn read_articulators(
    ctx: &ParseContext,
    chunk: &Chunk<'_>,
    output: &mut Vec<Articulator>,
) -> Result<(), ParseError> {
    if !is(chunk, b"LIST") || !(form(chunk, b"lart") || form(chunk, b"lar2")) {
        return Ok(());
    }
    // The reference gates Level 1 lists on the current articulator count,
    // rather than remembering the highest level ever encountered. Level 2
    // always replaces the selection, including clearing it with an empty list.
    if !output.is_empty() && !form(chunk, b"lar2") {
        return Ok(());
    }
    output.clear();
    for art in ctx.children(chunk)? {
        let art = art?;
        let art_level = if is(&art, b"art1") {
            1
        } else if is(&art, b"art2") {
            2
        } else {
            continue;
        };
        count(ctx, &art, output.len() + 1)?;
        reserve::<Articulator>(ctx, &art, 1)?;
        let mut r = art.reader(ctx);
        let size = r.u32()? as usize;
        let records = r.u32()? as usize;
        if size < 8 {
            return Err(invalid(
                ctx,
                &art,
                "articulator header shorter than 8 bytes",
            ));
        }
        r.skip(size - 8)?;
        count(ctx, &art, records)?;
        reserve::<Connection>(ctx, &art, records)?;
        if records > r.remaining() / 12 {
            return Err(invalid(
                ctx,
                &art,
                "articulator connection count exceeds chunk",
            ));
        }
        let mut connections = Vec::new();
        for _ in 0..records {
            connections.push(Connection {
                source: r.u16()?,
                control: r.u16()?,
                destination: r.u16()?,
                transform: r.u16()?,
                scale: r.i32()?,
            });
        }
        output.push(Articulator {
            level: art_level,
            connections,
        });
    }
    Ok(())
}

fn parse_sample(ctx: &ParseContext, chunk: &Chunk<'_>) -> Result<WaveSample, ParseError> {
    let mut r = chunk.reader(ctx);
    let size = r.u32()? as usize;
    if size < 20 {
        return Err(invalid(
            ctx,
            chunk,
            "wave-sample header shorter than 20 bytes",
        ));
    }
    let mut out = WaveSample {
        unity_note: r.u16()?,
        fine_tune: r.i16()?,
        gain: r.i32()?,
        options: r.u32()?,
        loops: Vec::new(),
    };
    let loops = r.u32()? as usize;
    r.skip(size - 20)?;
    count(ctx, chunk, loops)?;
    reserve::<SampleLoop>(ctx, chunk, loops)?;
    if loops > r.remaining() / 16 {
        return Err(invalid(ctx, chunk, "sample loop count exceeds chunk"));
    }
    for _ in 0..loops {
        let size = r.u32()? as usize;
        if size < 16 {
            return Err(invalid(ctx, chunk, "sample loop shorter than 16 bytes"));
        }
        let mut item = r.take_reader(size - 4)?;
        out.loops.push(SampleLoop {
            kind: item.u32()?,
            start: item.u32()?,
            length: item.u32()?,
        });
    }
    Ok(out)
}

impl Wave {
    fn from_chunk(
        ctx: &ParseContext,
        root: &Chunk<'_>,
        pool_offset: u32,
    ) -> Result<Self, ParseError> {
        let mut metadata = Metadata::default();
        let mut format = None;
        let mut channels = 0;
        let mut samples_per_second = 0;
        let mut avg_bytes_per_second = 0;
        let mut block_align = 0;
        let mut bits_per_sample = 0;
        let mut data = None;
        let mut sample = None;
        let mut offset = root.offset;
        for chunk in ctx.children(root)? {
            let chunk = chunk?;
            if metadata.read_chunk(ctx, &chunk)? {
                continue;
            }
            if is(&chunk, b"fmt ") {
                let mut r = chunk.reader(ctx);
                let tag = r.u16()?;
                channels = r.u16()?;
                samples_per_second = r.u32()?;
                avg_bytes_per_second = r.u32()?;
                block_align = r.u16()?;
                bits_per_sample = r.u16()?;
                if channels == 0 || samples_per_second == 0 || block_align == 0 {
                    return Err(invalid(
                        ctx,
                        &chunk,
                        "zero wave rate, channels or block alignment",
                    ));
                }
                format = Some(match tag {
                    1 => {
                        if bits_per_sample != 16 {
                            return Err(chunk.error(
                                ctx,
                                ParseErrorKind::Unsupported("only 16-bit PCM is supported".into()),
                            ));
                        }
                        if u32::from(block_align) != u32::from(channels) * 2 {
                            return Err(invalid(
                                ctx,
                                &chunk,
                                "PCM block alignment differs from channel sample width",
                            ));
                        }
                        WaveFormat::Pcm16
                    }
                    2 => {
                        if channels != 1 || bits_per_sample != 4 {
                            return Err(chunk.error(
                                ctx,
                                ParseErrorKind::Unsupported(
                                    "only mono 4-bit Microsoft ADPCM is supported".into(),
                                ),
                            ));
                        }
                        let extension = r.u16()? as usize;
                        let mut ext = r.take_reader(extension)?;
                        let samples_per_block = ext.u16()?;
                        let n = ext.u16()? as usize;
                        if n != 7 {
                            return Err(chunk.error(
                                ctx,
                                ParseErrorKind::Unsupported(
                                    "ADPCM requires seven coefficient pairs".into(),
                                ),
                            ));
                        }
                        let mut coefficients = Vec::with_capacity(n);
                        for _ in 0..n {
                            coefficients.push((ext.i16()?, ext.i16()?));
                        }
                        if block_align < 7
                            || u32::from(samples_per_block) != (u32::from(block_align) - 7) * 2 + 2
                        {
                            return Err(invalid(ctx, &chunk, "ADPCM block/sample count mismatch"));
                        }
                        WaveFormat::MicrosoftAdpcm {
                            samples_per_block,
                            coefficients,
                        }
                    }
                    _ => {
                        return Err(chunk.error(
                            ctx,
                            ParseErrorKind::Unsupported(format!("wave format {tag}")),
                        ));
                    }
                });
            } else if is(&chunk, b"data") {
                ctx.reserve_decoded(chunk.data.len(), chunk.offset)?;
                data = Some(chunk.data.to_vec());
                offset = chunk.data_offset();
            } else if is(&chunk, b"wsmp") {
                sample = Some(parse_sample(ctx, &chunk)?);
            }
        }
        let format = format.ok_or_else(|| missing(ctx, root, "wave fmt "))?;
        let data = data.ok_or_else(|| missing(ctx, root, "wave data"))?;
        if matches!(format, WaveFormat::MicrosoftAdpcm { .. }) && block_align != 0 {
            let tail = data.len() % usize::from(block_align);
            if tail != 0 {
                metadata
                    .diagnostics
                    .push(root.diagnostic(crate::DiagnosticKind::TrailingBytes(tail)));
            }
        }
        let mut out = Self {
            metadata,
            format,
            channels,
            samples_per_second,
            avg_bytes_per_second,
            block_align,
            bits_per_sample,
            sample,
            data,
            pool_offset,
            asset: ctx.asset.clone(),
            offset,
            max_decoded_bytes: ctx.limits.max_decoded_bytes,
        };
        out.decoded_sample_count()?;
        if let Some(sample) = &out.sample
            && out.validate_loops(sample)?
        {
            out.metadata.diagnostics.push(out.loop_tail_diagnostic());
        }
        Ok(out)
    }
    fn error(&self, text: &str) -> ParseError {
        ParseError {
            asset: self.asset.clone(),
            offset: self.offset,
            context: vec![FourCc(*b"wave"), FourCc(*b"data")],
            kind: ParseErrorKind::InvalidValue(text.into()),
        }
    }
    /// Number of scalar samples. PCM channels are interleaved; ADPCM is mono.
    pub fn decoded_sample_count(&self) -> Result<usize, ParseError> {
        if self.block_align == 0 || self.channels == 0 {
            return Err(self.error("zero block alignment or channels"));
        }
        let samples = match &self.format {
            WaveFormat::Pcm16 => {
                if self.bits_per_sample != 16
                    || usize::from(self.block_align) != usize::from(self.channels) * 2
                {
                    return Err(self.error("inconsistent PCM format"));
                }
                if !self
                    .data
                    .len()
                    .is_multiple_of(usize::from(self.block_align))
                {
                    return Err(self.error("partial trailing PCM frame"));
                }
                self.data.len() / 2
            }
            WaveFormat::MicrosoftAdpcm {
                samples_per_block,
                coefficients,
            } => {
                if self.channels != 1
                    || self.block_align < 7
                    || coefficients.len() != 7
                    || u32::from(*samples_per_block) != (u32::from(self.block_align) - 7) * 2 + 2
                {
                    return Err(self.error("inconsistent Microsoft ADPCM format"));
                }
                for block in self.data.chunks_exact(usize::from(self.block_align)) {
                    if usize::from(block[0]) >= coefficients.len() {
                        return Err(self.error("ADPCM predictor index exceeds coefficient table"));
                    }
                }
                (self.data.len() / usize::from(self.block_align))
                    .checked_mul(usize::from(*samples_per_block))
                    .ok_or_else(|| self.error("decoded sample count overflow"))?
            }
        };
        let bytes = samples
            .checked_mul(4)
            .ok_or_else(|| self.error("decoded bytes overflow"))?;
        if bytes > self.max_decoded_bytes {
            let mut e = self.error("decoded resource limit exceeded");
            e.kind = ParseErrorKind::LimitExceeded {
                limit: "decoded wave bytes".into(),
                value: bytes,
                maximum: self.max_decoded_bytes,
            };
            return Err(e);
        }
        Ok(samples)
    }
    fn loop_tail_diagnostic(&self) -> crate::Diagnostic {
        crate::Diagnostic {offset:self.offset,context:vec![FourCc(*b"wave"),FourCc(*b"wsmp")],kind:crate::DiagnosticKind::Unsupported(
            "sample loop extends into a partial ADPCM block ignored by the reference decoder; preparation must clamp to decoded frames".into())}
    }
    fn validate_loops(&self, sample: &WaveSample) -> Result<bool, ParseError> {
        let frames = self.decoded_sample_count()? / usize::from(self.channels);
        let tail = self.data.len() % usize::from(self.block_align);
        let partial_frames =
            if matches!(self.format, WaveFormat::MicrosoftAdpcm { .. }) && tail >= 7 {
                2 + (tail - 7) * 2
            } else {
                0
            };
        let mut truncated = false;
        for l in &sample.loops {
            let end = u64::from(l.start) + u64::from(l.length);
            if l.length == 0 || end > (frames + partial_frames) as u64 {
                return Err(self.error("sample loop exceeds encoded wave frames"));
            }
            truncated |= end > frames as u64;
        }
        Ok(truncated)
    }
    /// Decode using the reference's exact `i16 / 32767.0` normalization.
    /// Consequently the minimum signed sample is slightly less than -1.0.
    /// The reference ignores a final partial ADPCM block. Parsing records its
    /// byte count in `metadata.diagnostics`; it contributes no decoded samples.
    pub fn decode(&self) -> Result<Vec<f32>, ParseError> {
        let samples = self.decoded_sample_count()?;
        let mut output = Vec::with_capacity(samples);
        match &self.format {
            WaveFormat::Pcm16 => {
                for bytes in self.data.as_chunks::<2>().0 {
                    output.push(f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32767.0);
                }
            }
            WaveFormat::MicrosoftAdpcm { coefficients, .. } => {
                const ADAPT: [i64; 16] = [
                    230, 230, 230, 230, 307, 409, 512, 614, 768, 614, 512, 409, 307, 230, 230, 230,
                ];
                for block in self.data.chunks_exact(usize::from(self.block_align)) {
                    let (c1, c2) = coefficients[usize::from(block[0])];
                    let mut delta = i64::from(i16::from_le_bytes([block[1], block[2]]));
                    let mut a = i64::from(i16::from_le_bytes([block[3], block[4]]));
                    let mut b = i64::from(i16::from_le_bytes([block[5], block[6]]));
                    output.push(b as f32 / 32767.0);
                    output.push(a as f32 / 32767.0);
                    for byte in &block[7..] {
                        for raw in [byte >> 4, byte & 15] {
                            let nibble = if raw & 8 != 0 {
                                i64::from(raw) - 16
                            } else {
                                i64::from(raw)
                            };
                            let prediction =
                                (i64::from(c1) * a + i64::from(c2) * b) / 256 + nibble * delta;
                            let value = prediction.clamp(-32768, 32767);
                            output.push(value as f32 / 32767.0);
                            b = a;
                            a = value;
                            delta = (ADAPT[usize::from(raw)] * delta / 256).max(16);
                            if delta > i64::from(i32::MAX) / 768 {
                                return Err(self.error(
                                    "ADPCM delta exceeds the reference's defined arithmetic range",
                                ));
                            }
                        }
                    }
                }
            }
        }
        Ok(output)
    }
}
