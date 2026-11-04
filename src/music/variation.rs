//! DirectMusic variation history for a consecutively active pattern.
use super::random::Random;
use crate::{formats::SubChord, performance::PlaybackError};
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VariationHistory {
    last: Option<u32>,
    used: u32,
    initialized: bool,
}
impl VariationHistory {
    pub fn initialized(&self) -> bool {
        self.initialized
    }
    pub fn mark_initialized(&mut self) {
        self.initialized = true;
    }
    pub fn current(&self) -> u32 {
        self.last.map_or(0, |slot| 1 << slot)
    }
    pub fn selected(&mut self, mask: u32) {
        self.last = Some(mask.trailing_zeros());
        self.used |= mask;
        self.initialized = true;
    }
    pub fn choose_chord(
        &mut self,
        mode: u8,
        pool: u32,
        fallback: bool,
        random: &mut Random,
    ) -> Result<u32, PlaybackError> {
        let empty = pool == 0;
        let pool = if empty { u32::MAX } else { pool };
        let mode = if fallback && mode >= 3 { 1 } else { mode };
        let first = pool.trailing_zeros();
        let successor = |last: u32| {
            let following = if last == 31 {
                0
            } else {
                pool & (u32::MAX << (last + 1))
            };
            if following == 0 {
                first
            } else {
                following.trailing_zeros()
            }
        };
        let random_slot = |mask: u32, random: &mut Random| -> Result<u32, PlaybackError> {
            let rank = random.next()? % mask.count_ones();
            Ok((0..32)
                .filter(|i| mask & (1 << i) != 0)
                .nth(rank as usize)
                .unwrap())
        };
        let choice = match mode {
            0 => self.last.map_or_else(
                || if fallback { successor(first) } else { first },
                successor,
            ),
            1 => random_slot(if empty { 0xffff } else { pool }, random)?,
            2 => match self.last {
                Some(last) => successor(last),
                None => random_slot(if empty { 0xffff } else { pool }, random)?,
            },
            3 => {
                let mask = pool
                    & !self
                        .last
                        .filter(|_| pool.count_ones() > 1)
                        .map_or(0, |last| 1 << last);
                random_slot(mask, random)?
            }
            4 => {
                let mut mask = pool & !self.used;
                if mask == 0 {
                    self.used = 0;
                    mask = pool;
                }
                random_slot(mask, random)?
            }
            other => {
                return Err(PlaybackError::Unsupported(format!(
                    "variation selection mode {other}"
                )));
            }
        };
        self.last = Some(choice);
        self.used |= 1 << choice;
        self.initialized = true;
        Ok(1 << choice)
    }
}

/// DirectMusic style chord gating: quality/degree, root relation, and chord size
/// are independent required categories in each authored variation choice.
pub(crate) fn eligible(choices: &[u32; 32], chord: &SubChord) -> (u32, bool) {
    let pattern = chord.chord_pattern;
    let quality = if pattern & 0x91 == 0x91 {
        0
    } else if pattern & 0x89 == 0x89 {
        7
    } else {
        14
    };
    let kind = 1
        << (24
            + match pattern.count_ones() {
                0..=3 => 0,
                4 => 1,
                _ => 2,
            });
    let scale = if chord.scale_pattern == 0 {
        0xab5
    } else {
        chord.scale_pattern & 0xfff
    };
    let root = u32::from(chord.chord_root) % 12;

    let mut accepted = 0;
    let mut enabled = 0;
    for (i, value) in choices.iter().enumerate() {
        if value & 0x0fff_ffff != 0 {
            enabled |= 1 << i;
        }
        let mut degree = 0;
        for pitch in 0..12 {
            if scale & (1 << pitch) == 0 {
                continue;
            }
            let relation = if root == pitch {
                1 << 21
            } else if scale & (1 << root) == 0 && root == (pitch + 11) % 12 {
                1 << 22
            } else if scale & (1 << root) == 0 && root == (pitch + 1) % 12 {
                1 << 23
            } else {
                0
            };
            if value & (1 << (quality + degree)) != 0 && value & relation != 0 && value & kind != 0
            {
                accepted |= 1 << i;
            }
            degree += 1;
        }
    }
    if accepted != 0 {
        (accepted, false)
    } else {
        (enabled, true)
    }
}
