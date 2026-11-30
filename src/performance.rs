//! Deterministic ownership of musical scheduling and audio rendering.
//!
//! Musical algorithms follow GothicKit dmusic b73b270b94714b8ec8d9d0b2a9f3a5c445da52d1,
//! src/{Performance,Composer,Style,Common,Message}.c. See THIRD_PARTY_NOTICES.md.
//! Queue ties are stable. The frame clock is continuous across render calls;
//! event onset is the first frame at or after its ideal musical instant.
use crate::{
    Guid,
    formats::{Chord, Command, Curve, Part, Pattern, SubChord, TimeSignature},
    loader::{PreparedBand, PreparedEventKind, PreparedStyle, Segment},
    music::{
        Frames, Ticks,
        clock::{Clock, measure_length, note_offset, validate_signature},
        inversion::SharedInversion,
        notes::{convert, curve_value},
        queue::{Conflict, Queue},
        random::Random,
        variation::VariationHistory,
    },
};
use std::{fmt, sync::Arc};
#[path = "host_preparation.rs"]
mod host_preparation;
use host_preparation::HostPreparation;
pub use host_preparation::{PreparationMode, PreparationProgress};

/// Scalar sample layout fixed for the lifetime of a performance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Channels {
    /// One scalar sample per audio frame.
    Mono,
    /// Interleaved left/right samples, two scalars per audio frame.
    #[default]
    Stereo,
}
impl Channels {
    /// Number of scalar samples in one audio frame.
    pub const fn count(self) -> usize {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
        }
    }
}
/// Boundary relative to the latest segment start or applied stop.
///
/// At that origin, all boundaries are immediate. After time advances, Grid,
/// Beat and Measure choose the next strict boundary, including when already
/// exactly aligned. Boundaries use the meter active when the command is queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timing {
    /// Apply at the current audio frame on the next rendering/advancement call.
    Instant,
    /// Next grid subdivision of a beat.
    Grid,
    /// Next beat in the current time signature.
    Beat,
    /// Next measure in the current time signature.
    Measure,
}
/// Style pattern requested for a one-measure transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Embellishment {
    /// Direct replacement at the requested boundary, without a composed measure.
    None,
    Groove,
    Fill,
    Intro,
    Break,
    End,
    /// Current-style END followed by target-style INTRO, then the target.
    EndAndIntro,
}
impl Embellishment {
    fn command(self) -> Result<u8, PlaybackError> {
        match self {
            Self::None | Self::Groove => Ok(0),
            Self::Fill => Ok(1),
            Self::Intro => Ok(2),
            Self::Break => Ok(3),
            Self::End => Ok(4),
            Self::EndAndIntro => Ok(5),
        }
    }
}

/// Configuration, scheduling or synthesis failure.
///
/// An execution failure during rendering or [`Performance::advance_frames`]
/// faults that performance. Recreate it before further playback. Rejected
/// control arguments and incomplete output frames leave playback usable.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum PlaybackError {
    InvalidConfiguration(&'static str),
    PreparationRequired { until: Ticks },
    InvalidData(String),
    Unsupported(String),
    CapacityExceeded(&'static str),
    TimeOverflow,
    RandomSequenceExhausted,
    BackendUnavailable,
    NonfiniteOutput,
    Faulted,
}
impl fmt::Display for PlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PreparationRequired { until } => write!(
                f,
                "prepare beyond tick {} before rendering this inclusive endpoint",
                until.0
            ),
            Self::InvalidConfiguration(why) => {
                write!(f, "invalid performance configuration: {why}")
            }
            Self::InvalidData(why) => write!(f, "invalid musical data: {why}"),
            Self::Unsupported(what) => write!(f, "unsupported {what}"),
            Self::CapacityExceeded(what) => write!(f, "{what} capacity exceeded"),
            Self::TimeOverflow => f.write_str("musical or frame time overflow"),
            Self::RandomSequenceExhausted => f.write_str("scripted random sequence exhausted"),
            Self::BackendUnavailable => f.write_str("synthesis backend is unavailable"),
            Self::NonfiniteOutput => f.write_str("synthesis produced a nonfinite sample"),
            Self::Faulted => f.write_str("performance stopped after an earlier execution error"),
        }
    }
}
impl std::error::Error for PlaybackError {}

/// Optional bounded event trace for debugging and tests. Counts frames, never
/// scalar samples.
#[derive(Clone, Debug, PartialEq)]
pub struct TraceEvent {
    pub tick: Ticks,
    pub frame: Frames,
    pub rng_draws: u64,
    pub kind: TraceKind,
}
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum TraceKind {
    SegmentStarted {
        guid: Option<Guid>,
        iteration: u32,
    },
    Stopped,
    Style {
        guid: Option<Guid>,
    },
    Band {
        guid: Option<Guid>,
    },
    Tempo(f64),
    Chord(Chord),
    Command {
        command: u8,
        groove: u8,
    },
    Pattern {
        index: usize,
        sequence: u32,
    },
    Variation {
        part: Guid,
        mask: u32,
        channel: u32,
    },
    NoteOn {
        channel: u32,
        note: u8,
        velocity: u8,
    },
    NoteOff {
        channel: u32,
        note: u8,
    },
    Control {
        channel: u32,
        cc: u8,
        value: f32,
        reset: Option<f32>,
    },
    PitchBend {
        channel: u32,
        value: i32,
        reset: Option<i32>,
    },
    AllNotesOff,
    Reset,
}

/// Nonfatal approximations and omitted notes, deduplicated per performance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaybackDiagnostic {
    /// Mono and polyphonic aftertouch are ignored, as in Windows DirectMusic.
    IgnoredAftertouch { event_type: u8 },
    /// A selected note could not be converted to a MIDI key in 0..=127.
    IgnoredNote,
}

pub(crate) trait RenderBackend: Send {
    // Caller span is part of DirectMusic gain interpolation; event splits are not.
    // Preserve the host caller separately from logical event/control subspans.
    fn begin_render_block(&mut self, _frames: u64) {}
    fn timed_control_preview_end(&self) -> Option<u64> {
        None
    }
    fn clear_timed_control_preview(&mut self) {}
    fn preview_timed_control(
        &mut self,
        _channel: u32,
        _cc: u8,
        _value: f32,
        _frame: u64,
        _order: u64,
    ) {
    }
    fn trajectory_render_limit(&self) -> u64 {
        u64::MAX
    }
    fn preview_timed_pitch(&mut self, _channel: u32, _value: i32, _frame: u64, _order: u64) {}
    fn control_span_limit(&self) -> u64 {
        u64::MAX
    }
    fn begin_control_block(&mut self, _frames: u64, _continuation: u64) {}
    fn preview_pan(&mut self, _channel: u32, _value: f32, _frame: u64, _order: u64) {}
    fn preview_control(&mut self, channel: u32, cc: u8, value: f32, frame: u64, order: u64) {
        if cc == 10 {
            self.preview_pan(channel, value, frame, order);
        }
    }
    fn note_off_preview_end(&self, end: u64) -> u64 {
        end.saturating_add(1)
    }
    fn begin_note_off_preview(&mut self) {}
    fn end_note_off_preview(&mut self) {}
    fn preview_note_off(&mut self, _channel: u32, _note: u8, _frame: u64) {}
    fn end_control_block(&mut self) {}
    fn band(&mut self, band: &Arc<PreparedBand>) -> Result<(), PlaybackError>;
    fn note_on(&mut self, channel: u32, note: u8, velocity: u8) -> Result<(), PlaybackError>;
    fn note_off(&mut self, channel: u32, note: u8) -> Result<(), PlaybackError>;
    fn all_notes_off(&mut self) -> Result<(), PlaybackError>;
    fn reset(&mut self) -> Result<(), PlaybackError>;
    fn control(
        &mut self,
        channel: u32,
        cc: u8,
        value: f32,
        reset: Option<f32>,
    ) -> Result<(), PlaybackError>;
    fn pitch_bend(
        &mut self,
        channel: u32,
        value: i32,
        reset: Option<i32>,
    ) -> Result<(), PlaybackError>;
    fn render(&mut self, output: &mut [f32], channels: Channels) -> Result<(), PlaybackError>;
    fn render_i16(&mut self, output: &mut [i16], channels: Channels) -> Result<(), PlaybackError>;
    fn set_volume(&mut self, volume: f32) -> Result<(), PlaybackError>;
}

/// Configuration validated before allocating bounded queues and synthesis state.
///
/// Defaults are 44,100 Hz, stereo, seed 0, 65,536 events per queue, 256 channels,
/// 256 voices, 128 retained segments, 4096 exact clock bits and no trace. Build on the host control
/// thread; no worker thread or audio device is created.
#[derive(Clone, Debug)]
pub struct PerformanceBuilder {
    preparation_mode: PreparationMode,
    sample_rate: u32,
    channels: Channels,
    seed: u64,
    script: Option<Vec<u32>>,
    max_events: usize,
    max_clock_bits: usize,
    trace_capacity: usize,
    max_channels: u32,
    max_voices: usize,
    voices: usize,
    max_retained_segments: usize,
    max_retained_transition_chords: usize,
}
impl Default for PerformanceBuilder {
    fn default() -> Self {
        Self {
            preparation_mode: PreparationMode::Eager,
            sample_rate: 44100,
            channels: Channels::Stereo,
            seed: 0,
            script: None,
            max_events: 65536,
            max_clock_bits: crate::music::clock::DEFAULT_CLOCK_BITS,
            trace_capacity: 0,
            max_channels: 256,
            max_voices: 256,
            voices: crate::synth::PORT_DEFAULT_VOICES,
            max_retained_segments: 128,
            max_retained_transition_chords: 128,
        }
    }
}
impl PerformanceBuilder {
    /// Opt into explicit musical preparation deadlines. Default remains eager.
    pub fn preparation_mode(mut self, value: PreparationMode) -> Self {
        self.preparation_mode = value;
        self
    }
    /// Audio frames per second, in `8000..=384000`; default 44,100 Hz.
    pub fn sample_rate(mut self, value: u32) -> Self {
        self.sample_rate = value;
        self
    }
    /// Output layout for all render calls; default interleaved stereo.
    pub fn channels(mut self, value: Channels) -> Self {
        self.channels = value;
        self
    }
    /// Select the instance's deterministic generator and discard any script.
    /// Equal seeds are reproducible within this Rust implementation; they do
    /// not identify the reference C library's process-global generator stream.
    pub fn seed(mut self, value: u64) -> Self {
        self.seed = value;
        self.script = None;
        self
    }
    /// Replace the generator with a finite script, consumed one u32 per draw.
    /// Exhaustion is a fatal execution error; the script does not repeat.
    pub fn scripted_rng(mut self, values: impl Into<Vec<u32>>) -> Self {
        self.script = Some(values.into());
        self
    }
    /// Capacity of each control/music queue, `1..=1000000`; default 65,536.
    /// Overflow returns a capacity error instead of dropping events.
    pub fn max_events(mut self, value: usize) -> Self {
        self.max_events = value;
        self
    }
    /// Reduced exact tempo-history state capacity in bits; default 4096.
    /// Range 128..=65536 in multiples of 64. This bounds fractional clock history,
    /// independently of simultaneous queue capacity. Exhaustion during execution
    /// returns CapacityExceeded("exact clock state") and faults playback.
    /// Memory use grows linearly with this value. Host preparation can keep a
    /// separate clock copy on the control thread.
    pub fn max_clock_bits(mut self, value: usize) -> Self {
        self.max_clock_bits = value;
        self
    }
    /// Logical channel capacity, `1..=65536`; default 256.
    /// Valid channel indices are `0..value`.
    pub fn max_channels(mut self, value: u32) -> Self {
        self.max_channels = value;
        self
    }
    /// Total synthesis voices, `1..=65536`; default 256.
    /// Free slots and released voices are reused; exhaustion of available slots
    /// returns a capacity error during rendering.
    pub fn max_voices(mut self, value: usize) -> Self {
        self.max_voices = value;
        self
    }
    /// Voice count of the synthesizer port, as DirectMusic defines it
    /// (`DMUS_PORTPARAMS::dwVoices`, `DMUS_AUDIOPARAMS::dwVoices`): the voices
    /// sounding at once. The default is [`crate::PORT_DEFAULT_VOICES`], what a port
    /// created without a voice count has; a performance set up through
    /// `InitAudio` has [`crate::AUDIOPATH_DEFAULT_VOICES`] unless the host asks for
    /// another count. A note starting at the limit retires a voice of the
    /// lowest-priority channel (a released voice before a held one, the
    /// earliest first), or itself when every other voice outranks it; retired
    /// voices fade out within three 20 ms mixing periods and a released voice
    /// ends after five sixths of its release time. `max_voices` bounds the
    /// slots, including voices still fading; keep it well above this count.
    pub fn voices(mut self, value: usize) -> Self {
        self.voices = value;
        self
    }
    /// Bound complete prepared dependency graphs retained across playback.
    /// Release stopped graphs explicitly with [`Performance::release_stopped_assets`].
    /// Range is `1..=4096`; default 128. Reusing the same Segment handle does
    /// not consume another slot.
    pub fn max_retained_segments(mut self, value: usize) -> Self {
        self.max_retained_segments = value;
        self
    }
    /// Bound mixed chord contexts retained by plain target Intro transitions.
    /// Range is `1..=4096`; default 128. Identical chord contexts reuse a slot.
    /// Cancelled and completed contexts remain retained until the control thread
    /// calls [`Performance::release_stopped_assets`], preventing render-time frees.
    pub fn max_retained_transition_chords(mut self, value: usize) -> Self {
        self.max_retained_transition_chords = value;
        self
    }
    /// Capacity of the optional bounded event trace for debugging and tests,
    /// `0..=4000000`; default zero.
    /// Overflow is fatal; recorded events are never silently discarded.
    /// Tracing may clone owned chord data, so leave it disabled in an audio
    /// callback that requires allocation-free execution.
    pub fn trace_capacity(mut self, value: usize) -> Self {
        self.trace_capacity = value;
        self
    }
    /// Validate configuration and allocate a performance.
    /// This performs no resource resolution or device setup.
    pub fn build(self) -> Result<Performance, PlaybackError> {
        self.validate()?;
        let mut backend = crate::synth::Synth::new(
            self.sample_rate,
            self.max_voices,
            self.max_channels as usize,
        )?;
        backend.set_output_channels(self.channels);
        backend.enable_dm_coefficients();
        backend.set_voices(self.voices);
        self.build_with_backend(Box::new(backend))
    }
    pub(crate) fn build_with_backend(
        self,
        backend: Box<dyn RenderBackend>,
    ) -> Result<Performance, PlaybackError> {
        self.build_inner(Some(backend))
    }
    fn build_inner(
        self,
        backend: Option<Box<dyn RenderBackend>>,
    ) -> Result<Performance, PlaybackError> {
        self.validate()?;
        let fallback_chord = default_chord();
        Ok(Performance {
            preparation_mode: self.preparation_mode,
            host_preparation: None,
            host_epoch: 0,
            max_events: self.max_events,
            clock: Clock::with_capacity(self.sample_rate, self.max_clock_bits)?,
            sample_rate: self.sample_rate,
            channels: self.channels,
            control: Queue::new(self.max_events),
            music: Queue::new(self.max_events),
            random: Random::new(self.seed, self.script),
            trace: Vec::with_capacity(self.trace_capacity),
            trace_capacity: self.trace_capacity,
            max_channels: self.max_channels,
            segment: None,
            segment_start: 0,
            in_bridge: false,
            style: None,
            band: None,
            chord: fallback_chord.clone(),
            tempo: 100.,
            signature: TimeSignature {
                beats_per_measure: 4,
                beat: 4,
                grids_per_beat: 2,
            },
            groove: 1,
            groove_range: 0,
            variation: 0,
            variation_pattern: None,
            pattern_last: None,
            pattern_used: Vec::new(),
            variation_history: Vec::new(),
            shared_inversion: SharedInversion::new(),
            backend,
            faulted: false,
            diagnostics: Vec::with_capacity(3),
            curve_work_remaining: 0,
            retained_segments: Vec::with_capacity(self.max_retained_segments),
            eager_shared_segments: Vec::with_capacity(self.max_retained_segments),
            max_retained_segments: self.max_retained_segments,
            retained_transition_chords: Vec::with_capacity(self.max_retained_transition_chords),
            max_retained_transition_chords: self.max_retained_transition_chords,
            fallback_chord,
        })
    }
    fn validate(&self) -> Result<(), PlaybackError> {
        if !(8000..=384000).contains(&self.sample_rate) {
            return Err(PlaybackError::InvalidConfiguration(
                "sample rate must be 8000..=384000 Hz",
            ));
        }
        Clock::validate_capacity(self.max_clock_bits)?;
        if self.max_events == 0 || self.max_events > 1_000_000 {
            return Err(PlaybackError::InvalidConfiguration(
                "max_events must be 1..=1000000",
            ));
        }
        if self.max_channels == 0 || self.max_channels > 65536 {
            return Err(PlaybackError::InvalidConfiguration(
                "max_channels must be 1..=65536",
            ));
        }
        if self.trace_capacity > 4_000_000 {
            return Err(PlaybackError::InvalidConfiguration(
                "trace capacity must be at most 4000000",
            ));
        }
        if self.voices == 0 || self.voices > 65536 {
            return Err(PlaybackError::InvalidConfiguration(
                "voices must be 1..=65536",
            ));
        }
        if self.max_voices == 0 || self.max_voices > 65536 {
            return Err(PlaybackError::InvalidConfiguration(
                "max_voices must be 1..=65536",
            ));
        }
        if self.max_retained_segments == 0 || self.max_retained_segments > 4096 {
            return Err(PlaybackError::InvalidConfiguration(
                "max_retained_segments must be 1..=4096",
            ));
        }
        if self.max_retained_transition_chords == 0 || self.max_retained_transition_chords > 4096 {
            return Err(PlaybackError::InvalidConfiguration(
                "max_retained_transition_chords must be 1..=4096",
            ));
        }
        Ok(())
    }
}

// These shared handles are backed by retained segment graphs (or the retained
// fallback chord or retained composed contexts), so clearing a queued snapshot
// never frees assets in render.
#[derive(Clone, Debug)]
struct TransitionSnapshot {
    tempo: f64,
    groove: u8,
    style: Arc<PreparedStyle>,
    band: Option<Arc<PreparedBand>>,
    chord: Arc<Chord>,
}

#[derive(Clone, Debug)]
enum Event {
    HostStart {
        segment: Segment,
        iteration: u32,
    },
    HostPhrase {
        index: usize,
        command: u8,
        sequence: u32,
    },
    HostEnd {
        explicit: bool,
    },
    CurveStep {
        curve: Curve,
        start: u64,
        channel: u32,
        index: u32,
        previous: Option<f32>,
        order: u64,
    },
    Source(PreparedEventKind),
    Segment {
        segment: Option<Segment>,
        iteration: u32,
        anchor_now: bool,
    },
    End {
        segment: Segment,
        iteration: u32,
    },
    Transition {
        target: Option<Segment>,
        snapshot: TransitionSnapshot,
        intro: Option<TransitionSnapshot>,
        embellishment: Embellishment,
        anchor_now: bool,
    },
    Target(Option<Segment>),
    Intro {
        target: Segment,
        snapshot: TransitionSnapshot,
    },
    Command(Command),
    NoteOn {
        channel: u32,
        note: u8,
        velocity: u8,
        duration: u64,
    },
    NoteOff {
        channel: u32,
        note: u8,
    },
    Control {
        channel: u32,
        cc: u8,
        value: f32,
        reset: Option<f32>,
    },
    PitchBend {
        channel: u32,
        value: i32,
        reset: Option<i32>,
    },
}
/// Typed output dispatch inside the shared musical event scheduler.
enum AudioOutput<'a> {
    F32(&'a mut [f32]),
    I16(&'a mut [i16]),
    Discard,
}

impl Event {
    fn priority(&self) -> u8 {
        match self {
            Self::HostStart { .. } | Self::HostEnd { .. } => 3,
            Self::HostPhrase { .. } => 8,
            Self::CurveStep { curve, .. } => {
                if curve.event_type == 4 {
                    1
                } else {
                    2
                }
            }
            Self::NoteOn { .. } | Self::NoteOff { .. } => 0,
            Self::Control { .. } => 1,
            Self::PitchBend { .. } => 2,
            Self::Segment { .. }
            | Self::End { .. }
            | Self::Transition { .. }
            | Self::Target(_)
            | Self::Intro { .. } => 3,
            Self::Source(source) => match source {
                PreparedEventKind::Style(_) => 4,
                PreparedEventKind::Band(_) => 5,
                PreparedEventKind::Tempo(_) => 6,
                PreparedEventKind::Chord(_) => 7,
                PreparedEventKind::Command(_) => 8,
            },
            Self::Command(_) => 8,
        }
    }
}

/// Mutable playback clock, queues and synthesis state.
///
/// Prepared [`Segment`] handles remain immutable and shareable. Move a
/// performance to its owning rendering thread and serialize control/render
/// access through `&mut self`; this type creates no worker threads or command
/// sender. Build, load, release stopped assets and drop on a host control thread.
/// Rendering never invokes resolvers or accesses the filesystem.
///
/// Play, stop and transition enqueue commands; their effects occur during the
/// next rendering or advancement call. Execution errors fault the performance;
/// create a new one to recover. Instances retain asset graphs across stop and
/// replacement until an explicit control-thread release or final destruction.
pub struct Performance {
    preparation_mode: PreparationMode,
    host_preparation: Option<Box<HostPreparation>>,
    host_epoch: u64,
    max_events: usize,
    clock: Clock,
    sample_rate: u32,
    channels: Channels,
    control: Queue<Event>,
    music: Queue<Event>,
    random: Random,
    trace: Vec<TraceEvent>,
    trace_capacity: usize,
    max_channels: u32,
    segment: Option<Segment>,
    segment_start: u64,
    in_bridge: bool,
    style: Option<Arc<PreparedStyle>>,
    band: Option<Arc<PreparedBand>>,
    chord: Arc<Chord>,
    tempo: f64,
    signature: TimeSignature,
    groove: u8,
    groove_range: u8,
    variation: u32,
    variation_pattern: Option<usize>,
    pattern_last: Option<usize>,
    pattern_used: Vec<bool>,
    variation_history: Vec<VariationHistory>,
    shared_inversion: SharedInversion,
    backend: Option<Box<dyn RenderBackend>>,
    faulted: bool,
    diagnostics: Vec<PlaybackDiagnostic>,
    curve_work_remaining: usize,
    retained_segments: Vec<Segment>,
    // Segments validated for shared inversion on the control thread. Bounded
    // by the same retained-segment limit; dispatch only reads this cache.
    eager_shared_segments: Vec<Segment>,
    retained_transition_chords: Vec<Arc<Chord>>,
    max_retained_segments: usize,
    max_retained_transition_chords: usize,
    fallback_chord: Arc<Chord>,
}
impl Performance {
    /// Start with the documented [`PerformanceBuilder`] defaults.
    pub fn builder() -> PerformanceBuilder {
        PerformanceBuilder::default()
    }
    /// Configured audio frames per second.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    /// Configured mono or interleaved-stereo layout.
    pub fn channels(&self) -> Channels {
        self.channels
    }
    /// Current meter used for grid, beat and measure scheduling.
    pub fn time_signature(&self) -> TimeSignature {
        self.signature
    }
    /// Current tempo, measured in quarter notes per minute.
    pub fn beats_per_minute(&self) -> f64 {
        self.tempo
    }
    /// Absolute audio frames rendered or advanced since construction, including
    /// silence and release tails. Stereo scalars count as half as many frames.
    pub fn position(&self) -> Frames {
        Frames(self.clock.frame)
    }
    /// Whole ticks on the musical clock; a quarter note has 768 ticks.
    /// Readback floors the exact tempo-map position, clamping below zero and
    /// saturating at u64::MAX. Fractional ticks remain internal across render
    /// calls and tempo changes. This value continues advancing through silence.
    pub fn musical_position(&self) -> Ticks {
        Ticks(self.clock.whole_tick())
    }
    /// Whether a segment is currently active. Queued play has not started yet;
    /// queued stop has not stopped it yet. Notes extending past a natural end,
    /// and release tails after a stop/end, can still sound when this is false.
    pub fn is_playing(&self) -> bool {
        self.segment.is_some()
    }
    /// Recorded trace events, empty unless trace capacity was enabled.
    pub fn trace(&self) -> &[TraceEvent] {
        &self.trace
    }
    /// Deduplicated nonfatal approximations and omitted notes observed so far.
    pub fn diagnostics(&self) -> &[PlaybackDiagnostic] {
        &self.diagnostics
    }
    fn diagnose(&mut self, diagnostic: PlaybackDiagnostic) {
        // Three distinct values exist (aftertouch types 5 and 6, omitted notes);
        // capacity is reserved at construction so this never allocates.
        if !self.diagnostics.contains(&diagnostic) {
            self.diagnostics.push(diagnostic);
        }
    }
    /// Discard trace entries while keeping reserved capacity. Run on a control
    /// thread because recorded chord data may own heap allocations.
    pub fn clear_trace(&mut self) {
        self.trace.clear()
    }
    /// Total random draws consumed by this instance, including discarded notes
    /// or pattern choices when the source algorithm requests those draws.
    pub fn random_draws(&self) -> u64 {
        self.random.draws
    }
    /// Commit half-open musical windows up to an absolute deadline.
    /// Splitting these calls can affect shared inversion groups. Audio buffer
    /// partitioning does not.
    ///
    /// Supported with immediate play:
    /// - constant style, tempo and chord state;
    /// - 4/4 or 6/8 meter with 4 grids per beat;
    /// - uniquely selected normal or fill patterns with matching part spans;
    /// - a single variation (variation 1), zero ranges and offsets, full
    ///   variation masks and play mode 14;
    /// - root-only chord changes within one nonlooping 4/4 phrase.
    ///
    /// Equal deadlines are no-ops; decreasing deadlines leave state unchanged.
    /// Existing render/advance methods return recoverable `PreparationRequired`
    /// before backend, clocks, queues, trace or output change if their inclusive
    /// end is not covered. Prepare farther and retry. Zero-frame renders apply
    /// only committed due actions. Preparation itself never dispatches audio.
    /// Finite traversal count, phrase plans and conservative maximum single-call
    /// note/window work are bounded by `max_events` before accepting playback.
    /// More caller deadlines can add windows across calls. Infinite or
    /// larger finite loops are not supported.
    /// Capacity/RNG/overflow failures during commitment fault this performance.
    pub fn prepare_until(&mut self, deadline: Ticks) -> Result<PreparationProgress, PlaybackError> {
        self.ensure_active()?;
        let mut host = self
            .host_preparation
            .take()
            .ok_or(PlaybackError::InvalidConfiguration(
                "no host-driven play to prepare",
            ))?;
        let result = host.prepare(deadline.0, self);
        self.host_preparation = Some(host);
        if matches!(
            result,
            Err(PlaybackError::CapacityExceeded(_)
                | PlaybackError::RandomSequenceExhausted
                | PlaybackError::TimeOverflow)
        ) {
            self.faulted = true;
        }
        result
    }
    fn check_preparation(&self, frames: u64) -> Result<(), PlaybackError> {
        if let Some(host) = &self.host_preparation {
            host.check_render(
                self.clock
                    .frame
                    .checked_add(frames)
                    .ok_or(PlaybackError::TimeOverflow)?,
            )?;
        }
        Ok(())
    }
    /// Queue playback or replacement of an already prepared segment.
    ///
    /// The command follows [`Timing`] and takes effect during rendering or
    /// advancement, rather than during this call. First playback clips at
    /// `play_start`; additional traversals use `loop_start..loop_end` (or the
    /// segment end when `loop_end == 0`). Repeats count additional traversals.
    /// Tempo, meter, band and chord state preceding each offset is initialized
    /// before its audible timeline; earlier commands remain clipped.
    pub fn play(&mut self, segment: Segment, timing: Timing) -> Result<(), PlaybackError> {
        self.ensure_active()?;
        if self.preparation_mode == PreparationMode::HostDriven {
            if timing != Timing::Instant {
                return Err(PlaybackError::Unsupported(
                    "host preparation currently requires immediate play".into(),
                ));
            }
            let time = self
                .clock
                .boundary(self.segment_start, self.signature, timing)?;
            let epoch = self
                .host_epoch
                .checked_add(1)
                .ok_or(PlaybackError::TimeOverflow)?;
            let host = HostPreparation::new(
                segment.clone(),
                &self.clock,
                time,
                epoch,
                self.max_channels,
                self.max_events,
            )?;
            let retain = self.reserve_segment(&segment)?;
            // This mode has one pending preparation. Replacing it cancels only its
            // future generation; sounding identities are stopped at dispatch.
            self.control.clear();
            self.music
                .retain(|e| matches!(e.value, Event::NoteOff { .. }));
            self.host_preparation = Some(Box::new(host));
            self.host_epoch = epoch;
            if retain {
                self.retained_segments.push(segment);
            }
            return Ok(());
        }
        let retain = self.reserve_segment(&segment)?;
        let shared_cached = self
            .eager_shared_segments
            .iter()
            .any(|old| old.shares_assets_with(&segment));
        let shared_eligible = shared_cached
            || HostPreparation::supports_shared_inversion(
                &segment,
                &self.clock,
                self.max_channels,
                self.max_events,
            );
        let retained = segment.clone();
        let time = self
            .clock
            .boundary(self.segment_start, self.signature, timing)?;
        self.add_control(
            time,
            Event::Segment {
                segment: Some(segment),
                iteration: 0,
                anchor_now: timing == Timing::Instant,
            },
            Conflict::Replace,
        )?;
        if retain {
            self.retained_segments.push(retained.clone());
        }
        // Commit eligibility only after the play command was accepted. Every
        // cached segment is also retained, so the preallocated limit suffices.
        if shared_eligible && !shared_cached {
            self.eager_shared_segments.push(retained);
        }
        Ok(())
    }
    /// Queue a stop at the requested boundary. Once applied, notes enter their
    /// release stages and [`Self::is_playing`] becomes false; continue rendering
    /// to hear the tail. Asset graphs remain retained until explicitly released.
    pub fn stop(&mut self, timing: Timing) -> Result<(), PlaybackError> {
        self.ensure_active()?;
        if self.preparation_mode == PreparationMode::HostDriven {
            if timing != Timing::Instant {
                return Err(PlaybackError::Unsupported(
                    "host preparation currently requires immediate stop".into(),
                ));
            }
            let time = self
                .clock
                .boundary(self.segment_start, self.signature, timing)?;
            self.control.clear();
            self.music
                .retain(|e| matches!(e.value, Event::NoteOff { .. }));
            self.host_preparation = None;
            return self.add_control(time, Event::HostEnd { explicit: true }, Conflict::Append);
        }

        let time = self
            .clock
            .boundary(self.segment_start, self.signature, timing)?;
        self.add_control(
            time,
            Event::Segment {
                segment: None,
                iteration: 0,
                anchor_now: false,
            },
            Conflict::Replace,
        )
    }
    /// Queue a transition at the chosen boundary.
    /// Most bridge classes use one captured current-style measure and score tempo.
    /// Plain Intro with a target uses its start style, score tempo, meter, band
    /// assignment and chord context, retaining the request source global key.
    /// Missing target fields inherit current state. Composed chord contexts stay
    /// retained until control-thread [`Self::release_stopped_assets`].
    /// Controls requested during the bridge align to its own starting boundary.
    ///
    /// `None` targets silence. [`Embellishment::None`] performs direct replacement
    /// at that boundary; without an active style the target also starts directly.
    /// `EndAndIntro` uses an END measure then a target-style INTRO measure.
    /// Pattern class mapping follows Windows DirectMusic; other selection
    /// policies keep their documented limits.
    /// Already sounding notes keep their authored durations across patterns,
    /// natural segment ends and queued bridge targets. Explicit replacements
    /// and stops invalidate them; a transition during a bridge keeps its notes.
    pub fn transition(
        &mut self,
        target: Option<Segment>,
        embellishment: Embellishment,
        timing: Timing,
    ) -> Result<(), PlaybackError> {
        self.ensure_active()?;
        if self.preparation_mode == PreparationMode::HostDriven {
            return Err(PlaybackError::Unsupported(
                "host-driven transitions are not supported".into(),
            ));
        }

        embellishment.command()?;
        if self.segment.is_none() || self.style.is_none() || embellishment == Embellishment::None {
            return match target {
                Some(segment) => self.play(segment, timing),
                None => self.stop(timing),
            };
        }
        let retained = target
            .as_ref()
            .map(|segment| {
                self.reserve_segment(segment)
                    .map(|retain| (segment.clone(), retain))
            })
            .transpose()?;
        let time = self
            .clock
            .boundary(self.segment_start, self.signature, timing)?;
        let mut snapshot = self.transition_snapshot();
        let intro = if embellishment == Embellishment::EndAndIntro {
            target
                .as_ref()
                .map(|segment| self.target_start_snapshot(segment))
        } else {
            None
        };
        // DirectMusic plain Intro consumes the target start context, except its
        // global key remains the source key captured at request time. Construct
        // mixed owned data here, never from the render/advance callback.
        let mut planned_chord = None;
        if embellishment == Embellishment::Intro
            && let Some(segment) = target.as_ref()
        {
            snapshot = self.target_start_snapshot(segment);
            let key = self.chord.key;
            if snapshot.chord.key != key {
                if let Some(retained) = self.retained_transition_chords.iter().find(|chord| {
                    chord.key == key
                        && chord.name == snapshot.chord.name
                        && chord.time == snapshot.chord.time
                        && chord.measure == snapshot.chord.measure
                        && chord.beat == snapshot.chord.beat
                        && chord.silent == snapshot.chord.silent
                        && chord.subchords == snapshot.chord.subchords
                }) {
                    snapshot.chord = retained.clone();
                } else {
                    if self.retained_transition_chords.len() == self.max_retained_transition_chords
                    {
                        return Err(PlaybackError::CapacityExceeded(
                            "retained transition chords",
                        ));
                    }
                    let mut chord = snapshot.chord.as_ref().clone();
                    chord.key = key;
                    let chord = Arc::new(chord);
                    planned_chord = Some(chord.clone());
                    snapshot.chord = chord;
                }
            }
        }
        self.add_control(
            time,
            Event::Transition {
                target,
                intro,
                snapshot,
                embellishment,
                anchor_now: timing == Timing::Instant,
            },
            Conflict::Replace,
        )?;
        // Both pushes use reserved control-thread storage. On any earlier
        // error, only local planned data was dropped and no cache, retained
        // graph or queued command was changed here.
        if let Some(chord) = planned_chord {
            self.retained_transition_chords.push(chord);
        }
        if let Some((segment, true)) = retained {
            self.retained_segments.push(segment)
        }
        Ok(())
    }
    fn transition_snapshot(&self) -> TransitionSnapshot {
        TransitionSnapshot {
            tempo: self.tempo,
            groove: self.groove,
            style: self.style.as_ref().unwrap().clone(),
            band: self.band.clone(),
            chord: self.chord.clone(),
        }
    }
    // Same inheritance/traversal as EndAndIntro. Missing target fields keep
    // the current context; no parsing or loading happens here.
    fn target_start_snapshot(&self, segment: &Segment) -> TransitionSnapshot {
        let mut state = self.transition_snapshot();
        let start = segment.0.file.header.play_start as i32;
        for event in &segment.0.events {
            if event.time > start {
                continue;
            }
            match &event.kind {
                PreparedEventKind::Tempo(t) => state.tempo = *t,
                PreparedEventKind::Style(st) => {
                    state.style = st.clone();
                    if let Some(band) = st.bands.first() {
                        state.band = Some(band.clone());
                    }
                }
                PreparedEventKind::Band(band) => state.band = Some(band.clone()),
                PreparedEventKind::Chord(chord) => state.chord = chord.clone(),
                _ => {}
            }
        }
        state
    }
    fn reserve_segment(&mut self, segment: &Segment) -> Result<bool, PlaybackError> {
        if self
            .retained_segments
            .iter()
            .any(|retained| retained.shares_assets_with(segment))
        {
            return Ok(false);
        }
        if self.retained_segments.len() == self.max_retained_segments {
            return Err(PlaybackError::CapacityExceeded("retained segments"));
        }
        // Reserve before rendering. Pattern changes reuse this storage without
        // allocating or freeing data on the audio callback.
        let references = segment
            .0
            .events
            .iter()
            .filter_map(|event| {
                if let PreparedEventKind::Style(style) = &event.kind {
                    Some(
                        style
                            .file
                            .patterns
                            .iter()
                            .map(|p| p.parts.len())
                            .max()
                            .unwrap_or(0),
                    )
                } else {
                    None
                }
            })
            .max()
            .unwrap_or(0);
        if references > self.variation_history.capacity() {
            self.variation_history
                .reserve(references - self.variation_history.len());
        }
        let patterns = segment
            .0
            .events
            .iter()
            .filter_map(|event| {
                if let PreparedEventKind::Style(style) = &event.kind {
                    Some(style.file.patterns.len())
                } else {
                    None
                }
            })
            .max()
            .unwrap_or(0);
        if patterns > self.pattern_used.capacity() {
            self.pattern_used
                .reserve(patterns - self.pattern_used.len());
        }
        let shared_notes = segment
            .0
            .events
            .iter()
            .filter_map(|event| {
                if let PreparedEventKind::Style(style) = &event.kind {
                    Some(
                        style
                            .file
                            .parts
                            .iter()
                            .filter(|part| part.notes.iter().any(|n| n.inversion_id != 0))
                            .map(|part| part.notes.len())
                            .max()
                            .unwrap_or(0),
                    )
                } else {
                    None
                }
            })
            .max()
            .unwrap_or(0);
        self.shared_inversion.reserve(shared_notes);
        Ok(true)
    }
    /// Prepared graphs remain retained across stop and replacement, preventing
    /// their destruction from running inside rendering. Call this on the host's
    /// control thread after stop has taken effect and pending queues are empty.
    /// Synth instrument/sample retention lasts until the performance is dropped.
    pub fn release_stopped_assets(&mut self) -> Result<(), PlaybackError> {
        if self.segment.is_some() || self.control.peek().is_some() || self.music.peek().is_some() {
            return Err(PlaybackError::InvalidConfiguration(
                "assets can only be released after playback and queued commands stop",
            ));
        }
        self.style = None;
        self.band = None;
        self.chord = self.fallback_chord.clone();
        self.host_preparation = None;
        self.eager_shared_segments.clear();
        self.retained_segments.clear();
        self.retained_transition_chords.clear();
        Ok(())
    }
    /// Set finite linear output gain in `0..=16` (default 1).
    ///
    /// The next output reflects the change for active and future voices. Values
    /// outside the range are rejected before changing synthesis state. Floating
    /// output may exceed unity; signed output uses saturating per-collection mix.
    pub fn set_volume(&mut self, volume: f32) -> Result<(), PlaybackError> {
        if !volume.is_finite() || !(0.0..=16.0).contains(&volume) {
            return Err(PlaybackError::InvalidConfiguration(
                "volume must be finite and in 0..=16",
            ));
        }
        self.ensure_active()?;
        self.backend
            .as_mut()
            .ok_or(PlaybackError::BackendUnavailable)?
            .set_volume(volume)
    }
    /// Advance playback while discarding audio, retaining any enabled event trace.
    /// Attached synthesis advances with the musical clock.
    /// Execution failures fault this instance; recreate it before continuing.
    pub fn advance_frames(&mut self, frames: Frames) -> Result<(), PlaybackError> {
        self.ensure_active()?;
        self.check_preparation(frames.0)?;
        let result = self.process(frames.0, AudioOutput::Discard);
        if result.is_err() {
            self.faulted = true
        }
        result
    }
    /// Fill every scalar sample in the configured mono/interleaved-stereo layout.
    /// On an execution error, the unwritten suffix remains zero and playback faults.
    /// Floating output is finite but may exceed `-1..=1` before host clipping.
    /// An incomplete stereo frame returns an argument error without advancing.
    /// Empty slices apply events already due at the current frame.
    pub fn render(&mut self, output: &mut [f32]) -> Result<(), PlaybackError> {
        // Opt-in coverage rejection is recoverable and leaves output intact.
        if self.preparation_mode == PreparationMode::HostDriven
            && output.len().is_multiple_of(self.channels.count())
        {
            self.ensure_active()?;
            self.check_preparation((output.len() / self.channels.count()) as u64)?;
        }
        output.fill(0.);
        self.ensure_active()?;
        if !output.len().is_multiple_of(self.channels.count()) {
            return Err(PlaybackError::InvalidConfiguration(
                "buffer contains an incomplete audio frame",
            ));
        }
        if self.backend.is_none() {
            return Err(PlaybackError::BackendUnavailable);
        }
        self.check_preparation((output.len() / self.channels.count()) as u64)?;
        let result = self.process(
            (output.len() / self.channels.count()) as u64,
            AudioOutput::F32(output),
        );
        if result.is_err() {
            self.faulted = true
        }
        result
    }
    /// Render signed PCM using per-collection quantization as in DirectMusic and
    /// saturating mixing, with the same event scheduler as the f32 rendering path.
    /// Each collection is quantized and clipped before mixing, matching the
    /// DirectMusic integer path. Buffer alignment and fatal-error behavior are
    /// the same as [`Self::render`]; every requested scalar sample is filled.
    pub fn render_i16(&mut self, output: &mut [i16]) -> Result<(), PlaybackError> {
        // Opt-in coverage rejection is recoverable and leaves output intact.
        if self.preparation_mode == PreparationMode::HostDriven
            && output.len().is_multiple_of(self.channels.count())
        {
            self.ensure_active()?;
            self.check_preparation((output.len() / self.channels.count()) as u64)?;
        }
        output.fill(0);
        self.ensure_active()?;
        if !output.len().is_multiple_of(self.channels.count()) {
            return Err(PlaybackError::InvalidConfiguration(
                "buffer contains an incomplete audio frame",
            ));
        }
        if self.backend.is_none() {
            return Err(PlaybackError::BackendUnavailable);
        }
        self.check_preparation((output.len() / self.channels.count()) as u64)?;
        let result = self.process(
            (output.len() / self.channels.count()) as u64,
            AudioOutput::I16(output),
        );
        if result.is_err() {
            self.faulted = true;
        }
        result
    }
    fn ensure_active(&self) -> Result<(), PlaybackError> {
        if self.faulted {
            Err(PlaybackError::Faulted)
        } else {
            Ok(())
        }
    }
    fn add_control(
        &mut self,
        time: u64,
        event: Event,
        conflict: Conflict,
    ) -> Result<(), PlaybackError> {
        let priority = event.priority();
        self.control.add(time, priority, event, conflict)
    }
    fn add_music(
        &mut self,
        time: u64,
        event: Event,
        conflict: Conflict,
    ) -> Result<(), PlaybackError> {
        let priority = event.priority();
        self.music.add(time, priority, event, conflict)
    }
    fn record(&mut self, tick: u64, kind: TraceKind) -> Result<(), PlaybackError> {
        if self.trace_capacity == 0 {
            return Ok(());
        }
        if self.trace.len() == self.trace_capacity {
            return Err(PlaybackError::CapacityExceeded("trace events"));
        }
        self.trace.push(TraceEvent {
            tick: Ticks(tick),
            frame: Frames(self.clock.frame),
            rng_draws: self.random.draws,
            kind,
        });
        Ok(())
    }
    fn next_control(&self) -> Option<bool> {
        match (self.control.peek(), self.music.peek()) {
            (None, None) => None,
            (Some(_), None) => Some(true),
            (None, Some(_)) => Some(false),
            (Some(a), Some(b)) => Some(a.time <= b.time),
        }
    }
    fn preview_control_block(&mut self, end: u64) -> Result<(), PlaybackError> {
        // The DirectMusic synth batches already submitted controllers per public Render
        // span. Preview only known controls; do not compose ahead, draw RNG,
        // dispatch events early, change traces, or cross a queued state change.
        let mut horizon = end.saturating_add(1);
        let mut off_horizon = self
            .backend
            .as_ref()
            .map_or(horizon, |b| b.note_off_preview_end(end));
        for entry in self.control.iter() {
            if !matches!(entry.value, Event::Control { .. } | Event::PitchBend { .. }) {
                horizon = horizon.min(self.clock.frame_at(entry.time)?.saturating_sub(1));
                off_horizon = off_horizon.min(horizon);
                break;
            }
        }
        // Controllers at the caller end are submitted to this span. A controller
        // one frame later must not retarget its ramp; note-off forecasting keeps
        // its own horizon.
        let controller_horizon = horizon.min(end);
        let Some(backend) = &mut self.backend else {
            return Ok(());
        };
        backend.begin_note_off_preview();
        for queue in [&self.control, &self.music] {
            for entry in queue.iter() {
                if self.clock.frame_at(entry.time)? > horizon.max(off_horizon) {
                    break;
                }
                match &entry.value {
                    Event::NoteOff { channel, note } => {
                        let frame = self.clock.frame_at(entry.time)?;
                        if frame <= off_horizon {
                            backend.preview_note_off(*channel, *note, frame);
                        }
                    }
                    Event::Control {
                        channel, cc, value, ..
                    } if matches!(cc, 1 | 7 | 10 | 11 | 121) => {
                        let frame = self.clock.frame_at(entry.time)?;
                        if frame <= controller_horizon {
                            backend.preview_control(
                                *channel,
                                *cc,
                                *value,
                                entry.time,
                                entry.sequence,
                            );
                        }
                    }
                    Event::CurveStep {
                        curve,
                        start,
                        channel,
                        index,
                        previous,
                        order,
                    } if curve.event_type == 4
                        && matches!(curve.cc_data, 1 | 7 | 10 | 11 | 121) =>
                    {
                        let mut index = *index;
                        let mut previous = *previous;
                        while index < curve.duration / 5 {
                            let tick = start
                                .checked_add(u64::from(index) * 5)
                                .ok_or(PlaybackError::TimeOverflow)?;
                            let frame = self.clock.frame_at(tick)?;
                            if frame > controller_horizon {
                                break;
                            }
                            if self.curve_work_remaining == 0 {
                                return Err(PlaybackError::CapacityExceeded(
                                    "curve previews in one call",
                                ));
                            }
                            self.curve_work_remaining -= 1;
                            let value =
                                curve_value(curve, (index * 5) as f32 / curve.duration as f32)?
                                    / 127.;
                            if previous != Some(value) {
                                backend.preview_control(
                                    *channel,
                                    curve.cc_data,
                                    value,
                                    tick,
                                    *order,
                                );
                            }
                            previous = Some(value);
                            index += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        backend.end_note_off_preview();
        Ok(())
    }
    fn preview_timed_controls(&mut self) -> Result<(), PlaybackError> {
        // DirectMusic voice interpolation can cross a logical control boundary.
        // Preview known controller timestamps only, with the same state-change
        // horizon. This does not forecast note-offs or compose future phrases.
        let Some(mut horizon) = self
            .backend
            .as_ref()
            .and_then(|b| b.timed_control_preview_end())
        else {
            return Ok(());
        };
        for entry in self.control.iter() {
            if !matches!(entry.value, Event::Control { .. } | Event::PitchBend { .. }) {
                horizon = horizon.min(self.clock.frame_at(entry.time)?.saturating_sub(1));
                break;
            }
        }
        let Some(backend) = &mut self.backend else {
            return Ok(());
        };
        backend.clear_timed_control_preview();
        for queue in [&self.control, &self.music] {
            for entry in queue.iter() {
                if self.clock.frame_at(entry.time)? > horizon {
                    break;
                }
                match &entry.value {
                    Event::PitchBend { channel, value, .. } => {
                        backend.preview_timed_pitch(
                            *channel,
                            *value,
                            self.clock.frame_at(entry.time)?,
                            entry.sequence,
                        );
                    }
                    Event::Control {
                        channel, cc, value, ..
                    } if matches!(cc, 1 | 7 | 10 | 11 | 121) => {
                        let frame = self.clock.frame_at(entry.time)?;
                        if frame <= horizon {
                            backend.preview_timed_control(
                                *channel,
                                *cc,
                                *value,
                                frame,
                                entry.sequence,
                            );
                        }
                    }
                    Event::CurveStep {
                        curve,
                        start,
                        channel,
                        index,
                        previous,
                        order,
                    } if curve.event_type == 3
                        || (curve.event_type == 4
                            && matches!(curve.cc_data, 1 | 7 | 10 | 11 | 121)) =>
                    {
                        let mut index = *index;
                        let mut previous = *previous;
                        while index < curve.duration / 5 {
                            let tick = start
                                .checked_add(u64::from(index) * 5)
                                .ok_or(PlaybackError::TimeOverflow)?;
                            let frame = self.clock.frame_at(tick)?;
                            if frame > horizon {
                                break;
                            }
                            if self.curve_work_remaining == 0 {
                                return Err(PlaybackError::CapacityExceeded(
                                    "curve previews in one call",
                                ));
                            }
                            self.curve_work_remaining -= 1;
                            let raw =
                                curve_value(curve, (index * 5) as f32 / curve.duration as f32)?;
                            let value = if curve.event_type == 3 {
                                (raw as i32) as f32
                            } else {
                                raw / 127.
                            };
                            if previous != Some(value) {
                                if curve.event_type == 3 {
                                    backend.preview_timed_pitch(
                                        *channel,
                                        value as i32,
                                        frame,
                                        *order,
                                    );
                                } else {
                                    backend.preview_timed_control(
                                        *channel,
                                        curve.cc_data,
                                        value,
                                        frame,
                                        *order,
                                    );
                                }
                            }
                            previous = Some(value);
                            index += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    fn process(&mut self, frames: u64, mut output: AudioOutput<'_>) -> Result<(), PlaybackError> {
        self.curve_work_remaining = 1_000_000;
        let end = self
            .clock
            .frame
            .checked_add(frames)
            .ok_or(PlaybackError::TimeOverflow)?;
        if end > 1_u64 << 53 {
            return Err(PlaybackError::TimeOverflow);
        }
        if frames != 0
            && let Some(backend) = &mut self.backend
        {
            backend.begin_render_block(frames);
        }
        let mut span_index = 0;
        let span_limit = self
            .backend
            .as_ref()
            .map_or(frames.max(1), |b| b.control_span_limit().max(1));
        let mut span_end = self.clock.frame.saturating_add(span_limit).min(end);
        if let Some(backend) = &mut self.backend {
            backend.begin_control_block(span_end - self.clock.frame, span_index);
        }
        let mut pan_planned = false;
        let mut written = 0;
        let mut processed = 0_usize;
        loop {
            if self.clock.frame == span_end && span_end < end {
                if let Some(backend) = &mut self.backend {
                    backend.end_control_block();
                }
                span_index += 1;
                span_end = self.clock.frame.saturating_add(span_limit).min(end);
                if let Some(backend) = &mut self.backend {
                    backend.begin_control_block(span_end - self.clock.frame, span_index);
                }
                pan_planned = false;
            }
            let next = self.next_control();
            let (time, next_frame) = if let Some(control) = next {
                let time = if control {
                    self.control.peek().unwrap().time
                } else {
                    self.music.peek().unwrap().time
                };
                (time, self.clock.frame_at(time)?.max(self.clock.frame))
            } else {
                (0, end.saturating_add(1))
            };
            let mut until = next_frame.min(span_end);
            let mut count = usize::try_from(until - self.clock.frame)
                .ok()
                .and_then(|frames| frames.checked_mul(self.channels.count()))
                .ok_or(PlaybackError::TimeOverflow)?;
            if count > 0 {
                if !pan_planned {
                    self.preview_control_block(span_end)?;
                    pan_planned = true;
                }
                // Off forecasts can establish a new release boundary.
                // Plan them before timestamped controls and the audio chunk.
                self.preview_timed_controls()?;
                until = until.min(
                    self.clock.frame.saturating_add(
                        self.backend
                            .as_ref()
                            .map_or(u64::MAX, |b| b.trajectory_render_limit())
                            .max(1),
                    ),
                );
                count = usize::try_from(until - self.clock.frame)
                    .ok()
                    .and_then(|frames| frames.checked_mul(self.channels.count()))
                    .ok_or(PlaybackError::TimeOverflow)?;
                match &mut output {
                    AudioOutput::F32(buffer) => self
                        .backend
                        .as_mut()
                        .ok_or(PlaybackError::BackendUnavailable)?
                        .render(&mut buffer[written..written + count], self.channels)?,
                    AudioOutput::I16(buffer) => self
                        .backend
                        .as_mut()
                        .ok_or(PlaybackError::BackendUnavailable)?
                        .render_i16(&mut buffer[written..written + count], self.channels)?,
                    AudioOutput::Discard => {
                        if let Some(backend) = &mut self.backend {
                            let mut scratch = [0_f32; 1024];
                            let mut remaining = count;
                            while remaining > 0 {
                                let block = remaining.min(scratch.len());
                                backend.render(&mut scratch[..block], self.channels)?;
                                remaining -= block;
                            }
                        }
                    }
                }
                written += count;
                self.clock.frame = until;
            }
            if self.clock.frame < next_frame && self.clock.frame < span_end {
                continue;
            }
            if self.clock.frame == span_end && span_end < end {
                continue;
            }
            if next.is_none() || next_frame > end {
                break;
            }
            processed += 1;
            if processed > 1_000_000 {
                return Err(PlaybackError::CapacityExceeded(
                    "events processed in one call",
                ));
            }
            let entry = if next.unwrap() {
                self.control.pop().unwrap()
            } else {
                self.music.pop().unwrap()
            };
            let dispatched_note = matches!(entry.value, Event::NoteOn { .. });
            self.handle(time, entry.value)?;
            if dispatched_note {
                pan_planned = false;
            }
        }
        if let Some(backend) = &mut self.backend {
            backend.end_control_block();
        }
        Ok(())
    }
    fn all_notes_off(&mut self, tick: u64, reset: bool) -> Result<(), PlaybackError> {
        self.record(tick, TraceKind::AllNotesOff)?;
        if let Some(backend) = &mut self.backend {
            backend.all_notes_off()?
        }
        if reset {
            self.record(tick, TraceKind::Reset)?;
            if let Some(backend) = &mut self.backend {
                backend.reset()?
            }
        }
        Ok(())
    }
    fn handle(&mut self, tick: u64, event: Event) -> Result<(), PlaybackError> {
        match event {
            Event::HostStart { segment, iteration } => {
                if iteration == 0 {
                    self.clock.anchor_now(tick);
                    self.music
                        .retain(|e| !matches!(e.value, Event::NoteOff { .. }));
                    self.all_notes_off(tick, false)?;
                }
                self.segment_start = tick;
                self.in_bridge = false;
                self.segment = Some(segment.clone());
                self.record(
                    tick,
                    TraceKind::SegmentStarted {
                        guid: segment.guid(),
                        iteration,
                    },
                )?;
            }
            Event::HostPhrase {
                index,
                command,
                sequence,
            } => {
                self.groove = 1;
                self.groove_range = 0;
                self.record(tick, TraceKind::Command { command, groove: 1 })?;
                self.record(tick, TraceKind::Pattern { index, sequence })?;
                self.record(tick, TraceKind::Reset)?;
                if let Some(backend) = &mut self.backend {
                    backend.reset()?;
                }
                let style = self.style.clone().ok_or({
                    PlaybackError::InvalidConfiguration("prepared phrase has no dispatched style")
                })?;
                for r in &style.file.patterns[index].parts {
                    self.record(
                        tick,
                        TraceKind::Variation {
                            part: r.part_id,
                            mask: 1,
                            channel: u32::from(r.logical_part_id),
                        },
                    )?;
                }
            }
            Event::HostEnd { explicit } => {
                if explicit {
                    self.clock.anchor_now(tick);
                    self.music
                        .retain(|e| !matches!(e.value, Event::NoteOff { .. }));
                    self.all_notes_off(tick, false)?;
                }
                self.segment = None;
                self.style = None;
                self.band = None;
                self.segment_start = tick;
                self.record(tick, TraceKind::Stopped)?;
            }

            Event::CurveStep {
                curve,
                start,
                channel,
                index,
                previous,
                order,
            } => self.step_curve(tick, curve, start, channel, index, previous, order)?,
            Event::Segment {
                segment,
                iteration,
                anchor_now,
            } => {
                if anchor_now {
                    self.clock.anchor_now(tick);
                }
                self.start_segment(tick, segment, iteration, false)?
            }
            Event::End { segment, iteration } => {
                if iteration < segment.repeats() {
                    self.start_segment(tick, Some(segment), iteration + 1, true)?
                } else {
                    self.start_segment(tick, None, 0, true)?
                }
            }
            Event::Transition {
                target,
                snapshot,
                intro,
                embellishment,
                anchor_now,
            } => {
                // Shared inversion across source/bridge/target styles is not supported.
                self.shared_inversion.disable();
                if anchor_now {
                    self.clock.anchor_now(tick);
                }
                self.control.clear();
                if self.in_bridge {
                    self.music
                        .retain(|entry| matches!(entry.value, Event::NoteOff { .. }));
                } else {
                    self.music.clear();
                    self.all_notes_off(tick, false)?;
                }
                self.in_bridge = true;
                // A separately composed bridge owns a new variation sequence,
                // even when its selected pattern and cached style are unchanged.
                self.variation_pattern = None;
                // The composed bridge is a new musical span. Later controls
                // align to its dispatch tick, just as they do for a segment.
                self.segment_start = tick;
                let duration = measure_length(snapshot.style.file.time_signature);
                let tempo = snapshot.tempo;
                let groove = snapshot.groove;
                self.handle(
                    tick,
                    Event::Source(PreparedEventKind::Style(snapshot.style)),
                )?;
                if let Some(band) = snapshot.band {
                    self.handle(tick, Event::Source(PreparedEventKind::Band(band)))?;
                } else {
                    self.band = None;
                }
                self.handle(tick, Event::Source(PreparedEventKind::Tempo(tempo)))?;
                self.handle(
                    tick,
                    Event::Source(PreparedEventKind::Chord(snapshot.chord)),
                )?;
                let next = tick
                    .checked_add(duration)
                    .ok_or(PlaybackError::TimeOverflow)?;
                let follow = if let (Some(state), Some(segment)) = (intro, target.clone()) {
                    Event::Intro {
                        target: segment,
                        snapshot: state,
                    }
                } else {
                    Event::Target(target)
                };
                self.add_control(next, follow, Conflict::Append)?;
                let command = if embellishment == Embellishment::EndAndIntro {
                    4
                } else {
                    embellishment.command()?
                };
                // Composer preserves the effective request groove. Its bridge
                // has range zero, so selection does not randomize it again.
                self.command(tick, &make_command(command, groove, 0))?;
            }
            Event::Intro { target, snapshot } => {
                self.shared_inversion.disable();
                self.music
                    .retain(|entry| matches!(entry.value, Event::NoteOff { .. }));
                let duration = measure_length(snapshot.style.file.time_signature);
                self.handle(
                    tick,
                    Event::Source(PreparedEventKind::Style(snapshot.style)),
                )?;
                if let Some(band) = snapshot.band {
                    self.handle(tick, Event::Source(PreparedEventKind::Band(band)))?;
                }
                self.handle(
                    tick,
                    Event::Source(PreparedEventKind::Tempo(snapshot.tempo)),
                )?;
                self.handle(
                    tick,
                    Event::Source(PreparedEventKind::Chord(snapshot.chord)),
                )?;
                self.add_control(
                    tick.checked_add(duration)
                        .ok_or(PlaybackError::TimeOverflow)?,
                    Event::Target(Some(target)),
                    Conflict::Append,
                )?;
                self.command(tick, &make_command(2, 1, 0))?;
            }
            Event::Target(target) => self.start_segment(tick, target, 0, true)?,
            Event::Source(source) => match source {
                PreparedEventKind::Tempo(tempo) => {
                    self.clock.set_rate(tick, tempo, self.signature)?;
                    self.tempo = tempo;
                    self.record(tick, TraceKind::Tempo(tempo))?
                }
                PreparedEventKind::Chord(chord) => {
                    if self.trace_capacity != 0 {
                        self.record(tick, TraceKind::Chord(chord.as_ref().clone()))?;
                    }
                    self.chord = chord
                }
                PreparedEventKind::Command(command) => self.command(tick, &command)?,
                PreparedEventKind::Style(style) => {
                    validate_signature(style.file.time_signature)?;
                    self.signature = style.file.time_signature;
                    self.clock.set_rate(tick, self.tempo, self.signature)?;
                    self.record(
                        tick,
                        TraceKind::Style {
                            guid: style.file.metadata.guid,
                        },
                    )?;
                    if self
                        .style
                        .as_ref()
                        .is_none_or(|old| !Arc::ptr_eq(old, &style))
                    {
                        self.variation_pattern = None;
                        self.pattern_last = None;
                        self.pattern_used.clear();
                        self.pattern_used.resize(style.file.patterns.len(), false);
                    }
                    self.style = Some(style)
                }
                PreparedEventKind::Band(band) => {
                    self.record(
                        tick,
                        TraceKind::Band {
                            guid: band.file.metadata.guid,
                        },
                    )?;
                    if let Some(backend) = &mut self.backend {
                        backend.band(&band)?
                    }
                    self.band = Some(band)
                }
            },
            Event::Command(command) => self.command(tick, &command)?,
            Event::NoteOn {
                channel,
                note,
                velocity,
                duration,
            } => {
                self.record(
                    tick,
                    TraceKind::NoteOn {
                        channel,
                        note,
                        velocity,
                    },
                )?;
                if let Some(backend) = &mut self.backend {
                    backend.note_on(channel, note, velocity)?
                }
                // Only dispatched notes own a future off. A cancelled pending
                // note-on must never leave an off that can cut a later voice.
                // DirectMusic's final note tool ends a positive composed note
                // one musical tick before its graph duration, with a one-tick
                // minimum. Keep the composed duration and RNG history
                // intact; only an actually dispatched on creates this endpoint.
                let emitted_duration = duration.saturating_sub(1).max(1);
                self.add_music(
                    tick.checked_add(emitted_duration)
                        .ok_or(PlaybackError::TimeOverflow)?,
                    Event::NoteOff { channel, note },
                    Conflict::Append,
                )?;
            }
            Event::NoteOff { channel, note } => {
                self.record(tick, TraceKind::NoteOff { channel, note })?;
                if let Some(backend) = &mut self.backend {
                    backend.note_off(channel, note)?
                }
            }
            Event::Control {
                channel,
                cc,
                value,
                reset,
            } => {
                self.record(
                    tick,
                    TraceKind::Control {
                        channel,
                        cc,
                        value,
                        reset,
                    },
                )?;
                if let Some(backend) = &mut self.backend {
                    backend.control(channel, cc, value, reset)?
                }
            }
            Event::PitchBend {
                channel,
                value,
                reset,
            } => {
                self.record(
                    tick,
                    TraceKind::PitchBend {
                        channel,
                        value,
                        reset,
                    },
                )?;
                if let Some(backend) = &mut self.backend {
                    backend.pitch_bend(channel, value, reset)?
                }
            }
        }
        Ok(())
    }
    fn start_segment(
        &mut self,
        tick: u64,
        segment: Option<Segment>,
        iteration: u32,
        preserve_notes: bool,
    ) -> Result<(), PlaybackError> {
        if iteration == 0 {
            if let Some(segment) = &segment
                && !preserve_notes
            {
                if self
                    .eager_shared_segments
                    .iter()
                    .any(|old| old.shares_assets_with(segment))
                {
                    self.shared_inversion.start_host();
                } else {
                    self.shared_inversion.start(&segment.0);
                }
            } else {
                // Explicit stops and natural ends end shared inversion. A queued
                // transition target remains unsupported even when notes carry.
                self.shared_inversion.disable();
            }
        }
        // Automatic traversals keep the original segment and remaining count.
        self.control.clear();
        if preserve_notes {
            self.music
                .retain(|entry| matches!(entry.value, Event::NoteOff { .. }));
        } else {
            self.music.clear();
            self.all_notes_off(tick, false)?;
        }
        self.in_bridge = false;
        // Explicit primary replay starts fresh; automatic segment loops retain history.
        if iteration == 0 {
            self.variation_pattern = None;
            self.pattern_last = None;
            self.pattern_used.fill(false);
        }
        self.segment_start = tick;
        let Some(segment) = segment else {
            self.segment = None;
            self.style = None;
            self.band = None;
            self.record(tick, TraceKind::Stopped)?;
            return Ok(());
        };
        self.record(
            tick,
            TraceKind::SegmentStarted {
                guid: segment.guid(),
                iteration,
            },
        )?;
        let h = segment.0.file.header;
        let start = if iteration == 0 {
            h.play_start
        } else {
            h.loop_start
        };
        let end = if iteration != 0 && h.loop_end != 0 {
            h.loop_end
        } else {
            h.length
        };
        if end <= start {
            return Err(PlaybackError::InvalidData(
                "segment playback span is empty".into(),
            ));
        }
        if start != 0 {
            // Reconstruct the state at the clip boundary before scheduling its
            // audible timeline. Prefix commands remain clipped: replaying them
            // here would generate a pattern that never belonged to this span.
            // Use original times and priorities so successive partial bands
            // merge in order, with the normal queue-conflict policy intact.
            for source in &segment.0.events {
                if !is_state_change(&source.kind) {
                    continue;
                }
                let local = if source.time == -1 {
                    0
                } else {
                    u32::try_from(source.time).map_err(|_| {
                        PlaybackError::InvalidData(
                            "negative event time other than startup -1".into(),
                        )
                    })?
                };
                if local < start {
                    self.add_control(
                        u64::from(local),
                        Event::Source(source.kind.clone()),
                        Conflict::Replace,
                    )?;
                }
            }
            while let Some(prefix) = self.control.pop() {
                self.handle(tick, prefix.value)?;
            }
        }
        for source in &segment.0.events {
            // A startup state sentinel belongs before ordinary prefix state.
            // It was already applied above and must not overwrite newer state.
            if start != 0 && source.time == -1 && is_state_change(&source.kind) {
                continue;
            }
            let local = if source.time == -1 {
                start
            } else {
                u32::try_from(source.time).map_err(|_| {
                    PlaybackError::InvalidData("negative event time other than startup -1".into())
                })?
            };
            if local < start || local > end {
                continue;
            }
            let at = tick
                .checked_add(u64::from(local - start))
                .ok_or(PlaybackError::TimeOverflow)?;
            self.add_control(at, Event::Source(source.kind.clone()), Conflict::Replace)?;
        }
        self.add_control(tick, Event::Command(make_command(0, 1, 0)), Conflict::Keep)?;
        self.add_control(
            tick.checked_add(u64::from(end - start))
                .ok_or(PlaybackError::TimeOverflow)?,
            Event::End {
                segment: segment.clone(),
                iteration,
            },
            Conflict::Keep,
        )?;
        self.segment = Some(segment);
        Ok(())
    }
    fn command(&mut self, tick: u64, command: &Command) -> Result<(), PlaybackError> {
        if command.command == 0 {
            self.groove = command.groove_level;
            self.groove_range = command.groove_range;
            if command.groove_range != 0 {
                self.groove = (u32::from(self.groove)
                    + self.random.range(u32::from(command.groove_range))?)
                .min(100) as u8
            }
        } else if command.command >= 6 {
            return Err(PlaybackError::Unsupported(format!(
                "command {}",
                command.command
            )));
        }
        self.record(
            tick,
            TraceKind::Command {
                command: command.command,
                groove: self.groove,
            },
        )?;
        let Some(style) = self.style.clone() else {
            return Ok(());
        };
        let Some(index) =
            self.select_pattern(&style, command.command, tick, command.repeat_mode)?
        else {
            return Ok(());
        };
        let pattern = &style.file.patterns[index];
        self.record(
            tick,
            TraceKind::Pattern {
                index,
                sequence: self.variation,
            },
        )?;
        // Pattern changes and queued/natural segment ends do not invalidate
        // notes already sounding. DirectMusic keeps their authored durations.
        self.music
            .retain(|entry| matches!(entry.value, Event::NoteOff { .. }));
        self.record(tick, TraceKind::Reset)?;
        if let Some(backend) = &mut self.backend {
            backend.reset()?;
        }
        if self.variation_pattern != Some(index) {
            self.variation_history.clear();
            self.variation_history
                .resize(pattern.parts.len(), VariationHistory::default());
            self.variation_pattern = Some(index);
        }
        self.generate_pattern(tick, &style, pattern)?;
        let duration = measure_length(self.signature)
            .checked_mul(u64::from(pattern.length_measures))
            .ok_or(PlaybackError::TimeOverflow)?;
        if duration == 0 {
            return Err(PlaybackError::InvalidData("pattern length is zero".into()));
        }
        self.add_music(
            tick.checked_add(duration)
                .ok_or(PlaybackError::TimeOverflow)?,
            Event::Command(Command {
                repeat_mode: command.repeat_mode,
                ..make_command(0, self.groove, self.groove_range)
            }),
            Conflict::Keep,
        )?;
        self.variation = self.variation.wrapping_add(1);
        Ok(())
    }
    fn select_pattern(
        &mut self,
        style: &PreparedStyle,
        command: u8,
        tick: u64,
        repeat_mode: u8,
    ) -> Result<Option<usize>, PlaybackError> {
        let patterns = &style.file.patterns;
        if patterns.is_empty() {
            return Ok(None);
        }
        // DirectMusic command ordinals and pattern embellishment flags have
        // different INTRO/BREAK ordering. DirectMusic command tracks and
        // Composer transitions use this mapping, not bit tests of the ordinal.
        let mask = match command {
            0 => 0, // NORMAL
            1 => 1, // FILL
            2 => 4, // INTRO
            3 => 2, // BREAK
            4 => 8, // END
            // Command-track END_AND_INTRO selects normal; Composer expands two stages.
            5 => 0,
            other => return Err(PlaybackError::Unsupported(format!("command {other}"))),
        };
        // The DirectMusic style engine widens eligibility only when the preceding
        // pool is empty: requested class at this groove, requested class at any
        // groove, normal at this groove, then any pattern.
        let groove = self.groove;
        let accepts = |pattern: &Pattern, tier| {
            let requested = pattern.embellishment == mask || pattern.embellishment & mask != 0;
            let in_groove = groove >= pattern.groove_bottom && groove <= pattern.groove_top;
            match tier {
                0 => requested && in_groove,
                1 => requested,
                2 => pattern.embellishment == 0 && in_groove,
                _ => true,
            }
        };
        let mut tier = 0;
        while tier < 4 {
            if patterns.iter().any(|p| accepts(p, tier)) {
                break;
            }
            tier += 1;
        }
        // DirectMusic primary selection takes the longest phrase fitting before the
        // next authored command or span end. If none fits, it takes the longest
        // requested phrase and the boundary cuts it. Class/groove retries take
        // their longest phrase without fitting; the final any-pattern pool keeps
        // every length. One-measure normal phrases participate in all pools.
        let horizon = self
            .control
            .iter()
            .find(|e| {
                e.time > tick
                    && matches!(
                        &e.value,
                        Event::Source(PreparedEventKind::Command(_))
                            | Event::End { .. }
                            | Event::Target(_)
                            | Event::Intro { .. }
                    )
            })
            .map_or(u64::MAX, |e| e.time - tick);
        let measure = measure_length(self.signature);
        let longest = patterns
            .iter()
            .filter(|p| accepts(p, tier))
            .map(|p| p.length_measures)
            .max();
        let length = match tier {
            0 => patterns
                .iter()
                .filter(|p| accepts(p, tier) && u64::from(p.length_measures) * measure <= horizon)
                .map(|p| p.length_measures)
                .max()
                .or(longest),
            1 | 2 => longest,
            _ => None,
        };
        let eligible_pattern =
            |p: &Pattern| accepts(p, tier) && length.is_none_or(|n| p.length_measures == n);
        let eligible = patterns.iter().filter(|p| eligible_pattern(p)).count();
        if eligible == 0 {
            return Ok(None);
        }
        let previous = self.pattern_last;
        let all = || {
            patterns
                .iter()
                .enumerate()
                .filter(|(_, p)| eligible_pattern(p))
        };
        let choice = match repeat_mode {
            0 => all()
                .nth(self.random.next()? as usize % eligible)
                .map(|(i, _)| i),
            1 => previous.filter(|&i| patterns.get(i).is_some_and(eligible_pattern)),
            2 | 3 => {
                // DirectMusic stores the global index but bounds its successor
                // by eligible count before indexing that pool, which is visible
                // when patterns are reordered (non-contiguous pools).
                let rank = match previous {
                    Some(i) => {
                        if i + 1 < eligible {
                            i + 1
                        } else {
                            0
                        }
                    }
                    None if repeat_mode == 3 => self.random.next()? as usize % eligible,
                    None => 0,
                };
                all().nth(rank).map(|(i, _)| i)
            }
            4 => {
                let remaining = all().filter(|(i, _)| Some(*i) != previous).count();
                if remaining == 0 {
                    all().next().map(|(i, _)| i)
                } else {
                    all()
                        .filter(|(i, _)| Some(*i) != previous)
                        .nth(self.random.next()? as usize % remaining)
                        .map(|(i, _)| i)
                }
            }
            5 => {
                if all().all(|(i, _)| self.pattern_used[i]) {
                    self.pattern_used.fill(false);
                }
                let remaining = all().filter(|(i, _)| !self.pattern_used[*i]).count();
                all()
                    .filter(|(i, _)| !self.pattern_used[*i])
                    .nth(self.random.next()? as usize % remaining)
                    .map(|(i, _)| i)
            }
            other => {
                return Err(PlaybackError::Unsupported(format!(
                    "pattern repeat mode {other}"
                )));
            }
        };
        let choice = match choice {
            Some(i) => i,
            None => {
                all()
                    .nth(self.random.next()? as usize % eligible)
                    .unwrap()
                    .0
            }
        };
        self.pattern_last = Some(choice);
        if repeat_mode == 5 {
            self.pattern_used[choice] = true;
        }
        Ok(Some(choice))
    }

    fn generate_pattern(
        &mut self,
        tick: u64,
        style: &PreparedStyle,
        pattern: &Pattern,
    ) -> Result<(), PlaybackError> {
        let end = tick
            .checked_add(
                measure_length(self.signature)
                    .checked_mul(u64::from(pattern.length_measures))
                    .ok_or(PlaybackError::TimeOverflow)?,
            )
            .ok_or(PlaybackError::TimeOverflow)?;
        let mut begin = tick;
        let mut chord = self.chord.clone();
        loop {
            let next = self.control.iter().find_map(|entry| {
                if entry.time > begin
                    && entry.time < end
                    && let Event::Source(PreparedEventKind::Chord(chord)) = &entry.value
                {
                    return Some((entry.time, chord.clone()));
                }
                None
            });
            let until = next.as_ref().map_or(end, |(time, _)| *time);
            self.generate_pattern_window(tick, begin, until, &chord, style, pattern)?;
            let Some((time, next_chord)) = next else {
                break;
            };
            begin = time;
            chord = next_chord;
        }
        Ok(())
    }
    fn generate_pattern_window(
        &mut self,
        tick: u64,
        begin: u64,
        until: u64,
        chord: &Chord,
        style: &PreparedStyle,
        pattern: &Pattern,
    ) -> Result<(), PlaybackError> {
        let mut locks = [None; 256];
        for (reference_index, reference) in pattern.parts.iter().enumerate() {
            let part = style
                .file
                .parts
                .iter()
                .find(|part| part.part_id == reference.part_id)
                .ok_or_else(|| {
                    PlaybackError::InvalidData("pattern references missing part".into())
                })?;
            let subchord = chord
                .subchords
                .iter()
                .find(|c| {
                    reference.subchord_level < 32 && c.levels & (1 << reference.subchord_level) != 0
                })
                .or_else(|| chord.subchords.first())
                .cloned()
                .unwrap_or_else(default_subchord);
            let (eligible, fallback) =
                crate::music::variation::eligible(&part.variation_choices, &subchord);
            let lock = usize::from(reference.variation_lock_id);
            if lock == 0 || locks[lock].is_none() {
                let current = self.variation_history[reference_index].current();
                locks[lock] = Some(if begin != tick && current & eligible != 0 {
                    current
                } else {
                    self.variation_history[reference_index].choose_chord(
                        reference.random_variation,
                        eligible,
                        fallback,
                        &mut self.random,
                    )?
                });
            }
            let mut mask = locks[lock].unwrap();
            if !self.variation_history[reference_index].initialized() {
                if eligible & mask == 0 && eligible != 0 {
                    mask = self.variation_history[reference_index].choose_chord(
                        reference.random_variation,
                        eligible,
                        fallback,
                        &mut self.random,
                    )?;
                }
                self.variation_history[reference_index].mark_initialized();
            }
            self.variation_history[reference_index].selected(mask);
            let channel = u32::from(reference.logical_part_id);
            if channel >= self.max_channels {
                return Err(PlaybackError::CapacityExceeded("logical channels"));
            }
            self.record(
                tick,
                TraceKind::Variation {
                    part: part.part_id,
                    mask,
                    channel,
                },
            )?;
            self.generate_notes(
                tick,
                (begin, until, chord.key),
                part,
                &subchord,
                mask,
                channel,
            )?;
            self.generate_curves(tick, begin, until, part, mask, channel)?;
        }
        Ok(())
    }
    fn generate_notes(
        &mut self,
        tick: u64,
        window: (u64, u64, u8),
        part: &Part,
        chord: &SubChord,
        variation: u32,
        channel: u32,
    ) -> Result<(), PlaybackError> {
        let (begin, until, key) = window;
        // A part's out-of-span tail contributes membership but must not consume
        // group state before a natural loop. Such queued ons are cancelled at
        // the existing segment boundary; dispatched-note offs remain separate.
        let shared_until = self
            .control
            .iter()
            .filter(|entry| entry.time >= tick && matches!(entry.value, Event::End { .. }))
            .map(|entry| entry.time)
            .min()
            .unwrap_or(until)
            .min(until);
        self.shared_inversion
            .prepare((tick, begin, shared_until, key), chord, part, variation)?;
        for (note_index, note) in part.notes.iter().enumerate() {
            if note.variation & variation == 0 {
                continue;
            }
            // DirectMusic chord lookup uses the authored grid before timing offsets/ranges.
            let nominal_offset = note_offset(note.grid_start, 0, part.time_signature)?;
            let nominal = tick.saturating_add_signed(nominal_offset);
            if (begin != tick && nominal < begin) || nominal >= until {
                continue;
            }
            let flags = if note.play_mode_flags == 16 {
                part.play_mode_flags
            } else {
                note.play_mode_flags
            };
            let Some(converted) = convert(chord, key, flags, note.music_value)? else {
                self.diagnose(PlaybackDiagnostic::IgnoredNote);
                continue;
            };
            let note_value = converted.midi;
            // Only supported single-reference groups have a prepared pitch.
            // Other shared IDs keep their existing behavior.
            let note_value = if let Some(value) = self.shared_inversion.value(note_index) {
                value
            } else if flags <= 15
                && note.inversion_id == 0
                && part.invert_lower <= 127
                && part.invert_upper <= 127
            {
                let Some(value) = converted.style_value(
                    chord.inversion_points,
                    part.invert_lower,
                    part.invert_upper,
                ) else {
                    self.diagnose(PlaybackDiagnostic::IgnoredNote);
                    continue;
                };
                value
            } else {
                // Generic conversion for unsupported mode flags, shared
                // inversion IDs and values outside the MIDI range.
                if note_value != 0
                    && note.inversion_id == 0
                    && flags & 12 != 0
                    && matches!(chord.inversion_points, 0x00ff_ffff | 0xffff_ffff)
                    && part.invert_lower <= 127
                    && part.invert_upper <= 127
                {
                    let mut value = i16::from(note_value);
                    while value < i16::from(part.invert_lower) {
                        value += 12;
                    }
                    while value > i16::from(part.invert_upper) {
                        value -= 12;
                    }
                    // DirectMusic's narrow ranges can underflow before the final MIDI
                    // octave correction, so preserve the intermediate byte wrap.
                    let value = value as u8;
                    if value > 127 {
                        116 + (value - 116) % 12
                    } else {
                        value
                    }
                } else {
                    note_value
                }
            };
            // DirectMusic style composition randomizes each attribute independently.
            // Keep time/duration/velocity draw order explicit for scripted replay;
            // DirectMusic's generator is not the same stream as Rust's seeded RNG.
            let offset = note_offset(note.grid_start, note.time_offset, part.time_signature)?
                + self.random.note_range(note.time_range)?;
            let duration =
                i64::from(note.duration) + self.random.note_range(note.duration_range)?;
            let velocity = i64::from(note.velocity)
                + self.random.note_range(u32::from(note.velocity_range))?;
            // DirectMusic wraps to a byte before limiting to MIDI 1..127.
            // In particular, negative velocity becomes 127, not 1.
            let velocity = (velocity.rem_euclid(256) as u8).clamp(1, 127);
            // Negative/zero durations can be visible in the DirectMusic graph, but
            // its final output tool emits neither note-on nor note-off.
            if duration <= 0 {
                continue;
            }
            let at = if offset < 0 {
                tick.saturating_sub(offset.unsigned_abs())
            } else {
                tick.checked_add(offset as u64)
                    .ok_or(PlaybackError::TimeOverflow)?
            };
            self.add_music(
                at,
                Event::NoteOn {
                    channel,
                    note: note_value,
                    velocity,
                    duration: duration as u64,
                },
                Conflict::Append,
            )?;
        }
        Ok(())
    }
    fn generate_curves(
        &mut self,
        tick: u64,
        begin: u64,
        until: u64,
        part: &Part,
        variation: u32,
        channel: u32,
    ) -> Result<(), PlaybackError> {
        for curve in &part.curves {
            if curve.variation & variation == 0 {
                continue;
            }
            match curve.event_type {
                3 | 4 => {}
                5 | 6 => {
                    self.diagnose(PlaybackDiagnostic::IgnoredAftertouch {
                        event_type: curve.event_type,
                    });
                    continue;
                }
                other => {
                    return Err(PlaybackError::Unsupported(format!(
                        "curve event type {other}"
                    )));
                }
            }
            let offset = note_offset(curve.grid_start, curve.time_offset, part.time_signature)?;
            let start = if offset < 0 {
                tick.saturating_sub(offset.unsigned_abs())
            } else {
                tick.checked_add(offset as u64)
                    .ok_or(PlaybackError::TimeOverflow)?
            };
            if (begin != tick && start < begin) || start >= until {
                continue;
            }
            self.generate_curve(curve, start, channel)?;
        }
        Ok(())
    }
    fn generate_curve(
        &mut self,
        curve: &Curve,
        start: u64,
        channel: u32,
    ) -> Result<(), PlaybackError> {
        if curve.event_type == 4
            && (!(0..=127).contains(&curve.start_value) || !(0..=127).contains(&curve.end_value))
        {
            return Ok(());
        }
        if curve.duration / 5 == 0 {
            return Ok(());
        }
        let order = self.music.reserve_order()?;
        let previous = if curve.event_type == 3 {
            Some(f32::from(curve.start_value))
        } else {
            None
        };
        let Some(index) = self.next_curve_step(curve, 0, previous)? else {
            return Ok(());
        };
        let event = Event::CurveStep {
            curve: curve.clone(),
            start,
            channel,
            index,
            previous,
            order,
        };
        let time = start
            .checked_add(u64::from(index) * 5)
            .ok_or(PlaybackError::TimeOverflow)?;
        self.music
            .add_ordered(time, event.priority(), event, Conflict::Append, order)?;
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn step_curve(
        &mut self,
        tick: u64,
        curve: Curve,
        start: u64,
        channel: u32,
        index: u32,
        previous: Option<f32>,
        order: u64,
    ) -> Result<(), PlaybackError> {
        let raw = curve_value(&curve, (index * 5) as f32 / curve.duration as f32)?;
        let value = if curve.event_type == 4 {
            raw / 127.
        } else {
            (raw as i32) as f32
        };
        if previous != Some(value) {
            let event = if curve.event_type == 4 {
                Event::Control {
                    channel,
                    cc: curve.cc_data,
                    value,
                    reset: Some(if curve.flags & 1 != 0 {
                        f32::from(curve.reset_value) / 127.
                    } else {
                        value
                    }),
                }
            } else {
                Event::PitchBend {
                    channel,
                    value: value as i32,
                    reset: if curve.flags & 1 != 0 {
                        Some(value as i32)
                    } else {
                        None
                    },
                }
            };
            self.handle(tick, event)?;
        }
        if let Some(index) = self.next_curve_step(&curve, index + 1, Some(value))? {
            let time = start
                .checked_add(u64::from(index) * 5)
                .ok_or(PlaybackError::TimeOverflow)?;
            let event = Event::CurveStep {
                curve,
                start,
                channel,
                index,
                previous: Some(value),
                order,
            };
            self.music
                .add_ordered(time, event.priority(), event, Conflict::Append, order)?;
        }
        Ok(())
    }
    fn next_curve_step(
        &mut self,
        curve: &Curve,
        mut index: u32,
        previous: Option<f32>,
    ) -> Result<Option<u32>, PlaybackError> {
        while index < curve.duration / 5 {
            if self.curve_work_remaining == 0 {
                return Err(PlaybackError::CapacityExceeded(
                    "curve evaluations in one call",
                ));
            }
            self.curve_work_remaining -= 1;
            let raw = curve_value(curve, (index * 5) as f32 / curve.duration as f32)?;
            let value = if curve.event_type == 4 {
                raw / 127.
            } else {
                (raw as i32) as f32
            };
            if previous != Some(value) {
                return Ok(Some(index));
            }
            index += 1;
        }
        Ok(None)
    }
}
fn is_state_change(kind: &PreparedEventKind) -> bool {
    matches!(
        kind,
        PreparedEventKind::Tempo(_)
            | PreparedEventKind::Style(_)
            | PreparedEventKind::Band(_)
            | PreparedEventKind::Chord(_)
    )
}
fn make_command(kind: u8, groove: u8, range: u8) -> Command {
    Command {
        time: 0,
        measure: 0,
        beat: 0,
        command: kind,
        groove_level: groove,
        groove_range: range,
        repeat_mode: 0,
    }
}
fn default_subchord() -> SubChord {
    SubChord {
        chord_pattern: 1,
        scale_pattern: 0xab5ab5,
        inversion_points: 0,
        levels: u32::MAX,
        chord_root: 0,
        scale_root: 0,
    }
}
fn default_chord() -> Arc<Chord> {
    Arc::new(Chord {
        key: 0,
        name: String::new(),
        time: 0,
        measure: 0,
        beat: 0,
        silent: false,
        subchords: vec![default_subchord()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        formats::{Note, PartReference, SegmentFile, SegmentHeader, StyleFile},
        loader::{PreparedEvent, PreparedSegment},
    };
    fn note(value: u16, variation: u32) -> crate::formats::Note {
        Note {
            grid_start: 0,
            variation,
            duration: 384,
            time_offset: 0,
            music_value: value,
            velocity: 100,
            time_range: 0,
            duration_range: 0,
            velocity_range: 0,
            inversion_id: 0,
            play_mode_flags: 0,
        }
    }
    fn part() -> Part {
        let mut choices = [0; 32];
        // These note/curve controls require unrestricted chord eligibility.
        // No-match sequential fallback is tested separately.
        choices[..2].fill(0x7fff_ffff);
        Part {
            variation_choices: choices,
            part_id: Guid::from_bytes_le([1; 16]),
            notes: vec![note(60, 1), note(61, 2)],
            ..Part::default()
        }
    }
    fn reference(channel: u16, lock: u8, mode: u8) -> PartReference {
        PartReference {
            part_id: Guid::from_bytes_le([1; 16]),
            logical_part_id: channel,
            variation_lock_id: lock,
            random_variation: mode,
            ..PartReference::default()
        }
    }
    fn source(part: Part, references: Vec<PartReference>, extra: Vec<PreparedEvent>) -> Segment {
        let mut events = vec![
            PreparedEvent {
                time: -1,
                kind: PreparedEventKind::Style(Arc::new(PreparedStyle {
                    file: StyleFile {
                        time_signature: TimeSignature::default(),
                        tempo: 120.,
                        parts: vec![part],
                        patterns: vec![Pattern {
                            groove_bottom: 1,
                            groove_top: 100,
                            length_measures: 2,
                            parts: references,
                            ..Pattern::default()
                        }],
                        ..StyleFile::default()
                    },
                    bands: vec![],
                })),
            },
            PreparedEvent {
                time: 0,
                kind: PreparedEventKind::Tempo(120.),
            },
        ];
        events.extend(extra);
        Segment(Arc::new(PreparedSegment {
            file: SegmentFile {
                header: SegmentHeader {
                    length: 6144,
                    ..SegmentHeader::default()
                },
                ..SegmentFile::default()
            },
            events,
            diagnostics: vec![],
            duration: std::time::Duration::from_secs(4),
        }))
    }
    fn recording(script: Vec<u32>) -> Performance {
        Performance::builder()
            .sample_rate(48000)
            .trace_capacity(1000)
            .max_events(128)
            .scripted_rng(script)
            .build_inner(None)
            .unwrap()
    }
    #[test]
    fn ineligible_patterns_do_not_bias_the_admissible_random_draw() {
        // DirectMusic marker pools keep balanced choices after inserting or
        // moving a different-class pattern. Keep one draw per selection, but
        // do not reduce it through the unrelated total pattern count first.
        let normal = Pattern {
            groove_bottom: 1,
            groove_top: 100,
            length_measures: 2,
            ..Pattern::default()
        };
        let style = |patterns| PreparedStyle {
            file: StyleFile {
                time_signature: TimeSignature::default(),
                patterns,
                ..StyleFile::default()
            },
            bands: vec![],
        };
        let plain = style(vec![normal.clone(), normal.clone()]);
        let mut expected_player = recording((0..6).collect());
        let expected: Vec<_> = (0..6)
            .map(|_| {
                expected_player
                    .select_pattern(&plain, 0, 0, 0)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        for excluded in [
            Pattern {
                embellishment: 1,
                ..normal.clone()
            },
            Pattern {
                groove_bottom: 20,
                ..normal.clone()
            },
            Pattern {
                length_measures: 1,
                ..normal.clone()
            },
        ] {
            for insertion in 0..3 {
                let mut patterns = plain.file.patterns.clone();
                patterns.insert(insertion, excluded.clone());
                let mixed = style(patterns);
                let mut player = recording((0..6).collect());
                let actual: Vec<_> = (0..6)
                    .map(|_| {
                        let index = player.select_pattern(&mixed, 0, 0, 0).unwrap().unwrap();
                        assert_ne!(index, insertion);
                        index - usize::from(index > insertion)
                    })
                    .collect();
                assert_eq!(actual, expected, "ineligible insertion at {insertion}");
                assert_eq!(player.random.draws, 6);
            }
        }
    }
    #[test]
    fn locked_parts_share_one_random_draw_unlocked_parts_do_not() {
        for (lock, script, expected, draws) in [
            (7, vec![0, 1], vec![(0, 61), (1, 61)], 2),
            (0, vec![0, 0, 1], vec![(0, 60), (1, 61)], 3),
        ] {
            let source = source(
                part(),
                vec![reference(0, lock, 1), reference(1, lock, 1)],
                vec![],
            );
            let mut p = recording(script);
            p.play(source, Timing::Instant).unwrap();
            p.advance_frames(Frames(1)).unwrap();
            let notes: Vec<_> = p
                .trace()
                .iter()
                .filter_map(|e| {
                    if let TraceKind::NoteOn { channel, note, .. } = e.kind {
                        Some((channel, note))
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(notes, expected);
            assert_eq!(p.random_draws(), draws);
        }
    }
    #[test]
    fn note_ranges_change_attributes_independently() {
        for (ranges, draws, expected) in [
            ((20, 0, 0), vec![0, 0], (758, 384, 100)),
            ((0, 20, 0), vec![0, 19], (768, 393, 100)),
            ((0, 0, 20), vec![0, 0], (768, 384, 90)),
            ((10, 20, 8), vec![0, 0, 18, 6], (763, 392, 102)),
        ] {
            let mut part = part();
            part.notes.truncate(1);
            let n = &mut part.notes[0];
            n.grid_start = 4;
            (n.time_range, n.duration_range, n.velocity_range) = ranges;
            let mut p = recording(draws.clone());
            p.play(
                source(part, vec![reference(0, 0, 0)], vec![]),
                Timing::Instant,
            )
            .unwrap();
            p.advance_frames(Frames(40000)).unwrap();
            let events: Vec<_> = p
                .trace()
                .iter()
                .filter_map(|e| match e.kind {
                    TraceKind::NoteOn { velocity, .. } => Some((e.tick.0, velocity)),
                    TraceKind::NoteOff { .. } => Some((e.tick.0, 0)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                events,
                [(expected.0, expected.2), (expected.0 + expected.1 - 1, 0)],
                "{ranges:?}"
            );
            assert_eq!(p.random_draws(), draws.len() as u64);
        }
    }
    #[test]
    fn nonpositive_random_duration_is_silent_and_consumes_ranges() {
        let mut part = part();
        part.notes.truncate(1);
        let n = &mut part.notes[0];
        n.grid_start = 4;
        n.duration = 1;
        n.duration_range = 20;
        n.velocity_range = 20;
        let mut p = recording(vec![0, 0, 19]);
        p.play(
            source(part, vec![reference(0, 0, 0)], vec![]),
            Timing::Instant,
        )
        .unwrap();
        p.advance_frames(Frames(40000)).unwrap();
        assert!(
            !p.trace()
                .iter()
                .any(|e| matches!(e.kind, TraceKind::NoteOn { .. } | TraceKind::NoteOff { .. }))
        );
        assert_eq!(p.random_draws(), 3);
    }
    #[test]
    fn style_velocity_wraps_then_clamps_to_one_through_127() {
        for (velocity, range, draw, expected) in [
            (0, 0, 0, 1),
            (1, 20, 0, 127),
            (1, 20, 9, 1),
            (127, 20, 19, 127),
            (64, 3, 2, 65),
        ] {
            let mut part = part();
            part.notes.truncate(1);
            part.notes[0].velocity = velocity;
            part.notes[0].velocity_range = range;
            let mut p = recording(if range == 0 { vec![0] } else { vec![0, draw] });
            p.play(
                source(part, vec![reference(0, 0, 0)], vec![]),
                Timing::Instant,
            )
            .unwrap();
            p.advance_frames(Frames(1)).unwrap();
            let value = p.trace().iter().find_map(|e| {
                if let TraceKind::NoteOn { velocity, .. } = e.kind {
                    Some(velocity)
                } else {
                    None
                }
            });
            assert_eq!(value, Some(expected));
        }
    }
    fn curve(kind: u8) -> Curve {
        Curve {
            grid_start: 0,
            variation: 1,
            duration: 20,
            reset_duration: 0,
            time_offset: 0,
            start_value: 0,
            end_value: 127,
            reset_value: 64,
            event_type: kind,
            curve_shape: 0,
            cc_data: 7,
            flags: 1,
        }
    }
    #[test]
    fn control_curve_samples_and_reset_values_follow_source_spacing() {
        let mut part = part();
        part.notes.clear();
        part.curves = vec![curve(4)];
        let mut p = recording(vec![0]);
        p.play(
            source(part, vec![reference(0, 0, 0)], vec![]),
            Timing::Instant,
        )
        .unwrap();
        p.advance_frames(Frames(700)).unwrap();
        let controls: Vec<_> = p
            .trace()
            .iter()
            .filter_map(|e| {
                if let TraceKind::Control { value, reset, .. } = e.kind {
                    Some((e.tick.0, value, reset))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            controls,
            vec![
                (0, 0., Some(64. / 127.)),
                (5, 0.25, Some(64. / 127.)),
                (10, 0.5, Some(64. / 127.)),
                (15, 0.75, Some(64. / 127.))
            ]
        );
    }
    #[test]
    fn all_curve_shapes_and_pitch_reset_are_deterministic() {
        let expected = [0.5, 1., 0.0625, 0.5_f32.sqrt(), 0.5];
        for (shape, value) in expected.into_iter().enumerate() {
            let mut c = curve(4);
            c.curve_shape = shape as u8;
            assert!((curve_value(&c, 0.5).unwrap() / 127. - value).abs() < 1e-6);
        }
        let mut part = part();
        part.notes.clear();
        let mut c = curve(3);
        c.duration = 10;
        c.start_value = 8192;
        c.end_value = 9000;
        part.curves = vec![c];
        let mut p = recording(vec![0]);
        p.play(
            source(part, vec![reference(0, 0, 0)], vec![]),
            Timing::Instant,
        )
        .unwrap();
        p.advance_frames(Frames(500)).unwrap();
        let pitch: Vec<_> = p
            .trace()
            .iter()
            .filter_map(|e| {
                if let TraceKind::PitchBend { value, reset, .. } = e.kind {
                    Some((e.tick.0, value, reset))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(pitch, vec![(5, 8596, Some(8596))]);
    }
    #[test]
    fn unsupported_reference_features_remain_observable_without_breaking_playback() {
        let mut part = part();
        part.curves = vec![curve(5), curve(5), curve(6)];
        let mut p = recording(vec![0, 0]);
        p.play(
            source(part, vec![reference(0, 0, 2)], vec![]),
            Timing::Instant,
        )
        .unwrap();
        p.advance_frames(Frames(1)).unwrap();
        assert_eq!(
            p.diagnostics(),
            &[
                PlaybackDiagnostic::IgnoredAftertouch { event_type: 5 },
                PlaybackDiagnostic::IgnoredAftertouch { event_type: 6 }
            ]
        );
        assert!(
            p.trace()
                .iter()
                .any(|e| matches!(e.kind, TraceKind::NoteOn { .. }))
        );
    }
    #[test]
    fn tempo_control_precedes_equal_time_note_off() {
        // Author duration 385 so the final note-off still lands on tick 384.
        let mut part = part();
        for note in &mut part.notes {
            note.duration += 1;
        }
        let source = source(
            part,
            vec![reference(0, 0, 0)],
            vec![PreparedEvent {
                time: 384,
                kind: PreparedEventKind::Tempo(60.),
            }],
        );
        let mut p = recording(vec![0]);
        p.play(source, Timing::Instant).unwrap();
        p.advance_frames(Frames(12000)).unwrap();
        let simultaneous: Vec<_> = p
            .trace()
            .iter()
            .filter(|e| e.frame.0 == 12000)
            .map(|e| &e.kind)
            .collect();
        assert!(matches!(simultaneous[0], TraceKind::Tempo(60.)));
        assert!(matches!(simultaneous[1], TraceKind::NoteOff { .. }));
    }
    #[test]
    fn long_curves_fit_small_queue_and_keep_original_source_order() {
        let mut part = part();
        part.notes.clear();
        let mut a = curve(4);
        a.duration = 400000;
        a.cc_data = 7;
        let mut b = a.clone();
        b.time_offset = 5;
        b.cc_data = 11;
        b.flags = 0;
        part.curves = vec![a, b];
        let mut p = Performance::builder()
            .sample_rate(48000)
            .max_events(4)
            .trace_capacity(100)
            .scripted_rng(vec![0])
            .build_inner(None)
            .unwrap();
        p.play(
            source(part, vec![reference(0, 0, 0)], vec![]),
            Timing::Instant,
        )
        .unwrap();
        p.advance_frames(Frames(400)).unwrap();
        let controls: Vec<_> = p
            .trace()
            .iter()
            .filter_map(|e| {
                if let TraceKind::Control {
                    cc, value, reset, ..
                } = e.kind
                {
                    Some((e.tick.0, cc, value, reset))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(
            controls
                .iter()
                .filter(|e| e.0 == 5)
                .map(|e| e.1)
                .collect::<Vec<_>>(),
            vec![7, 11]
        );
        assert!(
            controls
                .iter()
                .filter(|e| e.1 == 11)
                .all(|e| e.3 == Some(e.2))
        );
    }
    #[test]
    fn source_graphs_survive_rendered_stop_and_release_explicitly() {
        let source = source(part(), vec![reference(0, 0, 0)], vec![]);
        let weak = Arc::downgrade(&source.0);
        let mut p = recording(vec![0]);
        p.play(source, Timing::Instant).unwrap();
        assert!(p.release_stopped_assets().is_err());
        p.advance_frames(Frames(0)).unwrap();
        p.stop(Timing::Instant).unwrap();
        p.advance_frames(Frames(0)).unwrap();
        assert!(!p.is_playing());
        assert!(weak.upgrade().is_some());
        p.release_stopped_assets().unwrap();
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn retention_capacity_rejects_new_graphs_until_control_thread_release() {
        let first = source(part(), vec![reference(0, 0, 0)], vec![]);
        let second = source(part(), vec![reference(0, 0, 0)], vec![]);
        let mut p = Performance::builder()
            .sample_rate(48000)
            .max_retained_segments(1)
            .scripted_rng(vec![0; 20])
            .build_inner(None)
            .unwrap();
        p.play(first.clone(), Timing::Instant).unwrap();
        p.play(first, Timing::Instant).unwrap();
        assert!(matches!(
            p.play(second.clone(), Timing::Instant),
            Err(PlaybackError::CapacityExceeded("retained segments"))
        ));
        p.advance_frames(Frames(0)).unwrap();
        p.stop(Timing::Instant).unwrap();
        p.advance_frames(Frames(0)).unwrap();
        p.release_stopped_assets().unwrap();
        p.play(second, Timing::Instant).unwrap();
    }
    #[test]
    fn offset_prefix_uses_latest_state_after_startup_without_replaying_commands() {
        let mut segment = source(
            part(),
            vec![reference(0, 0, 0)],
            vec![
                PreparedEvent {
                    time: 200,
                    kind: PreparedEventKind::Command(make_command(1, 99, 0)),
                },
                PreparedEvent {
                    time: 500,
                    kind: PreparedEventKind::Style(Arc::new(PreparedStyle {
                        file: StyleFile {
                            time_signature: TimeSignature {
                                beats_per_measure: 6,
                                beat: 8,
                                grids_per_beat: 3,
                            },
                            tempo: 90.,
                            ..StyleFile::default()
                        },
                        bands: vec![],
                    })),
                },
            ],
        );
        Arc::get_mut(&mut segment.0).unwrap().file.header.play_start = 768;
        let mut p = recording(vec![]);
        p.play(segment, Timing::Instant).unwrap();
        p.advance_frames(Frames(0)).unwrap();
        assert_eq!(
            p.time_signature(),
            TimeSignature {
                beats_per_measure: 6,
                beat: 8,
                grids_per_beat: 3
            }
        );
        assert_eq!(p.beats_per_minute(), 120.);
        let commands: Vec<_> = p
            .trace()
            .iter()
            .filter_map(|event| {
                if let TraceKind::Command { command, .. } = event.kind {
                    Some(command)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(commands, vec![0]);
    }
    #[derive(Default)]
    struct TimedPreviewLog {
        pitches: Vec<(u32, i32, u64, u64)>,
        controls: Vec<(u32, u8, u64, u64)>,
        block_controls: Vec<(u32, u8, u64, u64)>,
        clears: usize,
        offs: usize,
        off_frames: Vec<u64>,
        off_previews: (usize, usize),
    }
    struct TimedPreviewBackend(Arc<std::sync::Mutex<TimedPreviewLog>>);
    impl RenderBackend for TimedPreviewBackend {
        fn timed_control_preview_end(&self) -> Option<u64> {
            Some(10000)
        }
        fn clear_timed_control_preview(&mut self) {
            let mut log = self.0.lock().unwrap();
            log.controls.clear();
            log.pitches.clear();
            log.clears += 1;
        }
        fn preview_timed_pitch(&mut self, ch: u32, value: i32, frame: u64, order: u64) {
            self.0
                .lock()
                .unwrap()
                .pitches
                .push((ch, value, frame, order));
        }
        fn preview_timed_control(&mut self, ch: u32, cc: u8, _v: f32, frame: u64, order: u64) {
            self.0.lock().unwrap().controls.push((ch, cc, frame, order));
        }
        fn preview_control(&mut self, ch: u32, cc: u8, _v: f32, tick: u64, order: u64) {
            self.0
                .lock()
                .unwrap()
                .block_controls
                .push((ch, cc, tick, order));
        }
        fn begin_note_off_preview(&mut self) {
            self.0.lock().unwrap().off_previews.0 += 1;
        }
        fn end_note_off_preview(&mut self) {
            self.0.lock().unwrap().off_previews.1 += 1;
        }
        fn preview_note_off(&mut self, _ch: u32, _note: u8, frame: u64) {
            let mut log = self.0.lock().unwrap();
            log.offs += 1;
            log.off_frames.push(frame);
        }
        fn band(&mut self, _b: &Arc<PreparedBand>) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn note_on(&mut self, _ch: u32, _note: u8, _v: u8) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn note_off(&mut self, _ch: u32, _note: u8) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn all_notes_off(&mut self) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn reset(&mut self) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn control(
            &mut self,
            _ch: u32,
            _cc: u8,
            _v: f32,
            _reset: Option<f32>,
        ) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn pitch_bend(
            &mut self,
            _ch: u32,
            _v: i32,
            _reset: Option<i32>,
        ) -> Result<(), PlaybackError> {
            Ok(())
        }
        fn render(&mut self, out: &mut [f32], _ch: Channels) -> Result<(), PlaybackError> {
            out.fill(0.);
            Ok(())
        }
        fn render_i16(&mut self, out: &mut [i16], _ch: Channels) -> Result<(), PlaybackError> {
            out.fill(0);
            Ok(())
        }
        fn set_volume(&mut self, _v: f32) -> Result<(), PlaybackError> {
            Ok(())
        }
    }
    // DirectMusic distinguishes a controller at the caller end from end+1.
    // This is separate from the note-off horizon.
    #[test]
    fn controller_caller_end_preserves_off_horizon_and_state_barriers() {
        for barrier in [false, true] {
            let log = Arc::new(std::sync::Mutex::new(TimedPreviewLog::default()));
            let mut p = Performance::builder()
                .sample_rate(22050)
                .build_with_backend(Box::new(TimedPreviewBackend(log.clone())))
                .unwrap();
            p.clock
                .set_rate(0, 1722.65625, TimeSignature::default())
                .unwrap();
            assert_eq!(p.clock.frame_at(65).unwrap(), 65);
            p.handle(
                0,
                Event::NoteOn {
                    channel: 0,
                    note: 60,
                    velocity: 127,
                    duration: 66,
                },
            )
            .unwrap();
            if barrier {
                p.add_control(
                    64,
                    Event::Source(PreparedEventKind::Tempo(100.)),
                    Conflict::Append,
                )
                .unwrap();
            }
            for tick in [63, 64, 65] {
                for cc in [1, 7, 10, 11, 121] {
                    p.add_music(
                        tick,
                        Event::Control {
                            channel: 0,
                            cc,
                            value: 0.,
                            reset: None,
                        },
                        Conflict::Append,
                    )
                    .unwrap();
                }
            }
            let queued = p
                .music
                .iter()
                .map(|e| (e.time, e.priority, e.sequence))
                .collect::<Vec<_>>();
            let control = p
                .control
                .iter()
                .map(|e| (e.time, e.priority, e.sequence))
                .collect::<Vec<_>>();
            let trace = p.trace().to_vec();
            let draws = p.random.draws;
            p.preview_control_block(64).unwrap();
            let expected = [63, 64]
                .into_iter()
                .filter(|t| !barrier || *t < 64)
                .flat_map(|t| [1, 7, 10, 11, 121].map(|cc| (cc, t)))
                .collect::<Vec<_>>();
            assert_eq!(
                log.lock()
                    .unwrap()
                    .block_controls
                    .iter()
                    .map(|r| (r.1, r.2))
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                log.lock().unwrap().off_frames,
                if barrier { vec![] } else { vec![65] }
            );
            assert_eq!(log.lock().unwrap().off_previews, (1, 1));
            p.render_i16(&mut []).unwrap();
            assert_eq!(log.lock().unwrap().off_previews, (1, 1));
            assert_eq!(
                p.music
                    .iter()
                    .map(|e| (e.time, e.priority, e.sequence))
                    .collect::<Vec<_>>(),
                queued
            );
            assert_eq!(
                p.control
                    .iter()
                    .map(|e| (e.time, e.priority, e.sequence))
                    .collect::<Vec<_>>(),
                control
            );
            assert_eq!(p.trace(), trace);
            assert_eq!(p.random.draws, draws);
            assert_eq!(p.clock.frame, 0);
        }
    }
    #[test]
    fn controller_curve_expansion_obeys_caller_end_without_consuming_queue() {
        for (end, barrier, expected) in [
            (68, false, vec![64]),
            (69, false, vec![64, 69]),
            (100, true, vec![64]),
        ] {
            let log = Arc::new(std::sync::Mutex::new(TimedPreviewLog::default()));
            let mut p = Performance::builder()
                .sample_rate(22050)
                .build_with_backend(Box::new(TimedPreviewBackend(log.clone())))
                .unwrap();
            p.clock
                .set_rate(0, 1722.65625, TimeSignature::default())
                .unwrap();
            if barrier {
                p.add_control(69, Event::Target(None), Conflict::Append)
                    .unwrap();
            }
            p.add_music(
                64,
                Event::CurveStep {
                    curve: curve(4),
                    start: 64,
                    channel: 0,
                    index: 0,
                    previous: None,
                    order: 7,
                },
                Conflict::Append,
            )
            .unwrap();
            let queue = p
                .music
                .iter()
                .map(|e| (e.time, e.priority, e.sequence))
                .collect::<Vec<_>>();
            p.curve_work_remaining = 8;
            p.preview_control_block(end).unwrap();
            assert_eq!(
                log.lock()
                    .unwrap()
                    .block_controls
                    .iter()
                    .map(|r| r.2)
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(p.curve_work_remaining, 8 - expected.len());
            assert_eq!(
                p.music
                    .iter()
                    .map(|e| (e.time, e.priority, e.sequence))
                    .collect::<Vec<_>>(),
                queue
            );
            assert!(p.trace().is_empty());
            assert_eq!(p.random.draws, 0);
        }
    }
    #[test]
    fn timed_attack_preview_preserves_state_horizon_and_event_identity() {
        for state in [
            Event::Source(PreparedEventKind::Tempo(100.)),
            Event::Segment {
                segment: None,
                iteration: 0,
                anchor_now: true,
            },
            Event::Target(None),
        ] {
            let log = Arc::new(std::sync::Mutex::new(TimedPreviewLog::default()));
            let mut p = Performance::builder()
                .sample_rate(22050)
                .build_with_backend(Box::new(TimedPreviewBackend(log.clone())))
                .unwrap();
            p.clock.set_rate(0, 125., TimeSignature::default()).unwrap();
            p.add_control(192, state, Conflict::Append).unwrap();
            for tick in [160, 320] {
                p.add_music(
                    tick,
                    Event::Control {
                        channel: 0,
                        cc: 10,
                        value: 0.,
                        reset: None,
                    },
                    Conflict::Append,
                )
                .unwrap();
            }
            p.add_music(
                100,
                Event::NoteOn {
                    channel: 0,
                    note: 60,
                    velocity: 127,
                    duration: 100,
                },
                Conflict::Append,
            )
            .unwrap();
            p.add_music(
                200,
                Event::NoteOff {
                    channel: 0,
                    note: 60,
                },
                Conflict::Append,
            )
            .unwrap();
            let before = p
                .music
                .iter()
                .map(|e| (e.time, e.sequence))
                .collect::<Vec<_>>();
            p.preview_timed_controls().unwrap();
            {
                let log = log.lock().unwrap();
                assert_eq!(
                    log.controls
                        .iter()
                        .map(|c| (c.0, c.1, c.2))
                        .collect::<Vec<_>>(),
                    [(0, 10, 2205)]
                );
                assert_eq!(log.offs, 0);
                assert_eq!(log.clears, 1);
            }
            assert_eq!(
                before,
                p.music
                    .iter()
                    .map(|e| (e.time, e.sequence))
                    .collect::<Vec<_>>()
            );
            assert_eq!(p.random.draws, 0);
            assert!(p.trace().is_empty());
            p.control.clear();
            p.music.clear();
            p.clock.frame = 2646;
            p.clock
                .set_rate(192, 100., TimeSignature::default())
                .unwrap();
            p.add_music(
                320,
                Event::Control {
                    channel: 2,
                    cc: 7,
                    value: 1.,
                    reset: None,
                },
                Conflict::Append,
            )
            .unwrap();
            p.preview_timed_controls().unwrap();
            let log = log.lock().unwrap();
            assert_eq!(
                log.controls
                    .iter()
                    .map(|c| (c.0, c.1, c.2))
                    .collect::<Vec<_>>(),
                [(2, 7, 4851)]
            );
            assert_eq!(log.clears, 2);
        }
    }
    #[test]
    fn pitch_preview_keeps_horizon_queue_and_rng_identity() {
        for state in [
            Event::Source(PreparedEventKind::Tempo(100.)),
            Event::Segment {
                segment: None,
                iteration: 0,
                anchor_now: true,
            },
            Event::Target(None),
        ] {
            let log = Arc::new(std::sync::Mutex::new(TimedPreviewLog::default()));
            let mut p = Performance::builder()
                .sample_rate(22050)
                .build_with_backend(Box::new(TimedPreviewBackend(log.clone())))
                .unwrap();
            p.clock.set_rate(0, 125., TimeSignature::default()).unwrap();
            p.add_control(192, state, Conflict::Append).unwrap();
            for tick in [160, 320] {
                p.add_music(
                    tick,
                    Event::PitchBend {
                        channel: 0,
                        value: 16383,
                        reset: None,
                    },
                    Conflict::Append,
                )
                .unwrap();
            }
            let before = p
                .music
                .iter()
                .map(|e| (e.time, e.sequence))
                .collect::<Vec<_>>();
            p.preview_timed_controls().unwrap();
            assert_eq!(
                log.lock()
                    .unwrap()
                    .pitches
                    .iter()
                    .map(|v| (v.0, v.1, v.2))
                    .collect::<Vec<_>>(),
                [(0, 16383, 2205)]
            );
            assert_eq!(
                p.music
                    .iter()
                    .map(|e| (e.time, e.sequence))
                    .collect::<Vec<_>>(),
                before
            );
            assert_eq!(p.random.draws, 0);
            assert!(p.trace().is_empty());
            p.music.clear();
            p.control.clear();
            p.preview_timed_controls().unwrap();
            assert!(log.lock().unwrap().pitches.is_empty());
        }
    }
    #[test]
    fn release_preview_horizon_only_owns_dispatched_notes() {
        for state in [
            Event::Source(PreparedEventKind::Tempo(100.)),
            Event::Segment {
                segment: None,
                iteration: 0,
                anchor_now: true,
            },
            Event::Target(None),
        ] {
            let log = Arc::new(std::sync::Mutex::new(TimedPreviewLog::default()));
            let mut p = Performance::builder()
                .sample_rate(22050)
                .build_with_backend(Box::new(TimedPreviewBackend(log.clone())))
                .unwrap();
            p.clock.set_rate(0, 125., TimeSignature::default()).unwrap();
            p.add_control(192, state, Conflict::Append).unwrap();
            p.add_music(
                100,
                Event::NoteOn {
                    channel: 0,
                    note: 60,
                    velocity: 127,
                    duration: 20,
                },
                Conflict::Append,
            )
            .unwrap();
            p.preview_control_block(6000).unwrap();
            assert_eq!(log.lock().unwrap().offs, 0);
            // Only the actual dispatch creates an owned off; the other note is pending.
            p.handle(
                0,
                Event::NoteOn {
                    channel: 0,
                    note: 61,
                    velocity: 127,
                    duration: 161,
                },
            )
            .unwrap();
            p.handle(
                0,
                Event::NoteOn {
                    channel: 0,
                    note: 62,
                    velocity: 127,
                    duration: 321,
                },
            )
            .unwrap();
            let before = p
                .music
                .iter()
                .map(|e| (e.time, e.sequence))
                .collect::<Vec<_>>();
            p.preview_control_block(6000).unwrap();
            assert_eq!(log.lock().unwrap().off_frames, [2205]);
            assert_eq!(log.lock().unwrap().off_previews, (2, 2));
            assert_eq!(
                before,
                p.music
                    .iter()
                    .map(|e| (e.time, e.sequence))
                    .collect::<Vec<_>>()
            );
            assert_eq!(p.random.draws, 0);
            p.render_i16(&mut []).unwrap();
            assert_eq!(log.lock().unwrap().off_previews, (2, 2));
            // Cancellation at a new between-call horizon re-previews an empty set.
            p.music.clear();
            p.preview_control_block(6000).unwrap();
            assert_eq!(log.lock().unwrap().off_previews, (3, 3));
            assert_eq!(log.lock().unwrap().off_frames, [2205]);
        }
    }
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod host_tests;

#[cfg(test)]
mod intro_transition_chord_tests {
    use super::*;
    #[test]
    fn full_control_queue_rejects_planned_chord_before_retained_membership_changes() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/synthetic/dm-intro-owners");
        let mut loader = crate::Loader::new();
        loader.add_resolver(crate::DirectoryResolver::new(root));
        let source = loader.load_segment("source.sgt").unwrap();
        let target = loader.load_segment("target.sgt").unwrap();
        let mut p = Performance::builder()
            .sample_rate(22050)
            .max_events(32)
            .max_retained_transition_chords(1)
            .trace_capacity(1000)
            .build()
            .unwrap();
        p.play(source, Timing::Instant).unwrap();
        p.advance_frames(Frames(22050)).unwrap();
        // Public timing controls coalesce at only a few boundaries. Fill an
        // otherwise unmodified queue internally to isolate its capacity error.
        let mut time = 100_000;
        while p.control.iter().count() < p.max_events {
            p.add_control(time, Event::Target(None), Conflict::Append)
                .unwrap();
            time += 32;
        }
        let before: Vec<_> = p
            .control
            .iter()
            .map(|e| (e.time, e.priority, e.sequence))
            .collect();
        let retained = p.retained_segments.len();
        let state = (
            p.position(),
            p.musical_position(),
            p.random_draws(),
            p.trace().len(),
        );
        assert!(matches!(
            p.transition(Some(target.clone()), Embellishment::Intro, Timing::Measure),
            Err(PlaybackError::CapacityExceeded("queued events"))
        ));
        assert!(p.retained_transition_chords.is_empty());
        assert_eq!(p.retained_segments.len(), retained);
        assert_eq!(
            state,
            (
                p.position(),
                p.musical_position(),
                p.random_draws(),
                p.trace().len()
            )
        );
        assert_eq!(
            before,
            p.control
                .iter()
                .map(|e| (e.time, e.priority, e.sequence))
                .collect::<Vec<_>>()
        );
        p.control.pop().unwrap();
        p.transition(Some(target), Embellishment::Intro, Timing::Measure)
            .unwrap();
        assert_eq!(p.retained_transition_chords.len(), 1);
        assert_eq!(p.retained_segments.len(), retained + 1);
    }
}

#[cfg(test)]
#[path = "clock_performance_tests.rs"]
mod clock_performance_tests;
