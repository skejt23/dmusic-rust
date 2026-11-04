//! DLS generator preparation translated from dmusic src/util/Tsf.c and the
//! its synthesizer's region and envelope conversion (pinned b73b270b).
use crate::{
    formats::{Articulator, Connection, DlsFile, Region},
    performance::PlaybackError,
};
use std::{
    collections::{HashMap, HashSet},
    mem::{align_of, size_of},
    sync::Arc,
};

const MAX_PREPARATION_CONNECTIONS: usize = 1_000_000;
const MAX_PREPARATION_RECORDS: usize = 1_000_000;
const MAX_PREPARATION_DIAGNOSTICS: usize = 1024;
// Conservative logical charge for a message allocation, String slot, compact
// deduplication key and spare Vec/hash-table capacity. This is an accounting
// ceiling, not a measurement of allocator-specific heap bookkeeping.
const DIAGNOSTIC_SLOT_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum PreparationDiagnostic {
    LoopClamp { end: u64, frames: usize },
    Controlled { source: u16, destination: u16 },
    Ignored { source: u16, destination: u16 },
    Transform(u16),
    IgnoredKeyPitch,
}
impl PreparationDiagnostic {
    fn message(self) -> String {
        match self {
            Self::LoopClamp { end, frames } => {
                format!("Clamped region loop {end} to its own {frames} decoded frames")
            }
            Self::Controlled {
                source,
                destination,
            } => format!("Reference ignores controlled DLS connection {source} -> {destination}"),
            Self::Ignored {
                source,
                destination,
            } => format!("Reference ignores DLS modulator/effect {source} -> {destination}"),
            Self::IgnoredKeyPitch => {
                "DLS key-number-to-pitch connection is ignored, as in Windows DirectMusic".into()
            }
            Self::Transform(transform) => {
                format!("Reference ignores DLS transform 0x{transform:04x}")
            }
        }
    }
}
#[derive(Default)]
struct PreparationDiagnostics {
    seen: HashSet<PreparationDiagnostic>,
    messages: Vec<String>,
    suppressed: bool,
}
impl PreparationDiagnostics {
    fn record(&mut self, key: PreparationDiagnostic) {
        if self.seen.contains(&key) {
            return;
        }
        if self.seen.len() >= MAX_PREPARATION_DIAGNOSTICS {
            if !self.suppressed {
                self.messages.push(
                    "Further distinct DLS preparation diagnostics suppressed after 1024 messages"
                        .into(),
                );
                self.suppressed = true;
            }
            return;
        }
        self.seen.insert(key);
        self.messages.push(key.message());
    }
}
fn supported_generator(source: u16, destination: u16) -> bool {
    matches!(
        (source, destination),
        (1, 3)
            | (1, 1)
            | (9, 3)
            | (5, 3)
            | (0, 4)
            | (0, 0x206)
            | (0, 0x207)
            | (0, 0x209)
            | (0, 0x20b)
            | (0, 0x20c)
            | (0, 0x20a)
            | (0, 0x30a)
            | (0, 0x30b)
            | (0, 0x30d)
            | (0, 0x30f)
            | (0, 0x310)
            | (0, 0x30e)
            | (0, 0x500)
            | (0, 0x501)
            | (0, 0x104)
            | (0, 0x105)
            | (0, 0x114)
            | (0, 0x115)
    )
}
fn connection_diagnostics(connection: &Connection) -> usize {
    if connection.control != 0 {
        return 1;
    }
    usize::from(!supported_generator(
        connection.source,
        connection.destination,
    )) + usize::from(connection.transform != 0)
}
fn checked_add(left: usize, right: usize) -> Result<usize, PlaybackError> {
    left.checked_add(right)
        .ok_or(PlaybackError::CapacityExceeded(
            "DLS preparation size arithmetic",
        ))
}
fn checked_mul(left: usize, right: usize) -> Result<usize, PlaybackError> {
    left.checked_mul(right)
        .ok_or(PlaybackError::CapacityExceeded(
            "DLS preparation size arithmetic",
        ))
}
fn arc_allocation_bytes<T>() -> Result<usize, PlaybackError> {
    // Two strong/weak reference counters, alignment slack and a conservative
    // fixed allocation charge, in addition to the actual Rust object layout.
    checked_add(
        checked_add(size_of::<T>(), 2 * size_of::<usize>())?,
        align_of::<T>() + 32,
    )
}

fn articulation_counts(arts: &[Articulator]) -> Result<(usize, usize), PlaybackError> {
    // Empty articulators still cost an application/visit per region.
    let mut connections = arts.len();
    if connections > MAX_PREPARATION_CONNECTIONS {
        return Err(PlaybackError::CapacityExceeded(
            "DLS articulation preparation work",
        ));
    }
    let mut diagnostics = 0;
    for art in arts {
        connections = checked_add(connections, art.connections.len())?;
        if connections > MAX_PREPARATION_CONNECTIONS {
            return Err(PlaybackError::CapacityExceeded(
                "DLS articulation preparation work",
            ));
        }
        for connection in &art.connections {
            diagnostics = checked_add(diagnostics, connection_diagnostics(connection))?
                .min(MAX_PREPARATION_DIAGNOSTICS + 1);
        }
    }
    Ok((connections, diagnostics))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct EnvelopeParameters {
    pub delay: f32,
    pub attack: f32,
    pub hold: f32,
    pub decay: f32,
    pub sustain: f32,
    pub release: f32,
    pub dm_release: f32,
}
impl Default for EnvelopeParameters {
    fn default() -> Self {
        Self {
            delay: -12000.,
            attack: -12000.,
            hold: -12000.,
            decay: -12000.,
            sustain: 0.,
            release: -12000.,
            dm_release: 0.,
        }
    }
}
impl EnvelopeParameters {
    fn convert(&mut self, amplitude: bool) {
        self.delay = seconds(self.delay.clamp(-12000., 5000.));
        self.attack = seconds(self.attack.clamp(-12000., 8000.));
        self.hold = seconds(self.hold.clamp(-12000., 5000.));
        self.decay = seconds(self.decay.clamp(-12000., 8000.));
        self.dm_release = 2f32
            .powf(self.release.clamp(-12000., 8000.) / 1200.)
            .max(0.001);
        self.release = seconds(self.release.clamp(-12000., 8000.));
        self.sustain = if amplitude {
            super::gain(-self.sustain.clamp(0., 1440.) / 10.)
        } else {
            1. - self.sustain.clamp(0., 1000.) / 1000.
        };
    }
}
fn seconds(cents: f32) -> f32 {
    if cents < -11950. {
        0.
    } else {
        2.0f32.powf(cents / 1200.)
    }
}

#[derive(Debug)]
pub(crate) struct PreparedPreset {
    pub regions: Vec<Arc<PreparedRegion>>,
    pub diagnostics: Vec<String>,
}
#[derive(Debug)]
pub(crate) struct PreparedRegion {
    pub samples: Arc<[f32]>,
    pub sample_rate: u32,
    pub key_low: u16,
    pub key_high: u16,
    pub velocity_low: u16,
    pub velocity_high: u16,
    pub group: u16,
    pub root: i32,
    pub keytrack: i32,
    pub tune: i32,
    pub attenuation: f32,
    pub attenuation_tenths: i32,
    pub pan: f32,
    // Fixed speaker placement; phase-master timing is not handled here.
    pub fixed_output_channel: Option<usize>,
    pub loop_start: usize,
    pub loop_end: usize,
    pub loop_release: bool,
    pub looping: bool,
    // Exact integer DLS EG level; legacy amplitude parameters stay unchanged.
    pub dm_sustain_units: Option<u16>,
    pub dm_decay_timecents: Option<i32>,
    pub dm_attack_timecents: Option<i32>,
    pub dm_attack_raw: Option<i32>,
    pub dm_decay_raw: Option<i32>,
    pub dm_delay_raw: Option<i32>,
    pub dm_hold_raw: Option<i32>,
    pub dm_release_timecents: Option<i32>,
    pub dm_decay_connections: bool,
    pub amp: EnvelopeParameters,
    pub modulation: EnvelopeParameters,
    // Authored EG2 pitch profile with immediate stages.
    pub(super) dm_eg2: Option<DmEg2>,
    // Set from the authored articulation and WSMP, before normalization/clamping.
    pub finite_filter_authored: bool,
    pub finite_filter_lifecycle_authored: bool,
    // Immutable prepared coefficients; per-voice state is created at note-on.
    pub(super) finite_filter_coefficients: Option<super::envelope::FiniteFilterCoefficients>,
    pub filter_cutoff: i32,
    pub filter_enabled: bool,
    pub filter_q: i32,
    pub dm_pitch_lfo: Option<Connection>,
    pub dm_pitch_lfo_count: u8,
    pub mod_lfo_pitch: i32,
    pub vib_lfo_pitch: i32,
    pub mod_env_pitch: i32,
    // Seven-connection authored EG2 pitch attack; checked before conversion.
    pub dm_eg2_attack_authored: bool,
    pub mod_lfo_volume: i32,
    pub mod_lfo_cc1_volume: i32,
    pub mod_lfo_delay: f32,
    pub mod_lfo_frequency: i32,
    pub dm_lfo_frequency: Option<i32>,
    pub dm_lfo_delay: Option<i32>,
    pub vib_lfo_delay: f32,
    pub vib_lfo_frequency: i32,
    pub dm_vib_frequency: Option<i32>,
    pub dm_vib_delay: Option<i32>,
}
// Ordinary mono wave link: no phase-master/multichannel flag, no phase group,
// channel 1. Only this link type uses the finite-filter and EG2 paths.
// The parser exposes the two defined flags; reserved raw bits are not kept.
fn finite_filter_ordinary_link(link: &crate::formats::WaveLink) -> bool {
    !link.phase_master && !link.multi_channel && link.phase_group == 0 && link.channel == 1
}

// Inspect the effective raw articulation before clamping or envelope conversion.
#[derive(Clone, Copy, Debug)]
pub(super) struct DmEg2 {
    pub depth_cents: i32,
    pub sustain_units: u16,
    pub level: f32,
    pub ratio: f64,
}
fn dm_eg2(arts: &[Articulator]) -> Option<DmEg2> {
    if arts.len() != 1 || arts[0].level != 1 || arts[0].connections.len() != 11 {
        return None;
    }
    let mut mask = 0u16;
    let mut depth_cents = 0;
    let mut sustain_units = 0u16;
    for c in &arts[0].connections {
        if c.control != 0 || c.transform != 0 {
            return None;
        }
        let bit = match (c.source, c.destination) {
            (5, 3) if (-1200..=1200).contains(&(c.scale >> 16)) => {
                depth_cents = c.scale >> 16;
                1 << 10
            }
            (0, 0x206) if c.scale == i32::MIN => 1 << 0,
            (0, 0x207) if c.scale == i32::MIN => 1 << 1,
            (0, 0x20a) if c.scale == 1000 << 16 => 1 << 2,
            (0, 0x209) if c.scale == -1200 << 16 => 1 << 3,
            (0, 0x30f) if c.scale == i32::MIN => 1 << 4,
            (0, 0x30a) if c.scale == i32::MIN => 1 << 5,
            (0, 0x310) if c.scale == i32::MIN => 1 << 6,
            (0, 0x30b) if c.scale == i32::MIN => 1 << 7,
            (0, 0x30e) if c.scale & 0xffff == 0 && (1..=1000).contains(&(c.scale >> 16)) => {
                sustain_units = (c.scale >> 16) as u16;
                1 << 8
            }
            (0, 0x30d) if c.scale == i32::MIN || c.scale == -1200 << 16 => 1 << 9,
            _ => return None,
        };
        if mask & bit != 0 {
            return None;
        }
        mask |= bit;
    }
    if mask != 0x7ff {
        return None;
    }
    // Same f32 level conversion as the generic EG2 parameters.
    // Truncate the destination product, not the prepared held level.
    let level = 1. - f32::from(1000 - sustain_units) / 1000.;
    let cents = f64::from((level * depth_cents as f32).trunc());
    let octave = (cents / 1200.).trunc();
    let remaining = cents - octave * 1200.;
    let semitones = (remaining / 100.).trunc();
    let fine = remaining - semitones * 100.;
    // Static sampler pitch-factor quantization, computed once; the caller only
    // uses this path when source and output rates match.
    let quantized = |c: f64| {
        let o = (c / 1200.).floor();
        let m = (2f64.powf(c.rem_euclid(1200.) / 1200.) * 4096.).floor();
        (m * 2f64.powf(o)).floor() / 4096.
    };
    let ratio =
        (quantized(semitones * 100.) * quantized(fine) * 2f64.powf(octave) * 4096.).floor() / 4096.;
    Some(DmEg2 {
        depth_cents,
        sustain_units,
        level,
        ratio,
    })
}

fn finite_filter_authored_articulation(arts: &[Articulator], integral_cutoff: bool) -> bool {
    if arts.len() != 1 || !matches!(arts[0].level, 1 | 2) || arts[0].connections.len() != 6 {
        return false;
    }
    let c = &arts[0].connections;
    let static_route = |c: &Connection, destination: u16, scale: i32| {
        c.source == 0
            && c.control == 0
            && c.transform == 0
            && c.destination == destination
            && c.scale == scale
    };
    static_route(&c[0], 0x206, i32::MIN)
        && static_route(&c[1], 0x207, i32::MIN)
        && static_route(&c[2], 0x20a, 1000 << 16)
        && static_route(&c[3], 0x209, -1200 << 16)
        && static_route(&c[4], 0x500, c[4].scale)
        && (!integral_cutoff || c[4].scale & 0xffff == 0)
        && (1500..=13500).contains(&(c[4].scale >> 16))
        && static_route(&c[5], 0x501, c[5].scale)
        && c[5].scale & 0xffff == 0
        && (0..=960).contains(&(c[5].scale >> 16))
}

// Matches the exact seven-connection EG2 pitch attack articulation. DLS1 and
// DLS2 versions behave identically in Windows DirectMusic.
// Extra routes, EG1 stages and fractional depths are not supported here.
fn dm_eg2_attack_articulation(arts: &[Articulator]) -> bool {
    if arts.len() != 1 || !matches!(arts[0].level, 1 | 2) || arts[0].connections.len() != 7 {
        return false;
    }
    let expected = [
        (0, 0x206, i32::MIN),
        (0, 0x207, i32::MIN),
        (0, 0x20a, 1000 << 16),
        (0, 0x209, -1200 << 16),
        (5, 3, 1200 << 16),
        (0, 0x30a, -1200 << 16),
        (0, 0x30e, 1000 << 16),
    ];
    arts[0]
        .connections
        .iter()
        .zip(expected)
        .all(|(c, (source, destination, scale))| {
            c.source == source
                && c.destination == destination
                && c.scale == scale
                && c.control == 0
                && c.transform == 0
        })
}

impl PreparedPreset {
    /// Conservative preparation/storage charge, checked before allocating
    /// regions. Includes the temporary wave index and bounded diagnostics.
    /// Shared decoded samples are charged separately by the loader.
    pub(crate) fn estimated_bytes(
        file: &DlsFile,
        instrument_index: usize,
    ) -> Result<usize, PlaybackError> {
        let instrument = file
            .instruments
            .get(instrument_index)
            .ok_or_else(|| PlaybackError::InvalidData("instrument index outside DLS".into()))?;
        if instrument.regions.len() > MAX_PREPARATION_RECORDS
            || file.waves.len() > MAX_PREPARATION_RECORDS
        {
            return Err(PlaybackError::CapacityExceeded("DLS preparation records"));
        }
        let inherited = if instrument
            .regions
            .iter()
            .any(|region| region.articulators.is_empty())
        {
            articulation_counts(&instrument.articulators)?
        } else {
            (0, 0)
        };
        let mut work = 0usize;
        let mut diagnostics = 0usize;
        for region in &instrument.regions {
            let (connections, messages) = if region.articulators.is_empty() {
                inherited
            } else {
                articulation_counts(&region.articulators)?
            };
            work = checked_add(work, connections)?;
            if work > MAX_PREPARATION_CONNECTIONS {
                return Err(PlaybackError::CapacityExceeded(
                    "DLS articulation preparation work",
                ));
            }
            diagnostics = checked_add(diagnostics, messages)?.min(MAX_PREPARATION_DIAGNOSTICS + 1);
            if let Some(sample) = &region.sample {
                diagnostics = checked_add(diagnostics, usize::from(!sample.loops.is_empty()))?
                    .min(MAX_PREPARATION_DIAGNOSTICS + 1);
            }
        }
        let per_region = checked_add(
            arc_allocation_bytes::<PreparedRegion>()?,
            size_of::<Arc<PreparedRegion>>(),
        )?;
        let mut total = checked_add(
            arc_allocation_bytes::<Self>()?,
            checked_mul(instrument.regions.len(), per_region)?,
        )?;
        if !instrument.regions.is_empty() {
            total = checked_add(
                total,
                checked_add(
                    checked_mul(file.waves.len(), 64)?,
                    size_of::<HashMap<u32, usize>>(),
                )?,
            )?;
        }
        if diagnostics != 0 {
            let slots = checked_add(diagnostics.min(MAX_PREPARATION_DIAGNOSTICS), 1)?;
            total = checked_add(total, checked_mul(slots, DIAGNOSTIC_SLOT_BYTES)?)?;
        }
        Ok(total)
    }
    pub(crate) fn from_dls(
        file: &DlsFile,
        samples: &[Arc<[f32]>],
        instrument_index: usize,
    ) -> Result<Self, PlaybackError> {
        // Direct internal callers receive the same work bound as Loader callers.
        Self::estimated_bytes(file, instrument_index)?;
        let instrument = file
            .instruments
            .get(instrument_index)
            .ok_or_else(|| PlaybackError::InvalidData("instrument index outside DLS".into()))?;
        let mut output = Self {
            regions: Vec::with_capacity(instrument.regions.len()),
            diagnostics: Vec::new(),
        };
        let mut diagnostics = PreparationDiagnostics::default();
        let mut wave_indices = HashMap::with_capacity(if instrument.regions.is_empty() {
            0
        } else {
            file.waves.len()
        });
        if !instrument.regions.is_empty() {
            for (index, wave) in file.waves.iter().enumerate() {
                wave_indices.entry(wave.pool_offset).or_insert(index);
            }
        }
        for region in &instrument.regions {
            let index = file
                .pool_table
                .get(region.link.table_index as usize)
                .and_then(|offset| wave_indices.get(offset))
                .copied()
                .ok_or_else(|| PlaybackError::InvalidData("missing DLS pool-table link".into()))?;
            let wave = &file.waves[index];
            if wave.channels != 1 {
                return Err(PlaybackError::Unsupported(
                    "reference DLS synthesizer requires mono samples".into(),
                ));
            }
            let sample = samples
                .get(index)
                .ok_or_else(|| PlaybackError::InvalidData("decoded sample missing".into()))?
                .clone();
            let mut prepared =
                PreparedRegion::new(region, sample, wave.samples_per_second, &mut diagnostics);
            let arts = if region.articulators.is_empty() {
                &instrument.articulators
            } else {
                &region.articulators
            };
            prepared.dm_eg2 = if finite_filter_ordinary_link(&region.link)
                && region.sample.as_ref().is_some_and(|s| {
                    s.unity_note == 60
                        && s.fine_tune == 0
                        && s.gain == 0
                        && s.options == 0
                        && s.loops.is_empty()
                })
                && matches!(wave.format, crate::formats::WaveFormat::Pcm16)
                && wave.channels == 1
                && wave.samples_per_second == 22050
            {
                dm_eg2(arts)
            } else {
                None
            };
            prepared.finite_filter_authored = finite_filter_ordinary_link(&region.link)
                && region.sample.as_ref().is_some_and(|s| {
                    s.unity_note == 60
                        && s.fine_tune == 0
                        && s.gain == 0
                        && s.options == 0
                        && s.loops.is_empty()
                })
                && matches!(wave.format, crate::formats::WaveFormat::Pcm16)
                && wave.channels == 1
                && matches!(wave.samples_per_second, 22050 | 44100 | 48000)
                && finite_filter_authored_articulation(arts, false);
            prepared.finite_filter_lifecycle_authored = prepared.finite_filter_authored
                && matches!(wave.samples_per_second, 22050 | 44100 | 48000)
                && finite_filter_authored_articulation(arts, false);
            prepared.dm_eg2_attack_authored = finite_filter_ordinary_link(&region.link)
                && region.sample.as_ref().is_some_and(|s| {
                    s.unity_note == 60
                        && s.fine_tune == 0
                        && s.gain == 0
                        && s.options == 0
                        && s.loops.is_empty()
                })
                && matches!(wave.format, crate::formats::WaveFormat::Pcm16)
                && wave.channels == 1
                && wave.samples_per_second == 22050
                && prepared.samples.len() == 22050
                && dm_eg2_attack_articulation(arts);
            for art in arts {
                prepared.apply(art, &mut diagnostics);
            }
            // Decide fixed speaker placement from the authored data, before EG
            // conversion/normalization can hide an unsupported route.
            let absent_or_immediate = |raw: Option<i32>| raw.is_none_or(|v| v == i32::MIN);
            let full_raw_sustain = arts
                .iter()
                .flat_map(|art| &art.connections)
                .rfind(|c| c.destination == 0x20a)
                .is_none_or(|c| {
                    c.source == 0 && c.control == 0 && c.transform == 0 && c.scale == 1000 * 65536
                });
            let no_raw_pan = arts
                .iter()
                .flat_map(|art| &art.connections)
                .filter(|c| c.destination == 4)
                .all(|c| c.source == 0 && c.control == 0 && c.transform == 0 && c.scale == 0);
            let static_routes = arts.iter().flat_map(|art| &art.connections).all(|c| {
                c.source == 0
                    && c.control == 0
                    && c.transform == 0
                    && matches!(
                        c.destination,
                        4 | 0x206 | 0x207 | 0x209 | 0x20a | 0x20b | 0x20c | 0x500 | 0x501
                    )
            });
            let authored_tune = region.sample.as_ref().map_or(0, |s| i32::from(s.fine_tune));
            let routing_profile = static_routes
                && absent_or_immediate(prepared.dm_attack_raw)
                && absent_or_immediate(prepared.dm_decay_raw)
                && absent_or_immediate(prepared.dm_delay_raw)
                && absent_or_immediate(prepared.dm_hold_raw)
                && prepared.amp.sustain == 0.
                && full_raw_sustain
                && prepared.dm_decay_connections
                && prepared.dm_pitch_lfo.is_none()
                && prepared.dm_pitch_lfo_count == 0
                && prepared.mod_lfo_pitch == 0
                && prepared.vib_lfo_pitch == 0
                && prepared.mod_env_pitch == 0
                && prepared.mod_lfo_volume == 0
                && prepared.mod_lfo_cc1_volume == 0
                && !prepared.filter_enabled
                && !prepared.looping
                && !prepared.loop_release
                && region
                    .sample
                    .as_ref()
                    .is_none_or(|s| s.loops.is_empty() && s.gain == 0)
                // Static WSMP tuning belongs to sampling, not speaker placement.
                // Keep its authored value; dynamic pitch routes stay excluded above.
                && prepared.tune == authored_tune
                && prepared.keytrack == 100
                && prepared.attenuation == 0.
                && prepared.attenuation_tenths == 0
                && prepared.pan == 0.
                && no_raw_pan;
            if !routing_profile {
                prepared.fixed_output_channel = None;
            }
            prepared.amp.convert(true);
            prepared.modulation.convert(false);
            prepared.pan = (prepared.pan * 0.001).clamp(-0.5, 0.5);
            prepared.attenuation = (prepared.attenuation * 0.1).clamp(0., 144.);
            prepared.filter_cutoff = prepared.filter_cutoff.clamp(1500, 13500);
            prepared.filter_q = prepared.filter_q.clamp(0, 960);
            // Runtime use also requires matching source/output rates.
            // Coefficients are generated here; note-on only copies them.
            if prepared.finite_filter_authored && prepared.filter_enabled {
                prepared.finite_filter_coefficients =
                    super::envelope::FiniteFilterCoefficients::new(
                        prepared.filter_cutoff,
                        prepared.filter_q,
                        prepared.sample_rate as f32,
                    );
            }
            prepared.mod_lfo_delay = seconds(prepared.mod_lfo_delay.clamp(-12000., 5000.));
            prepared.vib_lfo_delay = seconds(prepared.vib_lfo_delay.clamp(-12000., 5000.));
            prepared.mod_lfo_frequency = prepared.mod_lfo_frequency.clamp(-16000, 4500);
            prepared.vib_lfo_frequency = prepared.vib_lfo_frequency.clamp(-16000, 4500);
            output.regions.push(Arc::new(prepared));
        }
        output.diagnostics = diagnostics.messages;
        Ok(output)
    }
}
impl PreparedRegion {
    fn new(
        region: &Region,
        samples: Arc<[f32]>,
        sample_rate: u32,
        diagnostics: &mut PreparationDiagnostics,
    ) -> Self {
        // Windows DirectMusic collection downloads use region WSMP only, with
        // zero defaults when absent. Wave WSMP is not inherited.
        let root = region
            .sample
            .as_ref()
            .map_or(0, |s| i32::from(s.unity_note));
        let attenuation = region.sample.as_ref().map_or(0, |s| -(s.gain >> 16)) as i16 as f32;
        let mut out = Self {
            samples,
            sample_rate,
            key_low: region.range_low,
            key_high: region.range_high,
            velocity_low: region.velocity_low,
            velocity_high: region.velocity_high,
            group: region.key_group,
            root,
            keytrack: 100,
            // Signed cents, without the C implementation's erroneous >>16.
            tune: region.sample.as_ref().map_or(0, |s| i32::from(s.fine_tune)),
            attenuation,
            attenuation_tenths: (attenuation as i32).clamp(0, 1440),
            pan: 0.,
            fixed_output_channel: if region.link.multi_channel {
                match region.link.channel {
                    1 => Some(0),
                    2 => Some(1),
                    _ => None,
                }
            } else {
                None
            },
            loop_start: 0,
            loop_end: 0,
            loop_release: false,
            looping: false,
            dm_sustain_units: None,
            dm_decay_timecents: None,
            dm_attack_timecents: None,
            dm_attack_raw: None,
            dm_decay_raw: None,
            dm_delay_raw: None,
            dm_hold_raw: None,
            dm_release_timecents: None,
            dm_decay_connections: true,
            amp: EnvelopeParameters::default(),
            modulation: EnvelopeParameters::default(),
            dm_eg2: None,
            finite_filter_authored: false,
            finite_filter_lifecycle_authored: false,
            finite_filter_coefficients: None,
            filter_cutoff: 13500,
            filter_enabled: false,
            filter_q: 0,
            dm_pitch_lfo: None,
            dm_pitch_lfo_count: 0,
            mod_lfo_pitch: 0,
            vib_lfo_pitch: 0,
            mod_env_pitch: 0,
            dm_eg2_attack_authored: false,
            mod_lfo_volume: 0,
            mod_lfo_cc1_volume: 0,
            mod_lfo_delay: -12000.,
            mod_lfo_frequency: 0,
            dm_lfo_frequency: None,
            dm_lfo_delay: None,
            vib_lfo_delay: -12000.,
            vib_lfo_frequency: 0,
            dm_vib_frequency: None,
            dm_vib_delay: None,
        };
        if out.velocity_low == 0 && out.velocity_high == 0 {
            out.velocity_low = 0;
            out.velocity_high = 127;
        }
        if let Some(l) = region.sample.as_ref().and_then(|s| s.loops.first()) {
            out.loop_start = l.start as usize;
            // Forward loops repeat exactly length frames, independent of
            // collection wave order. Voice stores an inclusive final index.
            let mut end = u64::from(l.start) + u64::from(l.length);
            if end > out.samples.len() as u64 {
                diagnostics.record(PreparationDiagnostic::LoopClamp {
                    end,
                    frames: out.samples.len(),
                });
                end = out.samples.len() as u64;
            }
            out.loop_end = end.saturating_sub(1) as usize;
            out.loop_release = l.kind == 1;
            out.looping = out.loop_start < out.loop_end;
        }
        out
    }
    fn apply(&mut self, art: &Articulator, diagnostics: &mut PreparationDiagnostics) {
        for c in &art.connections {
            let scale = (c.scale >> 16) as i16 as i32;
            // The authored EG decay path excludes dynamic pitch routes, including
            // controlled routes skipped below and zero-depth authored routes.
            if matches!(c.source, 1 | 5 | 9) && c.destination == 3 {
                self.dm_decay_connections = false;
            }
            // Unsupported EG transforms/controllers disable the decay path.
            if matches!(c.destination, 0x206 | 0x207 | 0x209 | 0x20a | 0x20b | 0x20c)
                && (c.source != 0 || c.control != 0 || c.transform != 0)
            {
                self.dm_decay_connections = false;
            }
            // Keep the authored route and raw signed 16.16 scale.
            // This is not a controlled-to-direct rewrite. Multiple routes are
            // counted and not supported by the dedicated pitch-LFO path.
            if matches!(c.source, 1 | 9) && c.destination == 3 {
                self.dm_pitch_lfo_count = self.dm_pitch_lfo_count.saturating_add(1);
                self.dm_pitch_lfo = Some(*c);
                if c.control == 0x81 && c.transform == 0 {
                    continue;
                }
            }

            if c.control == 0x81 && c.source == 1 && c.destination == 1 && c.transform == 0 {
                self.mod_lfo_cc1_volume = (c.scale >> 16).clamp(0, 120);
                continue;
            }
            if c.control != 0 {
                diagnostics.record(PreparationDiagnostic::Controlled {
                    source: c.source,
                    destination: c.destination,
                });
                continue;
            }
            match (c.source, c.destination) {
                (1, 3) => self.mod_lfo_pitch = (c.scale >> 16).clamp(-1200, 1200),
                (1, 1) => self.mod_lfo_volume = (c.scale >> 16).clamp(0, 120),
                (9, 3) => self.vib_lfo_pitch = (c.scale >> 16).clamp(-1200, 1200),
                (5, 3) => self.mod_env_pitch = (c.scale >> 16).clamp(-1200, 1200),
                // Windows DirectMusic downloads keep this connection, but its
                // synth leaves note/root/fine pitch intact for both DLS levels
                // and signed scales. Do not reinterpret its raw scale as a
                // replacement key-tracking percentage.
                (3, 3) => diagnostics.record(PreparationDiagnostic::IgnoredKeyPitch),
                (0, 4) => self.pan = scale as f32,
                (0, 0x206) => {
                    self.dm_attack_raw = Some(c.scale);
                    self.amp.attack = scale as f32;
                    self.dm_attack_timecents =
                        (c.scale & 0xffff == 0 && c.transform == 0).then_some(c.scale >> 16);
                }
                (0, 0x207) => {
                    self.dm_decay_raw = Some(c.scale);
                    self.amp.decay = scale as f32;
                    self.dm_decay_timecents =
                        (c.scale & 0xffff == 0 && c.transform == 0).then_some(c.scale >> 16);
                }
                (0, 0x209) => {
                    self.amp.release = scale as f32;
                    self.dm_release_timecents =
                        (c.scale & 0xffff == 0 && c.transform == 0).then_some(c.scale >> 16);
                }
                (0, 0x20b) => {
                    self.dm_delay_raw = Some(c.scale);
                    self.amp.delay = scale as f32;
                }
                (0, 0x20c) => {
                    self.dm_hold_raw = Some(c.scale);
                    self.amp.hold = scale as f32;
                }
                (0, 0x20a) => {
                    self.amp.sustain = (1000 - (c.scale >> 16).clamp(0, 1000)) as f32;
                    self.dm_sustain_units = (c.scale & 0xffff == 0
                        && (0..=1000).contains(&(c.scale >> 16)))
                    .then_some((1000 - (c.scale >> 16).clamp(0, 1000)) as u16);
                }
                (0, 0x30a) => self.modulation.attack = scale as f32,
                (0, 0x30b) => self.modulation.decay = scale as f32,
                (0, 0x30d) => self.modulation.release = scale as f32,
                (0, 0x30f) => self.modulation.delay = scale as f32,
                (0, 0x310) => self.modulation.hold = scale as f32,
                (0, 0x30e) => {
                    self.modulation.sustain = (1000 - (c.scale >> 16).clamp(0, 1000)) as f32
                }
                (0, 0x500) => {
                    self.filter_cutoff = scale;
                    // Windows DirectMusic treats an upper word of 32767 as no filter.
                    // Keep this distinct from every finite authored cutoff.
                    self.filter_enabled = scale != i32::from(i16::MAX);
                }
                (0, 0x501) => self.filter_q = scale,
                (0, 0x104) => {
                    self.mod_lfo_frequency = scale;
                    self.dm_lfo_frequency = Some(scale);
                }
                (0, 0x105) => {
                    self.mod_lfo_delay = scale as f32;
                    self.dm_lfo_delay = Some(scale);
                }
                (0, 0x114) => {
                    self.vib_lfo_frequency = scale;
                    self.dm_vib_frequency = Some(scale);
                }
                (0, 0x115) => {
                    self.vib_lfo_delay = scale as f32;
                    self.dm_vib_delay = Some(scale);
                }
                _ => diagnostics.record(PreparationDiagnostic::Ignored {
                    source: c.source,
                    destination: c.destination,
                }),
            }
            if c.transform != 0 {
                diagnostics.record(PreparationDiagnostic::Transform(c.transform));
            }
        }
    }
}

#[cfg(test)]
mod finite_filter_link_tests {
    use super::finite_filter_ordinary_link;
    use crate::formats::WaveLink;

    fn ordinary() -> WaveLink {
        WaveLink {
            channel: 1,
            ..WaveLink::default()
        }
    }

    #[test]
    fn finite_filter_accepts_ordinary_link_with_independent_pool_index() {
        assert!(finite_filter_ordinary_link(&ordinary()));
        assert!(finite_filter_ordinary_link(&WaveLink {
            table_index: 7,
            ..ordinary()
        }));
    }

    #[test]
    fn finite_filter_rejects_phase_master_flag() {
        assert!(!finite_filter_ordinary_link(&WaveLink {
            phase_master: true,
            ..ordinary()
        }));
    }

    #[test]
    fn finite_filter_rejects_multichannel_flag_and_combined_flags() {
        assert!(!finite_filter_ordinary_link(&WaveLink {
            multi_channel: true,
            ..ordinary()
        }));
        assert!(!finite_filter_ordinary_link(&WaveLink {
            phase_master: true,
            multi_channel: true,
            ..ordinary()
        }));
    }

    #[test]
    fn finite_filter_rejects_linked_phase_group() {
        for phase_group in [1, 7, u16::MAX] {
            assert!(!finite_filter_ordinary_link(&WaveLink {
                phase_group,
                ..ordinary()
            }));
        }
    }

    #[test]
    fn finite_filter_rejects_nonordinary_channels() {
        for channel in [0, 2, 3, 4, 0x8000_0000, u32::MAX] {
            assert!(!finite_filter_ordinary_link(&WaveLink {
                channel,
                ..ordinary()
            }));
        }
    }
}
