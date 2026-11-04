use crate::{
    formats::{Curve, SubChord},
    performance::PlaybackError,
};

fn fixup_scale(mut scale: u32, root: u8) -> u32 {
    const FALLBACK: [u32; 12] = [
        0xab5ab5, 0x6ad6ad, 0x5ab5ab, 0xad5ad5, 0x6b56b5, 0x5ad5ad, 0x56b56b, 0xd5ad5a, 0xb56b56,
        0xd6ad6a, 0xb5ab5a, 0xad6ad6,
    ];
    scale = (scale & 0xfff) | (scale << 12);
    scale >>= 12 - (root % 12);
    scale = (scale & 0xfff) | (scale << 12);
    if (scale & 0xfff).count_ones() <= 4 {
        let mut best = FALLBACK[0];
        let mut score = 0;
        for candidate in FALLBACK {
            let found = (candidate & scale & 0xfff).count_ones();
            if found > score {
                best = candidate;
                score = found
            }
        }
        scale = best
    }
    scale |= (scale & 0xfff000) << 12;
    scale
}

/// Scalar conversion metadata consumed separately by original-style playback.
pub(crate) struct ConvertedNote {
    pub(crate) midi: u8,
    before_range: i32,
    midi_representation: bool,
    inversion_degree: Option<u8>,
}

impl ConvertedNote {
    fn new(before_range: i32, midi_representation: bool, degree: Option<i32>) -> Self {
        Self {
            midi: wrap_midi(before_range),
            before_range,
            midi_representation,
            inversion_degree: degree.map(inversion_degree),
        }
    }

    pub(crate) fn style_value(&self, mask: u32, lower: u8, upper: u8) -> Option<u8> {
        // Octave correction is scalar success. Style accepts corrected direct
        // MIDI input, but omits corrected MusicValue input before inversion.
        if !(0..=127).contains(&self.before_range) {
            return self.midi_representation.then_some(self.midi);
        }
        if self.midi == 0 || mask == 0 {
            return Some(self.midi);
        }
        let Some(degree) = self.inversion_degree else {
            return Some(self.midi);
        };
        // Reversed partial bounds leave the value unchanged.
        if lower > upper && !matches!(mask, 0x00ff_ffff | 0xffff_ffff) {
            return Some(self.midi);
        }
        let n = self.before_range;
        let d = i32::from(degree);
        let (start, end) = if self.midi < lower {
            (d, (d + i32::from(lower) - n).rem_euclid(24))
        } else if self.midi > upper {
            ((d + i32::from(upper) - n).rem_euclid(24), d)
        } else {
            return Some(self.midi);
        };
        let eligible = mask & 0xff00_0000 != 0
            || (0_i32..24).any(|bit| {
                mask & (1_u32 << bit) != 0
                    && (bit - start).rem_euclid(24) <= (end - start).rem_euclid(24)
            });
        if !eligible {
            return Some(self.midi);
        }
        let mut value = i16::from(self.midi);
        while value < i16::from(lower) {
            value += 12;
        }
        while value > i16::from(upper) {
            value -= 12;
        }
        // Preserve DirectMusic's intermediate byte wrap for narrow bounds.
        let value = value as u8;
        Some(if value > 127 {
            116 + (value - 116) % 12
        } else {
            value
        })
    }
}

fn inversion_degree(mut degree: i32) -> u8 {
    while degree < 0 {
        degree += 12;
    }
    while degree >= 24 {
        degree -= 12;
    }
    degree as u8
}

// Test helper exposing the scalar byte/None result independently of style use.
#[cfg(test)]
pub(crate) fn midi(
    chord: &SubChord,
    key: u8,
    mode: u8,
    value: u16,
) -> Result<Option<u8>, PlaybackError> {
    Ok(convert(chord, key, mode, value)?.map(|note| note.midi))
}

/// Reference chord/scale conversion. Fixed mode uses the MIDI value directly.
pub(crate) fn convert(
    chord: &SubChord,
    key: u8,
    mode: u8,
    mut value: u16,
) -> Result<Option<ConvertedNote>, PlaybackError> {
    if mode & 12 == 0 && mode & 3 != 3 {
        let root = if mode & 2 != 0 {
            chord.chord_root
        } else if mode & 1 != 0 {
            key
        } else {
            0
        };
        return Ok(Some(ConvertedNote::new(
            i32::from(value) + i32::from(root),
            true,
            (mode & 3 != 0).then_some(i32::from(value)),
        )));
    }
    let mut offset = 0_i32;
    while value >= 0xe000 {
        value = value.wrapping_add(0x1000);
        offset -= 12
    }
    let tmp = (value & 0x00f0) + 0x70;
    if tmp & 0x0f00 != 0 {
        value = (value & 0xff0f) | (tmp & 0xf0);
        offset -= 12
    }
    if mode & 3 == 3 && mode & 12 == 0 {
        let relative = i32::from(value) + offset - 12;
        return Ok(Some(ConvertedNote::new(
            relative + i32::from(chord.chord_root),
            false,
            Some(relative),
        )));
    }
    let mut root = if mode & 2 != 0 {
        i32::from(chord.chord_root)
    } else if mode & 1 != 0 {
        i32::from(key)
    } else {
        0
    };
    let scale = fixup_scale(
        if chord.scale_pattern == 0 {
            0xab5ab5
        } else {
            chord.scale_pattern
        },
        chord.scale_root,
    );
    let mut pattern = chord.chord_pattern.max(1);
    if mode & 3 == 1 && mode & 8 != 0 && u32::from((value & 0xf00) >> 8) < pattern.count_ones() {
        let mut nearest = (i32::MAX, 0);
        for bit in 0..24 {
            if pattern & (1 << bit) != 0 {
                for oct in -12..=12 {
                    let n = i32::from(chord.chord_root) + bit + oct * 12;
                    let candidate = ((n - i32::from(key)).abs(), -n);
                    if candidate < nearest {
                        nearest = candidate;
                    }
                }
            }
        }
        root = -nearest.1;
        let mut mapped = 0u32;
        for bit in 0..24 {
            if pattern & (1 << bit) != 0 {
                mapped |= 1 << (i32::from(chord.chord_root) + bit - root).rem_euclid(12);
            }
        }
        pattern = mapped;
    }
    let position = (value & 0xf00) >> 8;
    let scale_position = (value & 0x70) >> 4;
    let accidental = if value & 15 > 8 {
        i32::from(value & 15) - 16
    } else {
        i32::from(value & 15)
    };
    let root_octave = root.rem_euclid(12);
    let mut note = 0_i32;
    let note_offset;
    let mut bits;
    let mut index;
    if mode & 8 != 0 && scale_position == 0 && u32::from(position) < pattern.count_ones() {
        note_offset = root + accidental;
        bits = pattern;
        index = position;
    } else if mode & 8 != 0 && u32::from(position) < pattern.count_ones() {
        bits = pattern;
        index = position;
        while bits != 0 && bits & 1 == 0 {
            bits >>= 1;
            note += 1
        }
        while index > 0 {
            bits >>= 1;
            note += 1;
            if bits & 1 != 0 {
                index -= 1
            }
            if bits == 0 {
                note += i32::from(index);
                break;
            }
        }
        note += root_octave;
        note_offset = accidental + root - root_octave;
        bits = scale >> (note % 12);
        index = scale_position;
    } else if mode & 4 != 0 {
        note = root_octave;
        note_offset = accidental + root - root_octave;
        bits = scale >> root_octave;
        index = position * 2 + scale_position;
    } else {
        return Ok(None);
    }
    index += 1;
    while index > 0 {
        note += 1;
        if bits & 1 != 0 {
            index -= 1
        }
        if bits == 0 {
            note += i32::from(index);
            break;
        }
        bits >>= 1
    }
    let degree = note - 1 + note_offset + offset - root;
    note = note - 1 + note_offset + offset + i32::from((value >> 12) & 15) * 12
        - if mode & 2 != 0 { 12 } else { 0 };
    Ok(Some(ConvertedNote::new(note, false, Some(degree))))
}

fn wrap_midi(mut note: i32) -> u8 {
    if note < 0 {
        note = note.rem_euclid(12);
    } else if note > 127 {
        note = 116 + (note - 116) % 12;
    }
    note as u8
}

// Preserve the C source's M_PI approximation for differential curve fixtures.
#[allow(clippy::approx_constant)]
pub(crate) fn curve_value(curve: &Curve, phase: f32) -> Result<f32, PlaybackError> {
    let phase = match curve.curve_shape {
        0 => phase,
        1 => 1.,
        // The pinned C uses powf(phase, 4), not repeated multiplication.
        // powi produces different rounding even for this integral exponent.
        2 => phase.powf(4.),
        3 => phase.sqrt(),
        4 => (((phase - 0.5) * 3.14159_f32).sin() + 1.) * 0.5,
        _ => {
            return Err(PlaybackError::Unsupported(format!(
                "curve shape {}",
                curve.curve_shape
            )));
        }
    };
    Ok((1. - phase) * f32::from(curve.start_value) + phase * f32::from(curve.end_value))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_and_chord_root_notes() {
        let c = SubChord {
            chord_pattern: 0x91,
            scale_pattern: 0xab5ab5,
            inversion_points: 0,
            levels: 1,
            chord_root: 0,
            scale_root: 0,
        };
        assert_eq!(midi(&c, 0, 0, 60).unwrap(), Some(60));
        assert_eq!(midi(&c, 0, 10, 0x6000).unwrap(), Some(60));
        assert_eq!(midi(&c, 0, 10, 0x6100).unwrap(), Some(64));
        assert_eq!(midi(&c, 0, 10, 0x6200).unwrap(), Some(67));
        assert_eq!(midi(&c, 5, 5, 0x5000).unwrap(), Some(65));
    }
    #[test]
    fn exponential_curve_matches_pinned_c_powf_rounding() {
        // Values taken from the reference C build:
        // tick 31431, CC11 on channels 5/6, normalized value 0.45689845085144043.
        // Only these scalar interpolation parameters are used.
        let curve = Curve {
            grid_start: 0,
            variation: 1,
            duration: 6413,
            reset_duration: 0,
            time_offset: 0,
            start_value: 58,
            end_value: 98,
            reset_value: 0,
            event_type: 4,
            curve_shape: 2,
            cc_data: 11,
            flags: 0,
        };
        let phase = 1025_f32 / 6413_f32;
        assert_eq!(
            (curve_value(&curve, phase).unwrap() / 127.).to_bits(),
            0x3ee9ee98
        );
    }
}
