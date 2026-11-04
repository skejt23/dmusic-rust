//! Asset preparation with owned resolver results and immutable playback handles.
//!
//! Resolution follows the supplied provider order. Successfully prepared objects
//! stay cached until clear_cache is called; failed lookups are never cached.

use crate::formats::{
    BandFile, BandInstrument, Chord, Command, DlsFile, SegmentFile, StyleFile, TrackEvent,
};
use crate::metadata::ObjectReference;
use crate::{Diagnostic, DiagnosticKind, Guid, ParseError, ParseLimits};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// An operational provider failure, retaining its original cause.
pub type ResolveError = Box<dyn Error + Send + Sync + 'static>;

/// A synchronous provider. None means absence; an error stops the lookup.
///
/// Calls run on the loader's owning thread and never from rendering.
pub trait Resolver {
    fn resolve(&self, name: &str) -> Result<Option<Vec<u8>>, ResolveError>;
}

/// Resolve relative asset names beneath one directory.
///
/// Names are checked lexically; filesystem symlinks and junctions are followed.
/// This resolver assumes a trusted asset directory, rather than enforcing a
/// filesystem sandbox.
#[derive(Clone, Debug)]
pub struct DirectoryResolver {
    root: PathBuf,
    max_file_bytes: usize,
}

impl DirectoryResolver {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            max_file_bytes: ParseLimits::default().max_file_bytes,
        }
    }

    pub fn with_max_file_bytes(mut self, maximum: usize) -> Self {
        self.max_file_bytes = maximum;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl Resolver for DirectoryResolver {
    fn resolve(&self, name: &str) -> Result<Option<Vec<u8>>, ResolveError> {
        use std::io::Read;
        // References use Windows separators even when the host does not.
        let portable = name.replace('\\', "/");
        let path = Path::new(&portable);
        if path.as_os_str().is_empty()
            || portable.contains(':')
            || path
                .components()
                .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "asset names must be relative and cannot contain parent traversal",
            )
            .into());
        }
        let mut file = match fs::File::open(self.root.join(path)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata_len = file.metadata()?.len();
        if metadata_len > self.max_file_bytes as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "asset exceeds directory resolver byte limit",
            )
            .into());
        }
        let mut bytes = Vec::new();
        let take_limit = (self.max_file_bytes as u64).saturating_add(1);
        (&mut file).take(take_limit).read_to_end(&mut bytes)?;
        if bytes.len() > self.max_file_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "asset grew beyond directory resolver byte limit",
            )
            .into());
        }
        Ok(Some(bytes))
    }
}

/// A deterministic in-memory provider, useful to hosts and tests.
#[derive(Clone, Debug, Default)]
pub struct MemoryResolver {
    files: HashMap<String, Vec<u8>>,
}

impl MemoryResolver {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn insert(
        &mut self,
        name: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        self.files.insert(name.into(), bytes.into())
    }
}

impl Resolver for MemoryResolver {
    fn resolve(&self, name: &str) -> Result<Option<Vec<u8>>, ResolveError> {
        Ok(self.files.get(name).cloned())
    }
}

/// Finite preparation limits, checked before decoding sample data.
#[derive(Clone, Debug)]
pub struct LoadLimits {
    pub parse: ParseLimits,
    pub max_assets: usize,
    pub max_dependency_depth: usize,
    /// Source asset sizes, prepared f32 samples, and conservative instrument
    /// preparation estimates in this loader's cache. This is a resource budget,
    /// not an exact measurement of all allocator overhead. Existing handles can
    /// retain resources after clear_cache.
    pub max_resource_bytes: usize,
}

impl Default for LoadLimits {
    fn default() -> Self {
        Self {
            parse: ParseLimits::default(),
            max_assets: 4096,
            max_dependency_depth: 32,
            max_resource_bytes: 512 * 1024 * 1024,
        }
    }
}

#[derive(Debug)]
pub struct LoadError {
    pub chain: Vec<String>,
    pub kind: LoadErrorKind,
}

#[derive(Debug)]
#[non_exhaustive]
pub enum LoadErrorKind {
    NotFound,
    Resolver(ResolveError),
    Parse(ParseError),
    Prepare(crate::PlaybackError),
    Limit {
        name: &'static str,
        maximum: usize,
    },
    DependencyCycle,
    InvalidReference(String),
    GuidMismatch {
        expected: Guid,
        actual: Option<Guid>,
    },
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.chain.join(" -> "))?;
        match &self.kind {
            LoadErrorKind::NotFound => f.write_str("asset not found"),
            LoadErrorKind::Resolver(error) => write!(f, "resolver failed: {error}"),
            LoadErrorKind::Parse(error) => write!(f, "{error}"),
            LoadErrorKind::Prepare(error) => write!(f, "asset preparation failed: {error}"),
            LoadErrorKind::Limit { name, maximum } => {
                write!(f, "{name} limit exceeded (maximum {maximum})")
            }
            LoadErrorKind::DependencyCycle => f.write_str("dependency cycle"),
            LoadErrorKind::InvalidReference(why) => write!(f, "invalid reference: {why}"),
            LoadErrorKind::GuidMismatch { expected, actual } => {
                write!(f, "expected GUID {expected}, found {actual:?}")
            }
        }
    }
}

impl Error for LoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.kind {
            LoadErrorKind::Resolver(error) => Some(error.as_ref()),
            LoadErrorKind::Parse(error) => Some(error),
            LoadErrorKind::Prepare(error) => Some(error),
            _ => None,
        }
    }
}

/// An immutable, fully prepared segment. Cloning shares the prepared assets.
#[derive(Clone, Debug)]
pub struct Segment(pub(crate) Arc<PreparedSegment>);

impl Segment {
    pub fn guid(&self) -> Option<Guid> {
        self.0.file.metadata.guid
    }
    pub fn name(&self) -> Option<&str> {
        self.0.file.metadata.name.as_deref()
    }
    /// Number of additional traversals after the initial playback.
    pub fn repeats(&self) -> u32 {
        self.0.file.header.repeats
    }
    pub fn length_ticks(&self) -> u32 {
        self.0.file.header.length
    }
    /// Duration of the initial traversal from play_start to the segment end.
    ///
    /// Applies the segment's tempo and style time-signature changes. Additional
    /// repeats and a synthesizer's release tail are excluded.
    pub fn duration(&self) -> Duration {
        self.0.duration
    }
    pub fn file(&self) -> &SegmentFile {
        &self.0.file
    }
    /// Nonfatal compatibility and preparation observations for this segment.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.0.diagnostics
    }
    /// Whether two handles refer to exactly the same prepared object.
    pub fn shares_assets_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Debug)]
pub(crate) struct PreparedSegment {
    pub file: SegmentFile,
    pub events: Vec<PreparedEvent>,
    pub diagnostics: Vec<Diagnostic>,
    pub duration: Duration,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedEvent {
    pub time: i32,
    pub kind: PreparedEventKind,
}

#[derive(Clone, Debug)]
pub(crate) enum PreparedEventKind {
    Tempo(f64),
    Command(Command),
    Chord(Arc<Chord>),
    Style(Arc<PreparedStyle>),
    Band(Arc<PreparedBand>),
}

#[derive(Debug)]
pub(crate) struct PreparedStyle {
    pub file: StyleFile,
    pub bands: Vec<Arc<PreparedBand>>,
}

#[derive(Debug)]
pub(crate) struct PreparedBand {
    pub file: BandFile,
    pub instruments: Vec<PreparedInstrument>,
}

#[derive(Debug)]
pub(crate) struct PreparedInstrument {
    pub assignment: BandInstrument,
    pub collection: Arc<PreparedDls>,
    pub selection: PresetSelection,
}

#[derive(Clone, Debug)]
pub(crate) enum PresetSelection {
    Exact(Arc<crate::synth::PreparedPreset>),
    /// Preserve this collection/channel's preset, or use its sorted first preset.
    /// An empty collection has no default and binds silence.
    RetainOrDefault(Option<Arc<crate::synth::PreparedPreset>>),
}

impl PresetSelection {
    pub(crate) fn candidate(&self) -> Option<&Arc<crate::synth::PreparedPreset>> {
        match self {
            Self::Exact(preset) | Self::RetainOrDefault(Some(preset)) => Some(preset),
            Self::RetainOrDefault(None) => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct PreparedDls {
    pub file: DlsFile,
    pub samples: Vec<Arc<[f32]>>,
}

fn synthesis_preset_key(instrument: &crate::formats::DlsInstrument) -> (u32, u32) {
    let bank = if instrument.bank & 0x8000_0000 != 0 {
        128
    } else {
        instrument.bank & 0xffff
    };
    (bank, instrument.patch & 0xffff)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AssetKey {
    provider: usize,
    name: String,
}

/// Owner of ordered resolvers and successfully prepared asset caches.
pub struct Loader {
    resolvers: Vec<Box<dyn Resolver>>,
    limits: LoadLimits,
    segments: HashMap<AssetKey, Segment>,
    styles: HashMap<AssetKey, Arc<PreparedStyle>>,
    collections: HashMap<AssetKey, Arc<PreparedDls>>,
    presets: HashMap<(AssetKey, usize), Arc<crate::synth::PreparedPreset>>,
    segment_names: HashMap<String, AssetKey>,
    style_names: HashMap<String, AssetKey>,
    collection_names: HashMap<String, AssetKey>,
    chain: Vec<String>,
    resource_bytes: usize,
    inflight_bytes: usize,
}

impl Default for Loader {
    fn default() -> Self {
        Self::with_limits(LoadLimits::default())
    }
}

impl Loader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(limits: LoadLimits) -> Self {
        Self {
            resolvers: Vec::new(),
            limits,
            segments: HashMap::new(),
            styles: HashMap::new(),
            collections: HashMap::new(),
            presets: HashMap::new(),
            segment_names: HashMap::new(),
            style_names: HashMap::new(),
            collection_names: HashMap::new(),
            chain: Vec::new(),
            resource_bytes: 0,
            inflight_bytes: 0,
        }
    }

    pub fn add_resolver(&mut self, resolver: impl Resolver + 'static) {
        self.resolvers.push(Box::new(resolver));
    }

    /// Release cached ownership. Existing Segment handles remain valid.
    pub fn clear_cache(&mut self) {
        self.segments.clear();
        self.styles.clear();
        self.collections.clear();
        self.presets.clear();
        self.segment_names.clear();
        self.style_names.clear();
        self.collection_names.clear();
        self.resource_bytes = 0;
    }

    pub fn cached_asset_count(&self) -> usize {
        self.segments.len() + self.styles.len() + self.collections.len()
    }
    pub fn resource_bytes(&self) -> usize {
        self.resource_bytes
    }

    pub fn load_segment(&mut self, name: &str) -> Result<Segment, LoadError> {
        self.with_asset(name, |loader| loader.segment_inner(name))
    }

    fn error(&self, kind: LoadErrorKind) -> LoadError {
        LoadError {
            chain: self.chain.clone(),
            kind,
        }
    }

    fn with_asset<T>(
        &mut self,
        name: &str,
        load: impl FnOnce(&mut Self) -> Result<T, LoadError>,
    ) -> Result<T, LoadError> {
        if self.chain.iter().any(|entry| entry == name) {
            let mut error = self.error(LoadErrorKind::DependencyCycle);
            error.chain.push(name.to_owned());
            return Err(error);
        }
        if self.chain.len() >= self.limits.max_dependency_depth {
            let mut error = self.error(LoadErrorKind::Limit {
                name: "dependency depth",
                maximum: self.limits.max_dependency_depth,
            });
            error.chain.push(name.to_owned());
            return Err(error);
        }
        self.chain.push(name.to_owned());
        let previous_inflight = self.inflight_bytes;
        let result = load(self);
        self.inflight_bytes = previous_inflight;
        self.chain.pop();
        result
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), LoadError> {
        let total = self
            .resource_bytes
            .checked_add(self.inflight_bytes)
            .and_then(|value| value.checked_add(bytes));
        if total.is_none_or(|total| total > self.limits.max_resource_bytes) {
            return Err(self.error(LoadErrorKind::Limit {
                name: "prepared resource bytes",
                maximum: self.limits.max_resource_bytes,
            }));
        }
        self.inflight_bytes += bytes;
        Ok(())
    }

    fn resolve(&mut self, name: &str) -> Result<(AssetKey, Vec<u8>), LoadError> {
        if self.cached_asset_count().saturating_add(self.chain.len()) > self.limits.max_assets {
            return Err(self.error(LoadErrorKind::Limit {
                name: "cached assets",
                maximum: self.limits.max_assets,
            }));
        }
        for index in 0..self.resolvers.len() {
            match self.resolvers[index].resolve(name) {
                Ok(Some(bytes)) => {
                    if bytes.len() > self.limits.parse.max_file_bytes {
                        return Err(self.error(LoadErrorKind::Limit {
                            name: "asset bytes",
                            maximum: self.limits.parse.max_file_bytes,
                        }));
                    }
                    self.reserve(bytes.len())?;
                    return Ok((
                        AssetKey {
                            provider: index,
                            name: name.to_owned(),
                        },
                        bytes,
                    ));
                }
                Ok(None) => (),
                Err(error) => return Err(self.error(LoadErrorKind::Resolver(error))),
            }
        }
        Err(self.error(LoadErrorKind::NotFound))
    }

    fn commit_bytes(&mut self, bytes: usize) {
        self.inflight_bytes -= bytes;
        self.resource_bytes += bytes;
    }

    fn check_guid(&self, expected: Option<Guid>, actual: Option<Guid>) -> Result<(), LoadError> {
        if let Some(expected) = expected.filter(|guid| *guid != Guid::default())
            && Some(expected) != actual
        {
            return Err(self.error(LoadErrorKind::GuidMismatch { expected, actual }));
        }
        Ok(())
    }

    fn segment_inner(&mut self, name: &str) -> Result<Segment, LoadError> {
        if let Some(segment) = self
            .segment_names
            .get(name)
            .and_then(|key| self.segments.get(key))
        {
            return Ok(segment.clone());
        }
        let (key, bytes) = self.resolve(name)?;
        let file = SegmentFile::parse_with_limits(&bytes, name, self.limits.parse.clone())
            .map_err(|error| self.error(LoadErrorKind::Parse(error)))?;
        let h = file.header;
        let repeat_end = if h.loop_end == 0 {
            h.length
        } else {
            h.loop_end
        };
        if h.play_start >= h.length || (h.repeats != 0 && h.loop_start >= repeat_end) {
            return Err(
                self.error(LoadErrorKind::Prepare(crate::PlaybackError::InvalidData(
                    "segment playback span is empty".into(),
                ))),
            );
        }
        let mut events = Vec::new();
        for event in file.tracks.iter().flat_map(|track| &track.events) {
            if let TrackEvent::Command(command) = event
                && command.command >= 6
            {
                return Err(
                    self.error(LoadErrorKind::Prepare(crate::PlaybackError::Unsupported(
                        format!("command {}", command.command),
                    ))),
                );
            }
            let kind = match event {
                TrackEvent::Tempo {
                    beats_per_minute, ..
                } => PreparedEventKind::Tempo(*beats_per_minute),
                TrackEvent::Command(command) => PreparedEventKind::Command(command.clone()),
                TrackEvent::Chord(chord) => PreparedEventKind::Chord(Arc::new(chord.clone())),
                TrackEvent::Style { reference, .. } => {
                    PreparedEventKind::Style(self.load_style(reference)?)
                }
                TrackEvent::Band { band, .. } => {
                    PreparedEventKind::Band(Arc::new(self.prepare_band(band)?))
                }
            };
            events.push(PreparedEvent {
                time: event.time(),
                kind,
            });
        }
        let mut diagnostics = file.metadata.diagnostics.clone();
        for (index, track) in file.tracks.iter().enumerate() {
            for id in &track.unsupported_chunks {
                diagnostics.push(Diagnostic {
                    offset: 0,
                    context: vec![crate::riff::FourCc(*b"DMTK"), *id],
                    kind: DiagnosticKind::Unsupported(format!(
                        "track {index} payload {id} is ignored during playback"
                    )),
                });
            }
        }
        let mut seen_styles = HashSet::new();
        let mut seen_bands = HashSet::new();
        let mut seen_collections = HashSet::new();
        for event in &events {
            match &event.kind {
                PreparedEventKind::Style(style) => {
                    if !seen_styles.insert(Arc::as_ptr(style)) {
                        continue;
                    }
                    diagnostics.extend_from_slice(&style.file.metadata.diagnostics);
                    for band in &style.bands {
                        Self::band_diagnostics(
                            band,
                            &mut diagnostics,
                            &mut seen_bands,
                            &mut seen_collections,
                        );
                    }
                }
                PreparedEventKind::Band(band) => Self::band_diagnostics(
                    band,
                    &mut diagnostics,
                    &mut seen_bands,
                    &mut seen_collections,
                ),
                _ => (),
            }
        }
        let duration = segment_duration(&file, &events)
            .map_err(|error| self.error(LoadErrorKind::Prepare(error)))?;
        let segment = Segment(Arc::new(PreparedSegment {
            file,
            events,
            diagnostics,
            duration,
        }));
        self.commit_bytes(bytes.len());
        self.segment_names.insert(name.to_owned(), key.clone());
        self.segments.insert(key, segment.clone());
        Ok(segment)
    }

    fn load_style(&mut self, reference: &ObjectReference) -> Result<Arc<PreparedStyle>, LoadError> {
        let name = reference.file.as_deref().ok_or_else(|| {
            self.error(LoadErrorKind::InvalidReference(
                "style has no filename".into(),
            ))
        })?;
        self.with_asset(name, |loader| {
            if let Some(style) = loader
                .style_names
                .get(name)
                .and_then(|key| loader.styles.get(key))
            {
                loader.check_guid(reference.guid, style.file.metadata.guid)?;
                return Ok(Arc::clone(style));
            }
            let (key, bytes) = loader.resolve(name)?;
            let mut file = StyleFile::parse_with_limits(&bytes, name, loader.limits.parse.clone())
                .map_err(|error| loader.error(LoadErrorKind::Parse(error)))?;
            loader.check_guid(reference.guid, file.metadata.guid)?;
            // Raw inspection remains forward compatible. Prepared handles must
            // reject known unsupported execution paths before audio rendering.
            for curve in file.parts.iter().flat_map(|part| &part.curves) {
                let unsupported = if !matches!(curve.event_type, 3..=6) {
                    Some(format!("curve event type {}", curve.event_type))
                } else if curve.curve_shape > 4 {
                    Some(format!("curve shape {}", curve.curve_shape))
                } else {
                    None
                };
                if let Some(what) = unsupported {
                    return Err(loader.error(LoadErrorKind::Prepare(
                        crate::PlaybackError::Unsupported(what),
                    )));
                }
            }
            for part in file.patterns.iter().flat_map(|pattern| &pattern.parts) {
                if part.random_variation > 4 {
                    return Err(loader.error(LoadErrorKind::Prepare(
                        crate::PlaybackError::Unsupported(format!(
                            "variation selection mode {}",
                            part.random_variation
                        )),
                    )));
                }
            }
            // The synthesizer implements modulation, volume, pan and expression.
            // Surface other controller curves before entering the audio thread.
            let mut ignored = [false; 256];
            for curve in file.parts.iter().flat_map(|part| &part.curves) {
                if curve.event_type == 4 && !matches!(curve.cc_data, 1 | 7 | 10 | 11) {
                    ignored[usize::from(curve.cc_data)] = true;
                }
            }
            for (controller, present) in ignored.into_iter().enumerate() {
                if present {
                    file.metadata.diagnostics.push(Diagnostic {
                        offset: 0,
                        context: Vec::new(),
                        kind: DiagnosticKind::Unsupported(format!(
                            "controller {controller} curves are ignored by the synthesizer"
                        )),
                    });
                }
            }
            let bands = file
                .bands
                .iter()
                .map(|band| loader.prepare_band(band).map(Arc::new))
                .collect::<Result<Vec<_>, _>>()?;
            let style = Arc::new(PreparedStyle { file, bands });
            loader.commit_bytes(bytes.len());
            loader.style_names.insert(name.to_owned(), key.clone());
            loader.styles.insert(key, Arc::clone(&style));
            Ok(style)
        })
    }

    fn prepare_band(&mut self, file: &BandFile) -> Result<PreparedBand, LoadError> {
        let mut instruments = Vec::new();
        let mut prepared_file = file.clone();
        let mut seen_presets = HashSet::new();
        for assignment in &file.instruments {
            if assignment.options & 3 == 0 {
                continue;
            }
            let fallback = if assignment.options & (1 << 8) != 0 {
                Some("gm.dls")
            } else if assignment.options & (1 << 9) != 0 {
                Some("gs.dls")
            } else if assignment.options & (1 << 10) != 0 {
                Some("xg.dls")
            } else {
                None
            };
            let Some(name) = fallback.or_else(|| {
                assignment
                    .reference
                    .as_ref()
                    .and_then(|reference| reference.file.as_deref())
            }) else {
                // Some game assets use partial bands that keep an existing instrument.
                // There is no external dependency to resolve for this assignment.
                prepared_file.metadata.diagnostics.push(Diagnostic {
                    offset: 0,
                    context: Vec::new(),
                    kind: DiagnosticKind::Unsupported(format!(
                        "channel {} has no DLS reference; retaining its previous instrument",
                        assignment.channel
                    )),
                });
                continue;
            };
            let expected = if fallback.is_some() {
                None
            } else {
                assignment
                    .reference
                    .as_ref()
                    .and_then(|reference| reference.guid)
            };
            let collection = self.load_collection(name, expected)?;
            let bank = (assignment.patch & 0xff00) >> 8;
            let patch = assignment.patch & 0xff;
            let drum_index = if assignment.patch & 0x8000_0000 != 0 {
                let drum_bank = 0x8000_0000 | ((assignment.patch >> 8) & 0x7f7f);
                collection.file.instruments.iter().position(|instrument| {
                    instrument.bank == drum_bank && instrument.patch == patch
                })
            } else {
                None
            };
            let exact_index = drum_index.or_else(|| {
                collection
                    .file
                    .instruments
                    .iter()
                    .position(|instrument| synthesis_preset_key(instrument) == (bank, patch))
            });
            let selection = if let Some(index) = exact_index {
                PresetSelection::Exact(self.prepare_preset(name, &collection, index)?)
            } else {
                // C preserves this font/channel's selected preset on lookup
                // failure. A fresh font/channel starts at sorted preset zero.
                let default_index = collection
                    .file
                    .instruments
                    .iter()
                    .enumerate()
                    .min_by_key(|(index, instrument)| (synthesis_preset_key(instrument), *index))
                    .map(|(index, _)| index);
                let policy = match default_index {
                    Some(index) => format!(
                        "retaining its previous preset in this collection, or using sorted default instrument {index}"
                    ),
                    None => "empty collection binds silence".to_owned(),
                };
                prepared_file.metadata.diagnostics.push(Diagnostic {
                    offset: 0,
                    context: Vec::new(),
                    kind: DiagnosticKind::Unsupported(format!(
                        "channel {}: missing DLS bank {bank}, patch {patch} in {name}; {policy}",
                        assignment.channel
                    )),
                });
                PresetSelection::RetainOrDefault(
                    default_index
                        .map(|index| self.prepare_preset(name, &collection, index))
                        .transpose()?,
                )
            };
            if let Some(preset) = selection.candidate()
                && seen_presets.insert(Arc::as_ptr(preset))
            {
                for message in &preset.diagnostics {
                    prepared_file.metadata.diagnostics.push(Diagnostic {
                        offset: 0,
                        context: Vec::new(),
                        kind: DiagnosticKind::Unsupported(message.clone()),
                    });
                }
            }
            instruments.push(PreparedInstrument {
                assignment: assignment.clone(),
                collection,
                selection,
            });
        }
        Ok(PreparedBand {
            file: prepared_file,
            instruments,
        })
    }

    fn prepare_preset(
        &mut self,
        name: &str,
        collection: &PreparedDls,
        index: usize,
    ) -> Result<Arc<crate::synth::PreparedPreset>, LoadError> {
        let key = (self.collection_names[name].clone(), index);
        if let Some(preset) = self.presets.get(&key) {
            return Ok(Arc::clone(preset));
        }
        let estimated_bytes =
            crate::synth::PreparedPreset::estimated_bytes(&collection.file, index)
                .map_err(|error| self.error(LoadErrorKind::Prepare(error)))?;
        self.reserve(estimated_bytes)?;
        let preset = Arc::new(
            crate::synth::PreparedPreset::from_dls(&collection.file, &collection.samples, index)
                .map_err(|error| self.error(LoadErrorKind::Prepare(error)))?,
        );
        self.commit_bytes(estimated_bytes);
        self.presets.insert(key, Arc::clone(&preset));
        Ok(preset)
    }

    fn band_diagnostics(
        band: &PreparedBand,
        diagnostics: &mut Vec<Diagnostic>,
        seen_bands: &mut HashSet<*const PreparedBand>,
        seen_collections: &mut HashSet<*const PreparedDls>,
    ) {
        if !seen_bands.insert(band as *const PreparedBand) {
            return;
        }
        diagnostics.extend_from_slice(&band.file.metadata.diagnostics);
        for instrument in &band.instruments {
            if !seen_collections.insert(Arc::as_ptr(&instrument.collection)) {
                continue;
            }
            diagnostics.extend_from_slice(&instrument.collection.file.metadata.diagnostics);
            for wave in &instrument.collection.file.waves {
                diagnostics.extend_from_slice(&wave.metadata.diagnostics);
            }
        }
    }

    fn load_collection(
        &mut self,
        name: &str,
        expected: Option<Guid>,
    ) -> Result<Arc<PreparedDls>, LoadError> {
        self.with_asset(name, |loader| {
            if let Some(collection) = loader
                .collection_names
                .get(name)
                .and_then(|key| loader.collections.get(key))
            {
                loader.check_guid(expected, collection.file.metadata.guid)?;
                return Ok(Arc::clone(collection));
            }
            let (key, bytes) = loader.resolve(name)?;
            let file = DlsFile::parse_with_limits(&bytes, name, loader.limits.parse.clone())
                .map_err(|error| loader.error(LoadErrorKind::Parse(error)))?;
            loader.check_guid(expected, file.metadata.guid)?;
            let mut samples = Vec::with_capacity(file.waves.len());
            let mut sample_bytes = 0usize;
            for wave in &file.waves {
                let count = wave
                    .decoded_sample_count()
                    .map_err(|error| loader.error(LoadErrorKind::Parse(error)))?;
                let size = count
                    .checked_mul(std::mem::size_of::<f32>())
                    .ok_or_else(|| {
                        loader.error(LoadErrorKind::Limit {
                            name: "decoded samples",
                            maximum: loader.limits.max_resource_bytes,
                        })
                    })?;
                loader.reserve(size)?;
                let decoded = wave
                    .decode()
                    .map_err(|error| loader.error(LoadErrorKind::Parse(error)))?;
                if decoded.len() != count {
                    return Err(loader.error(LoadErrorKind::InvalidReference(
                        "wave decoded length disagrees with declared sample count".into(),
                    )));
                }
                sample_bytes += size;
                samples.push(Arc::from(decoded));
            }
            let collection = Arc::new(PreparedDls { file, samples });
            loader.commit_bytes(bytes.len() + sample_bytes);
            loader.collection_names.insert(name.to_owned(), key.clone());
            loader.collections.insert(key, Arc::clone(&collection));
            Ok(collection)
        })
    }
}

fn segment_duration(
    file: &SegmentFile,
    events: &[PreparedEvent],
) -> Result<Duration, crate::PlaybackError> {
    use crate::PlaybackError;
    use crate::music::{
        clock::validate_signature,
        queue::{Conflict, Queue},
    };
    let end = u64::from(file.header.length);
    let start = u64::from(file.header.play_start);
    if start > end {
        return Err(PlaybackError::InvalidData(
            "segment play start exceeds its length".into(),
        ));
    }
    // Playback drains prefix state before queueing its audible timeline. Keep
    // these phases separate: changes on either side of play_start must not
    // replace one another merely because they are fewer than ten ticks apart.
    let mut changes = Queue::new(events.len());
    let mut tempo = 100.0;
    let mut cursor = start;
    let mut seconds = 0.0;
    for prefix in [true, false] {
        for event in events {
            let priority = match event.kind {
                PreparedEventKind::Style(_) => 4,
                PreparedEventKind::Tempo(_) => 6,
                _ => continue,
            };
            let tick = if event.time == -1 {
                0
            } else {
                u64::try_from(event.time).map_err(|_| {
                    PlaybackError::InvalidData(
                        "negative tempo-map time other than startup -1".into(),
                    )
                })?
            };
            let selected = if prefix {
                start != 0 && tick < start
            } else {
                tick >= start && tick <= end
            };
            if selected {
                changes.add(tick, priority, &event.kind, Conflict::Replace)?;
            }
        }
        while let Some(change) = changes.pop() {
            if !prefix {
                seconds += (change.time - cursor) as f64 * 60.0 / (768.0 * tempo);
                cursor = change.time;
            }
            match change.value {
                PreparedEventKind::Style(style) => {
                    let signature = style.file.time_signature;
                    validate_signature(signature)?;
                }
                PreparedEventKind::Tempo(value) => {
                    tempo = *value;
                    if !tempo.is_finite() || !(1e-6..=1e6).contains(&tempo) {
                        return Err(PlaybackError::InvalidData(
                            "tempo map value must be finite and in 0.000001..=1000000 BPM".into(),
                        ));
                    }
                }
                _ => unreachable!("tempo-map entries are filtered"),
            }
        }
    }
    if end > cursor {
        seconds += (end - cursor) as f64 * 60.0 / (768.0 * tempo);
    }
    Duration::try_from_secs_f64(seconds)
        .map_err(|_| PlaybackError::InvalidData("segment duration cannot be represented".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn band_loader(limits: LoadLimits) -> (Loader, BandFile) {
        let mut files = MemoryResolver::new();
        files.insert(
            "original.dls",
            include_bytes!("../fixtures/synthetic/original.dls").as_slice(),
        );
        let mut loader = Loader::with_limits(limits);
        loader.add_resolver(files);
        let band = BandFile::parse(include_bytes!("../fixtures/synthetic/original.bnd")).unwrap();
        (loader, band)
    }

    #[test]
    fn repeated_band_assignments_share_one_budgeted_prepared_instrument() {
        let (mut loader, mut band) = band_loader(LoadLimits::default());
        band.instruments = (0..128)
            .map(|channel| {
                let mut instrument = band.instruments[0].clone();
                instrument.channel = channel;
                instrument
            })
            .collect();
        let prepared = loader.prepare_band(&band).unwrap();
        let first = &prepared.instruments[0];
        assert_eq!(loader.presets.len(), 1);
        assert!(prepared.instruments.iter().all(|instrument| Arc::ptr_eq(
            instrument.selection.candidate().unwrap(),
            first.selection.candidate().unwrap()
        )));
        let estimate =
            crate::synth::PreparedPreset::estimated_bytes(&first.collection.file, 0).unwrap();
        let samples = first
            .collection
            .samples
            .iter()
            .map(|samples| samples.len() * size_of::<f32>())
            .sum::<usize>();
        assert_eq!(
            loader.resource_bytes(),
            include_bytes!("../fixtures/synthetic/original.dls").len() + samples + estimate
        );
        loader.clear_cache();
        assert!(loader.presets.is_empty());
        assert_eq!(loader.resource_bytes(), 0);
        assert!(!first.selection.candidate().unwrap().regions.is_empty());
    }

    #[test]
    fn instrument_preparation_is_rejected_before_exceeding_its_resource_budget() {
        let source_and_decoded =
            include_bytes!("../fixtures/synthetic/original.dls").len() + 256 * size_of::<f32>();
        let (mut loader, band) = band_loader(LoadLimits {
            max_resource_bytes: source_and_decoded,
            ..LoadLimits::default()
        });
        let error = loader.prepare_band(&band).unwrap_err();
        assert!(matches!(
            error.kind,
            LoadErrorKind::Limit {
                name: "prepared resource bytes",
                ..
            }
        ));
        assert!(loader.presets.is_empty());
        assert_eq!(loader.resource_bytes(), source_and_decoded);
    }

    #[test]
    fn missing_presets_share_budgeted_default_and_propagate_preparation_diagnostics() {
        let (mut loader, mut band) = band_loader(LoadLimits::default());
        let exact = loader.prepare_band(&band).unwrap();
        let exact_preset = exact.instruments[0].selection.candidate().unwrap();
        let bytes = loader.resource_bytes();
        band.instruments = (0..128)
            .map(|channel| {
                let mut instrument = band.instruments[0].clone();
                instrument.channel = channel;
                instrument.patch = 1;
                instrument
            })
            .collect();
        let prepared = loader.prepare_band(&band).unwrap();
        assert_eq!(loader.resource_bytes(), bytes);
        assert_eq!(loader.presets.len(), 1);
        for instrument in &prepared.instruments {
            assert!(matches!(
                instrument.selection,
                PresetSelection::RetainOrDefault(Some(_))
            ));
            assert!(Arc::ptr_eq(
                instrument.selection.candidate().unwrap(),
                exact_preset
            ));
        }
        let diagnostics = &prepared.file.metadata.diagnostics;
        assert_eq!(diagnostics.iter().filter(|d| matches!(
            &d.kind, DiagnosticKind::Unsupported(message) if message.contains("missing DLS bank")
        )).count(), 128);
        for message in &exact_preset.diagnostics {
            assert_eq!(
                diagnostics
                    .iter()
                    .filter(|d| matches!(
                        &d.kind, DiagnosticKind::Unsupported(actual) if actual == message
                    ))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn missing_presets_cannot_bypass_preparation_resource_budget() {
        let source_and_decoded =
            include_bytes!("../fixtures/synthetic/original.dls").len() + 256 * size_of::<f32>();
        let (mut loader, mut band) = band_loader(LoadLimits {
            max_resource_bytes: source_and_decoded,
            ..LoadLimits::default()
        });
        band.instruments[0].patch = 1;
        let error = loader.prepare_band(&band).unwrap_err();
        assert!(matches!(
            error.kind,
            LoadErrorKind::Limit {
                name: "prepared resource bytes",
                ..
            }
        ));
        assert!(loader.presets.is_empty());
        assert_eq!(loader.resource_bytes(), source_and_decoded);
    }

    #[test]
    fn empty_collection_prepares_a_diagnosed_silent_binding_without_a_preset() {
        let bytes = b"RIFF\x10\0\0\0DLS colh\x04\0\0\0\0\0\0\0";
        let mut files = MemoryResolver::new();
        files.insert("original.dls", bytes.as_slice());
        let mut loader = Loader::new();
        loader.add_resolver(files);
        let mut band =
            BandFile::parse(include_bytes!("../fixtures/synthetic/original.bnd")).unwrap();
        band.instruments[0].reference.as_mut().unwrap().guid = None;
        let prepared = loader.prepare_band(&band).unwrap();
        assert!(matches!(
            prepared.instruments[0].selection,
            PresetSelection::RetainOrDefault(None)
        ));
        assert!(loader.presets.is_empty());
        assert_eq!(loader.resource_bytes(), bytes.len());
        assert!(prepared.file.metadata.diagnostics.iter().any(|d| matches!(
            &d.kind, DiagnosticKind::Unsupported(message) if message.contains("empty collection binds silence")
        )));
    }
}
