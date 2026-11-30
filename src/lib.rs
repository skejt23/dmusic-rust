//! Safe, pure Rust foundations for style-based DirectMusic assets.
//!
//! Parsing owns its output and never changes its input. Filesystem lookup and
//! playback are separate from the raw binary parsing interfaces.
#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

pub mod error;
pub mod formats;
pub mod guid;
pub mod loader;
pub mod metadata;
pub mod music;
pub mod performance;
pub mod riff;
mod synth;

pub use error::{Diagnostic, DiagnosticKind, ParseError, ParseErrorKind};
pub use formats::{BandFile, DlsFile, SegmentFile, StyleFile};
pub use guid::Guid;
pub use loader::{
    DirectoryResolver, LoadError, LoadErrorKind, LoadLimits, Loader, MemoryResolver, ResolveError,
    Resolver, Segment,
};
pub use metadata::{Metadata, ObjectReference, Version};
pub use music::{Frames, Ticks};
pub use performance::{
    Channels, Embellishment, Performance, PerformanceBuilder, PlaybackDiagnostic, PlaybackError,
    PreparationMode, PreparationProgress, Timing, TraceEvent, TraceKind,
};
pub use riff::{FourCc, ParseContext, ParseLimits};
pub use synth::{AUDIOPATH_DEFAULT_VOICES, PORT_DEFAULT_VOICES};
