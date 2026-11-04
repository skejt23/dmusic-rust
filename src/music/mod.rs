//! Musical arithmetic and deterministic execution primitives.
//!
//! Algorithms follow GothicKit dmusic b73b270b94714b8ec8d9d0b2a9f3a5c445da52d1,
//! src/{Common,Message,Performance,Style}.c. See THIRD_PARTY_NOTICES.md.
pub(crate) mod clock;
pub(crate) mod inversion;
pub(crate) mod notes;
pub(crate) mod queue;
pub(crate) mod random;
pub(crate) mod variation;

/// Musical time. One quarter note is 768 ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticks(pub u64);
/// Absolute audio frames, independent of mono or stereo scalar sample count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Frames(pub u64);
pub const TICKS_PER_QUARTER: u64 = 768;
