#![forbid(unsafe_code)]
use crate::{
    formats::TimeSignature,
    performance::{PlaybackError, Timing},
};
use std::{cmp::Ordering, fmt};
#[path = "exact_limb.rs"]
mod exact_limb;
use exact_limb::{Arena, Term, gcd};

pub(crate) const DEFAULT_CLOCK_BITS: usize = 4096;
const MIN_CLOCK_BITS: usize = 128;
const MAX_CLOCK_BITS: usize = 65536;
const BANK_WIDTH: usize = 5;
const DIVIDED_D: usize = 10;
const TERM_A: usize = 11;
const TERM_B: usize = 12;
const ABS_N: usize = 13;
const TEMP_D: usize = 14;
const REMAINDER: usize = 15;

pub(crate) fn beat_length(sig: TimeSignature) -> u64 {
    3072 / if sig.beat == 0 {
        256
    } else {
        u64::from(sig.beat)
    }
}
pub(crate) fn measure_length(sig: TimeSignature) -> u64 {
    (beat_length(sig) * u64::from(sig.beats_per_measure)).max(1)
}
pub(crate) fn validate_signature(sig: TimeSignature) -> Result<(), PlaybackError> {
    if sig.beats_per_measure == 0
        || sig.grids_per_beat == 0
        || beat_length(sig) < u64::from(sig.grids_per_beat)
    {
        return Err(PlaybackError::InvalidData(
            "time signature has zero-length measure or grid".into(),
        ));
    }
    Ok(())
}
pub(crate) fn note_offset(
    grid: u32,
    offset: i16,
    sig: TimeSignature,
) -> Result<i64, PlaybackError> {
    validate_signature(sig)?;
    let grids = u64::from(sig.grids_per_beat);
    let beat = beat_length(sig);
    let whole = u64::from(grid) / grids * beat;
    let partial = u64::from(grid) % grids * (beat / grids);
    Ok((whole + partial) as i64 + i64::from(offset))
}

#[derive(Clone, Copy)]
struct Epoch {
    tick: u64,
    whole_frame: i128,
    tempo_bits: u64,
    p: u128,
    q: u128,
}

/// Exact active tempo epoch. All large storage is reserved before playback.
/// Fractional frame history is reduced exactly; resource exhaustion never rounds it.
pub(crate) struct Clock {
    pub frame: u64,
    sample_rate: u32,
    capacity_bits: usize,
    active: usize,
    epochs: [Epoch; 2],
    arena: Arena,
}
impl Clone for Clock {
    fn clone(&self) -> Self {
        // Clock clones currently belong to controlling-thread host preflight.
        // Copy only the active state; scratch/inactive data is not musical state.
        let mut copy = Self::new_valid(self.sample_rate, self.capacity_bits);
        copy.frame = self.frame;
        copy.epochs[0] = self.epochs[self.active];
        for offset in 0..BANK_WIDTH {
            copy.arena
                .copy_external(offset, &self.arena, self.base() + offset);
        }
        copy
    }
}
impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let e = self.epochs[self.active];
        f.debug_struct("Clock")
            .field("frame", &self.frame)
            .field("anchor_tick", &e.tick)
            .field("anchor_whole_frame", &e.whole_frame)
            .field("fraction_bits", &self.arena.bits(self.base()))
            .field("denominator_bits", &self.arena.bits(self.base() + 1))
            .field("tempo_bits", &e.tempo_bits)
            .field("capacity_bits", &self.capacity_bits)
            .finish()
    }
}
impl Clock {
    pub fn new(sample_rate: u32) -> Self {
        // PerformanceBuilder validates rate before construction. Tests and
        // controlling-thread prototypes can use fallible with_capacity instead.
        Self::new_valid(sample_rate, DEFAULT_CLOCK_BITS)
    }
    pub fn with_capacity(sample_rate: u32, bits: usize) -> Result<Self, PlaybackError> {
        if !(8000..=384000).contains(&sample_rate) {
            return Err(PlaybackError::InvalidConfiguration(
                "sample rate must be 8000..=384000 Hz",
            ));
        }
        Self::validate_capacity(bits)?;
        Ok(if bits == DEFAULT_CLOCK_BITS {
            Self::new(sample_rate)
        } else {
            Self::new_valid(sample_rate, bits)
        })
    }
    pub fn validate_capacity(bits: usize) -> Result<(), PlaybackError> {
        if !(MIN_CLOCK_BITS..=MAX_CLOCK_BITS).contains(&bits) || !bits.is_multiple_of(64) {
            return Err(PlaybackError::InvalidConfiguration(
                "exact clock bits must be 128..=65536 in multiples of 64",
            ));
        }
        Ok(())
    }
    fn new_valid(sample_rate: u32, bits: usize) -> Self {
        let (p, q) = Self::slope(sample_rate, 100.);
        let epoch = Epoch {
            tick: 0,
            whole_frame: 0,
            tempo_bits: 100f64.to_bits(),
            p,
            q,
        };
        let mut out = Self {
            frame: 0,
            sample_rate,
            capacity_bits: bits,
            active: 0,
            epochs: [epoch; 2],
            arena: Arena::new(bits),
        };
        out.integer_bank(0, epoch);
        out
    }
    fn base(&self) -> usize {
        self.active * BANK_WIDTH
    }
    fn slope(rate: u32, tempo: f64) -> (u128, u128) {
        // Caller validates the supported positive normal tempo. Its f64
        // exponent implies a right shift of 33..72 before mantissa reduction.
        let bits = tempo.to_bits();
        let exponent = ((bits >> 52) & 0x7ff) as i32;
        let mantissa = u128::from((bits & ((1u64 << 52) - 1)) | (1u64 << 52));
        let shift = (1075 - exponent) as u32;
        let numerator = u128::from(rate) * 5 * (1u128 << (shift - 6));
        let common = gcd(numerator, mantissa);
        (numerator / common, mantissa / common)
    }
    fn integer_bank(&mut self, bank: usize, epoch: Epoch) {
        let base = bank * BANK_WIDTH;
        self.arena.put(base, 0);
        self.arena.put(base + 1, 1);
        self.arena.put(base + 2, epoch.q);
        self.arena.put(base + 3, 0);
        self.arena.put(base + 4, epoch.p);
        self.epochs[bank] = epoch;
    }
    pub fn anchor_now(&mut self, tick: u64) {
        let next = 1 - self.active;
        let mut epoch = self.epochs[self.active];
        epoch.tick = tick;
        epoch.whole_frame = i128::from(self.frame);
        self.integer_bank(next, epoch);
        self.active = next;
    }
    fn coefficients(&mut self, bank: usize, p: u128, q: u128) -> Result<(), PlaybackError> {
        let base = bank * BANK_WIDTH;
        self.arena.multiply_u128(base + 2, base + 1, q)?;
        self.arena.multiply_u128(base + 3, base, q)?;
        self.arena.multiply_u128(base + 4, base + 1, p)?;
        Ok(())
    }
    pub fn set_rate(
        &mut self,
        tick: u64,
        tempo: f64,
        sig: TimeSignature,
    ) -> Result<(), PlaybackError> {
        validate_signature(sig)?;
        if !tempo.is_finite() || !(1e-6..=1e6).contains(&tempo) {
            return Err(PlaybackError::InvalidData(
                "tempo must be finite, positive and at most 1000000 BPM".into(),
            ));
        }
        let previous = self.epochs[self.active];
        if previous.tempo_bits == tempo.to_bits() {
            return Ok(());
        }
        let (p, q) = Self::slope(self.sample_rate, tempo);
        let target = 1 - self.active;
        let source = self.base();
        let destination = target * BANK_WIDTH;
        let delta = tick.abs_diff(previous.tick);
        let mut whole = previous.whole_frame;
        if delta == 0 {
            self.arena.copy(destination, source);
            self.arena.copy(destination + 1, source + 1);
        } else {
            let h = gcd(u128::from(delta), previous.q);
            let small_denominator = previous.q / h;
            let g = gcd(
                self.arena.remainder_small(source + 1, small_denominator)?,
                small_denominator,
            );
            self.arena.divide_small_exact(DIVIDED_D, source + 1, g)?;
            self.arena
                .multiply_u128(TERM_A, source, small_denominator / g)?;
            self.arena.multiply_u128(TERM_B, DIVIDED_D, previous.p)?;
            self.arena
                .multiply_u64(TERM_B, TERM_B, (u128::from(delta) / h) as u64)?;
            let negative = if tick >= previous.tick {
                self.arena.add(ABS_N, TERM_A, TERM_B)?;
                false
            } else {
                match self.arena.compare(TERM_A, TERM_B) {
                    Ordering::Less => {
                        self.arena.subtract(ABS_N, TERM_B, TERM_A)?;
                        true
                    }
                    _ => {
                        self.arena.subtract(ABS_N, TERM_A, TERM_B)?;
                        false
                    }
                }
            };
            self.arena
                .multiply_u128(TEMP_D, source + 1, small_denominator / g)?;
            let quotient = self.arena.divide_remainder_u128(ABS_N, TEMP_D, REMAINDER)?;
            let mut integer = i128::try_from(quotient).map_err(|_| PlaybackError::TimeOverflow)?;
            if negative {
                integer = integer.checked_neg().ok_or(PlaybackError::TimeOverflow)?;
                if !self.arena.is_zero(REMAINDER) {
                    integer = integer.checked_sub(1).ok_or(PlaybackError::TimeOverflow)?;
                    self.arena.subtract(REMAINDER, TEMP_D, REMAINDER)?;
                }
            }
            whole = whole
                .checked_add(integer)
                .ok_or(PlaybackError::TimeOverflow)?;
            if self.arena.is_zero(REMAINDER) {
                self.arena.put(destination, 0);
                self.arena.put(destination + 1, 1);
            } else {
                let reduction = gcd(self.arena.remainder_small(REMAINDER, g)?, g);
                self.arena
                    .divide_small_exact(destination, REMAINDER, reduction)?;
                self.arena
                    .divide_small_exact(destination + 1, TEMP_D, reduction)?;
            }
        }
        // Check after exact cancellation; inactive/scratch writes are not a
        // committed state. Both exact and tempo fields change only below.
        if self.arena.bits(destination + 1) > self.capacity_bits
            || self.arena.bits(destination) > self.capacity_bits
        {
            return Err(PlaybackError::CapacityExceeded("exact clock state"));
        }
        self.coefficients(target, p, q)?;
        self.epochs[target] = Epoch {
            tick,
            whole_frame: whole,
            tempo_bits: tempo.to_bits(),
            p,
            q,
        };
        self.active = target;
        Ok(())
    }
    fn compare_frame(&self, tick: u64, frame: u64) -> Ordering {
        let epoch = self.epochs[self.active];
        let base = self.base();
        let whole = epoch.whole_frame.unsigned_abs();
        let terms = [
            Term {
                register: base + 2,
                factor: whole as u64,
                shift: 0,
                negative: epoch.whole_frame < 0,
            },
            Term {
                register: base + 2,
                factor: (whole >> 64) as u64,
                shift: 1,
                negative: epoch.whole_frame < 0,
            },
            Term {
                register: base + 2,
                factor: frame,
                shift: 0,
                negative: true,
            },
            Term {
                register: base + 3,
                factor: 1,
                shift: 0,
                negative: false,
            },
            Term {
                register: base + 4,
                factor: tick.abs_diff(epoch.tick),
                shift: 0,
                negative: tick < epoch.tick,
            },
        ];
        self.arena.compare_terms(&terms)
    }
    // These are checked integer simplifications of the SAME rational epoch,
    // including fractional histories. An overflowing intermediate chooses the
    // limb path; it never approximates, saturates an operand, or changes state.
    fn small_forward(&self, tick: u64) -> Option<(i128, u128)> {
        let e = self.epochs[self.active];
        let base = self.base();
        let denominator = self.arena.as_u128(base + 2)?;
        let d = i128::try_from(denominator).ok()?;
        let u = i128::try_from(self.arena.as_u128(base + 3)?).ok()?;
        let v = i128::try_from(self.arena.as_u128(base + 4)?).ok()?;
        let offset = i128::from(tick) - i128::from(e.tick);
        let numerator = e
            .whole_frame
            .checked_mul(d)?
            .checked_add(u)?
            .checked_add(offset.checked_mul(v)?)?;
        Some((numerator, denominator))
    }
    fn small_whole_state(&self) -> Option<(u64, bool)> {
        let e = self.epochs[self.active];
        let base = self.base();
        let d = i128::try_from(self.arena.as_u128(base + 2)?).ok()?;
        let u = i128::try_from(self.arena.as_u128(base + 3)?).ok()?;
        let v = i128::try_from(self.arena.as_u128(base + 4)?).ok()?;
        let frames = i128::from(self.frame).checked_sub(e.whole_frame)?;
        let numerator = frames.checked_mul(d)?.checked_sub(u)?;
        let tick = i128::from(e.tick).checked_add(numerator.div_euclid(v))?;
        if tick < 0 {
            return Some((0, false));
        }
        if tick > i128::from(u64::MAX) {
            return Some((u64::MAX, true));
        }
        Some((tick as u64, numerator.rem_euclid(v) != 0))
    }
    pub fn frame_at(&self, tick: u64) -> Result<u64, PlaybackError> {
        if let Some((numerator, denominator)) = self.small_forward(tick) {
            if numerator <= 0 {
                return Ok(0);
            }
            let positive = numerator as u128;
            let ceiling =
                positive / denominator + u128::from(!positive.is_multiple_of(denominator));
            return u64::try_from(ceiling).map_err(|_| PlaybackError::TimeOverflow);
        }
        if self.compare_frame(tick, 0) != Ordering::Greater {
            return Ok(0);
        }
        if self.compare_frame(tick, u64::MAX) == Ordering::Greater {
            return Err(PlaybackError::TimeOverflow);
        }
        let (mut low, mut high) = (0u64, u64::MAX);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.compare_frame(tick, middle) == Ordering::Greater {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }
    fn whole_state(&self) -> (u64, bool) {
        if let Some(state) = self.small_whole_state() {
            return state;
        }
        if self.compare_frame(0, self.frame) == Ordering::Greater {
            return (0, false);
        }
        if self.compare_frame(u64::MAX, self.frame) != Ordering::Greater {
            return (
                u64::MAX,
                self.compare_frame(u64::MAX, self.frame) == Ordering::Less,
            );
        }
        let (mut low, mut high) = (0u64, u64::MAX);
        while low < high {
            let span = high - low;
            let middle = low + span / 2 + span % 2;
            if self.compare_frame(middle, self.frame) == Ordering::Greater {
                high = middle - 1;
            } else {
                low = middle;
            }
        }
        (low, self.compare_frame(low, self.frame) == Ordering::Less)
    }
    pub fn whole_tick(&self) -> u64 {
        self.whole_state().0
    }
    pub fn boundary(
        &self,
        start: u64,
        sig: TimeSignature,
        timing: Timing,
    ) -> Result<u64, PlaybackError> {
        let (now, fraction) = self.whole_state();
        if timing == Timing::Instant {
            return Ok(now);
        }
        validate_signature(sig)?;
        let length = match timing {
            Timing::Instant => unreachable!(),
            Timing::Grid => beat_length(sig) / u64::from(sig.grids_per_beat),
            Timing::Beat => beat_length(sig),
            Timing::Measure => measure_length(sig),
        };
        if now < start || (now == start && !fraction) {
            return Ok(start);
        }
        let unit = (now - start) / length;
        start
            .checked_add(
                unit.checked_add(1)
                    .and_then(|n| n.checked_mul(length))
                    .ok_or(PlaybackError::TimeOverflow)?,
            )
            .ok_or(PlaybackError::TimeOverflow)
    }
}

#[cfg(test)]
#[path = "clock_tests.rs"]
mod tests;
