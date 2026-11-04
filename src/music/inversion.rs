//! Shared inversion groups whose member order is independent of host windows.
//!
//! A group used by one part reference per phrase keeps the same normalized
//! sequence under every contiguous nominal-grid partition. Cross-part groups
//! would need a separate preparation clock and remain on the regular path.
use crate::{
    formats::{Part, SubChord},
    loader::{PreparedEventKind, PreparedSegment},
    music::{
        clock::{measure_length, note_offset},
        notes::convert,
    },
    performance::PlaybackError,
};

#[derive(Clone, Copy, Default)]
struct Group {
    remaining: usize,
    shift: i16,
}

pub(crate) struct SharedInversion {
    enabled: [bool; 256],
    groups: [Group; 256],
    order: Vec<usize>,
    values: Vec<Option<u8>>,
}

impl SharedInversion {
    pub(crate) fn new() -> Self {
        Self {
            enabled: [false; 256],
            groups: [Group::default(); 256],
            order: Vec::new(),
            values: Vec::new(),
        }
    }

    /// Control-thread reservation, before playback can enter the audio callback.
    pub(crate) fn reserve(&mut self, count: usize) {
        if self.order.capacity() < count {
            self.order.reserve(count - self.order.len());
        }
        if self.values.capacity() < count {
            self.values.reserve(count - self.values.len());
        }
    }

    pub(crate) fn disable(&mut self) {
        self.enabled.fill(false);
        self.groups.fill(Group::default());
    }

    /// Explicit host windows have an independent whole-lifetime preflight.
    pub(crate) fn start_host(&mut self) {
        self.disable();
        self.enabled.fill(true);
        self.enabled[0] = false;
    }

    /// Eligibility covers every reachable pattern for this whole play lifetime.
    /// Never enter a previously unsupported group halfway through its history.
    pub(crate) fn start(&mut self, segment: &PreparedSegment) {
        self.disable();
        let header = segment.file.header;
        if header.play_start != 0
            || header.loop_start != 0
            || (header.loop_end != 0 && header.loop_end != header.length)
        {
            return;
        }
        let mut style = None;
        let mut chord = None;
        for event in &segment.events {
            match &event.kind {
                PreparedEventKind::Style(next) => {
                    if event.time > 0 || style.is_some() {
                        return;
                    }
                    style = Some(next);
                }
                PreparedEventKind::Chord(next) => {
                    if event.time > 0 || chord.is_some() {
                        return;
                    }
                    chord = Some(next.as_ref());
                }
                PreparedEventKind::Command(_) if event.time > 0 => return,
                _ => {}
            }
        }
        let (Some(style), Some(chord)) = (style, chord) else {
            return;
        };
        // Shared groups are supported only for a 4/4 meter with four grids per
        // beat; partition-order invariance alone does not cover other meters.
        let supported_signature = crate::formats::TimeSignature {
            beats_per_measure: 4,
            beat: 4,
            grids_per_beat: 4,
        };
        if style.file.time_signature != supported_signature
            || style
                .file
                .patterns
                .iter()
                .any(|p| p.time_signature != supported_signature)
        {
            return;
        }
        let mut allowed = [true; 256];
        let mut present = [false; 256];
        let mut low = [128_i16; 256];
        let mut high = [-1_i16; 256];
        let mut shift_low = [128_i16; 256];
        let mut shift_high = [-128_i16; 256];
        for pattern in &style.file.patterns {
            let span =
                measure_length(style.file.time_signature) * u64::from(pattern.length_measures);
            let mut owners = [0_u32; 256];
            for reference in &pattern.parts {
                let Some(part) = style
                    .file
                    .parts
                    .iter()
                    .find(|p| p.part_id == reference.part_id)
                else {
                    return;
                };
                let mut seen = [false; 256];
                let mut members = [0_usize; 256];
                for note in &part.notes {
                    members[usize::from(note.inversion_id)] += 1;
                }
                let subchord = chord
                    .subchords
                    .iter()
                    .find(|c| {
                        reference.subchord_level < 32
                            && c.levels & (1 << reference.subchord_level) != 0
                    })
                    .or_else(|| chord.subchords.first());
                for note in &part.notes {
                    let id = usize::from(note.inversion_id);
                    if id == 0 {
                        continue;
                    }
                    present[id] = true;
                    seen[id] = true;
                    let mode = if note.play_mode_flags == 16 {
                        part.play_mode_flags
                    } else {
                        note.play_mode_flags
                    };
                    // A zero-duration member still owns shared inversion state;
                    // the final note tool suppresses its on/off after preparation.
                    if mode != 14
                        || note.time_range != 0
                        || note.duration_range != 0
                        || note.velocity_range != 0
                        || part.invert_lower > part.invert_upper
                        || part.invert_upper > 127
                        || part.time_signature != style.file.time_signature
                    {
                        allowed[id] = false;
                        continue;
                    }
                    let Ok(nominal) = note_offset(note.grid_start, 0, part.time_signature) else {
                        allowed[id] = false;
                        continue;
                    };
                    let actual = nominal + i64::from(note.time_offset);
                    // Only interior offsets are supported. Source-start clamping,
                    // offsets crossing cancellation boundaries, and notes outside
                    // their authored pattern use the regular path.
                    let last_span = if span == 0 {
                        0
                    } else {
                        u64::from(header.length) % span
                    };
                    if span == 0
                        || nominal as u64 >= span
                        || actual < 0
                        || actual as u64 >= span
                        || (note.time_offset != 0 && style.file.patterns.len() != 1)
                        || (last_span != 0
                            && ((nominal as u64) < last_span) != ((actual as u64) < last_span))
                    {
                        allowed[id] = false;
                        continue;
                    }
                    let Some(subchord) = subchord else {
                        allowed[id] = false;
                        continue;
                    };
                    if !matches!(subchord.inversion_points, 0x00ff_ffff | 0xffff_ffff) {
                        allowed[id] = false;
                        continue;
                    }
                    let Ok(Some(converted)) = convert(subchord, chord.key, mode, note.music_value)
                    else {
                        allowed[id] = false;
                        continue;
                    };
                    // Corrected conversions, MIDI zero and wrapped group output stay
                    // outside shared groups: their counter-consumption stage is not
                    // known to match the independent-ID behavior.
                    if converted.midi == 0
                        || converted.style_value(0, 0, 127) != Some(converted.midi)
                    {
                        allowed[id] = false;
                        continue;
                    }
                    let Some(anchor) = converted.style_value(
                        subchord.inversion_points,
                        part.invert_lower,
                        part.invert_upper,
                    ) else {
                        allowed[id] = false;
                        continue;
                    };
                    let base = i16::from(converted.midi);
                    let shift = i16::from(anchor) - base;
                    low[id] = low[id].min(base);
                    high[id] = high[id].max(base);
                    shift_low[id] = shift_low[id].min(shift);
                    shift_high[id] = shift_high[id].max(shift);
                }
                for id in 1..256 {
                    owners[id] += u32::from(seen[id]);
                    // A singleton has no carried count to reset on a pattern
                    // switch. Multi-member pattern-switch history is unsupported.
                    if owners[id] > 1 || (style.file.patterns.len() != 1 && members[id] > 1) {
                        allowed[id] = false;
                    }
                }
            }
        }
        for id in 1..256 {
            self.enabled[id] = present[id]
                && allowed[id]
                && low[id] + shift_low[id] > 0
                && high[id] + shift_high[id] <= 127;
        }
    }

    /// Pitch preparation has no RNG or dispatch side effects. The regular
    /// traversal still performs attribute draws and determines enqueue order.
    pub(crate) fn prepare(
        &mut self,
        window: (u64, u64, u64, u8),
        subchord: &SubChord,
        part: &Part,
        variation: u32,
    ) -> Result<(), PlaybackError> {
        let (phrase, begin, end, key) = window;
        self.prepare_resolved((phrase, begin, end), part, variation, |_| (subchord, key))
    }

    /// Resolve chord context at each authored nominal onset without splitting
    /// the caller's part-major shared-state consumption window.
    pub(crate) fn prepare_resolved<'a>(
        &mut self,
        window: (u64, u64, u64),
        part: &Part,
        variation: u32,
        mut chord_at: impl FnMut(u64) -> (&'a SubChord, u8),
    ) -> Result<(), PlaybackError> {
        let (phrase, begin, end) = window;
        self.values.clear();
        self.order.clear();
        if !part
            .notes
            .iter()
            .any(|note| self.enabled[usize::from(note.inversion_id)])
        {
            return Ok(());
        }
        if part.notes.len() > self.values.capacity() || part.notes.len() > self.order.capacity() {
            return Err(PlaybackError::CapacityExceeded("shared inversion notes"));
        }
        self.values.resize(part.notes.len(), None);
        self.order.extend(0..part.notes.len());
        self.order.sort_unstable_by_key(|&index| {
            let n = &part.notes[index];
            (n.grid_start, n.time_offset, std::cmp::Reverse(index))
        });
        let mut remaining = [0_usize; 256];
        for note in &part.notes {
            remaining[usize::from(note.inversion_id)] += 1;
        }
        for &index in &self.order {
            let note = &part.notes[index];
            let id = usize::from(note.inversion_id);
            let members = remaining[id];
            remaining[id] -= 1;
            if !self.enabled[id] || note.variation & variation == 0 {
                continue;
            }
            let nominal =
                phrase.saturating_add_signed(note_offset(note.grid_start, 0, part.time_signature)?);
            if (begin != phrase && nominal < begin) || nominal >= end {
                continue;
            }
            let (subchord, key) = chord_at(nominal);
            let converted = convert(subchord, key, 14, note.music_value)?;
            let Some(converted) = converted else {
                self.enabled[id] = false;
                continue;
            };
            let group = &mut self.groups[id];
            if group.remaining == 0 {
                let Some(anchor) = converted.style_value(
                    subchord.inversion_points,
                    part.invert_lower,
                    part.invert_upper,
                ) else {
                    self.enabled[id] = false;
                    continue;
                };
                group.remaining = members;
                group.shift = i16::from(anchor) - i16::from(converted.midi);
            }
            let value = i16::from(converted.midi) + group.shift;
            if !(1..=127).contains(&value) {
                self.enabled[id] = false;
                continue;
            }
            self.values[index] = Some(value as u8);
            group.remaining -= 1;
        }
        Ok(())
    }

    pub(crate) fn value(&self, index: usize) -> Option<u8> {
        self.values.get(index).copied().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::{Note, TimeSignature};

    fn part(tail_selected: bool) -> Part {
        Part {
            time_signature: TimeSignature {
                beats_per_measure: 4,
                beat: 4,
                grids_per_beat: 4,
            },
            invert_lower: 48,
            invert_upper: 60,
            notes: [
                (2, 0x8000, 1),
                (4, 0x8100, 1),
                (8, 0x8200, if tail_selected { 1 } else { 2 }),
            ]
            .into_iter()
            .map(|(grid_start, music_value, variation)| Note {
                grid_start,
                music_value,
                variation,
                duration: 96,
                time_offset: 0,
                velocity: 100,
                time_range: 0,
                duration_range: 0,
                velocity_range: 0,
                inversion_id: 1,
                play_mode_flags: 14,
            })
            .collect(),
            ..Part::default()
        }
    }

    fn chord() -> SubChord {
        SubChord {
            chord_pattern: 0x91,
            scale_pattern: 0xab5,
            inversion_points: 0xffffff,
            levels: 1,
            chord_root: 0,
            scale_root: 0,
        }
    }

    fn generate(part: &Part, cuts: &[u64]) -> Vec<Vec<(usize, u8)>> {
        let mut groups = SharedInversion::new();
        groups.reserve(part.notes.len());
        groups.enabled[1] = true;
        let mut phrases = Vec::new();
        for phrase in [0, 3072, 6144, 9216] {
            let mut notes = Vec::new();
            for pair in cuts.windows(2) {
                groups
                    .prepare(
                        (phrase, phrase + pair[0], phrase + pair[1], 0),
                        &chord(),
                        part,
                        1,
                    )
                    .unwrap();
                for index in 0..part.notes.len() {
                    if let Some(value) = groups.value(index) {
                        notes.push((index, value));
                    }
                }
            }
            notes.sort();
            phrases.push(notes);
        }
        phrases
    }

    #[test]
    fn partitions_preserve_excluded_tail_carry() {
        let part = part(false);
        let whole = generate(&part, &[0, 3072]);
        assert_eq!(
            whole,
            vec![
                vec![(0, 60), (1, 64)],
                vec![(0, 60), (1, 52)],
                vec![(0, 48), (1, 52)],
                vec![(0, 48), (1, 52)]
            ]
        );
        assert_eq!(
            whole,
            generate(&part, &[0, 25, 384, 385, 768, 769, 1536, 2304, 3072])
        );
    }

    #[test]
    fn clipped_tail_counts_without_consuming_before_loop() {
        let mut part = part(true);
        part.notes[2].grid_start = 18;
        let result = generate(&part, &[0, 3072]);
        assert_eq!(result[0], vec![(0, 60), (1, 64)]);
        assert_eq!(result[1], vec![(0, 60), (1, 52)]);
        assert_eq!(result, generate(&part, &[0, 400, 800, 1568, 2336, 3072]));
    }

    fn segment_with(part: Part, patterns: usize, subchord: SubChord) -> PreparedSegment {
        use crate::formats::{Chord, PartReference, Pattern, SegmentFile, StyleFile};
        use crate::loader::{PreparedEvent, PreparedStyle};
        use std::sync::Arc;
        let signature = part.time_signature;
        let reference = PartReference {
            part_id: part.part_id,
            ..PartReference::default()
        };
        PreparedSegment {
            file: SegmentFile {
                header: crate::formats::SegmentHeader {
                    length: 12288,
                    ..Default::default()
                },
                ..SegmentFile::default()
            },
            diagnostics: Vec::new(),
            duration: std::time::Duration::ZERO,
            events: vec![
                PreparedEvent {
                    time: 0,
                    kind: PreparedEventKind::Style(Arc::new(PreparedStyle {
                        file: StyleFile {
                            time_signature: signature,
                            parts: vec![part],
                            patterns: vec![
                                Pattern {
                                    parts: vec![reference],
                                    length_measures: 1,
                                    time_signature: signature,
                                    ..Pattern::default()
                                };
                                patterns
                            ],
                            ..StyleFile::default()
                        },
                        bands: Vec::new(),
                    })),
                },
                PreparedEvent {
                    time: 0,
                    kind: PreparedEventKind::Chord(Arc::new(Chord {
                        key: 0,
                        name: String::new(),
                        time: 0,
                        measure: 0,
                        beat: 0,
                        silent: false,
                        subchords: vec![subchord],
                    })),
                },
            ],
        }
    }

    #[test]
    fn lifetime_guard_includes_excluded_variations_and_resets_old_carry() {
        let valid = part(false);
        let mut state = SharedInversion::new();
        state.reserve(valid.notes.len());
        state.start(&segment_with(valid.clone(), 1, chord()));
        assert!(state.enabled[1]);
        state.prepare((0, 0, 3072, 0), &chord(), &valid, 1).unwrap();
        assert_eq!(state.groups[1].remaining, 1);
        for mutation in 0..8 {
            let mut invalid = valid.clone();
            let mut subchord = chord();
            match mutation {
                0 => invalid.notes[2].play_mode_flags = 4,
                1 => invalid.notes[2].time_range = 1,
                2 => invalid.notes[2].duration_range = 1,
                3 => invalid.notes[2].velocity_range = 1,
                4 => invalid.notes[2].music_value = 0x1000,
                5 => invalid.notes[2].music_value = 0xb400,
                6 => subchord.inversion_points = 1,
                7 => invalid.invert_lower = 61,
                _ => unreachable!(),
            }
            state.start(&segment_with(invalid, 1, subchord));
            assert!(!state.enabled[1], "mutation {mutation}");
            assert_eq!(state.groups[1].remaining, 0);
        }
    }

    #[test]
    fn pattern_and_chord_changes_disable_carried_groups_but_not_stateless_singletons() {
        let mut state = SharedInversion::new();
        state.start(&segment_with(part(true), 2, chord()));
        assert!(!state.enabled[1]);
        let mut singleton = part(true);
        singleton.notes.truncate(1);
        singleton.play_mode_flags = 14;
        singleton.notes[0].play_mode_flags = 16;
        state.start(&segment_with(singleton, 2, chord()));
        assert!(state.enabled[1]);
        let mut changing = segment_with(part(true), 1, chord());
        let mut later = changing.events[1].clone();
        later.time = 768;
        changing.events.push(later);
        state.start(&changing);
        assert!(!state.enabled[1]);
    }

    #[test]
    fn offset_clamping_and_end_crossing_exclude_the_whole_lifetime() {
        for (grid, offset, length) in [
            (0, -1, 12288),
            (15, 192, 12288),
            (5, 96, 1000),
            (6, -192, 1000),
            (16, 0, 12288),
        ] {
            let mut p = part(true);
            p.notes[0].grid_start = grid;
            p.notes[0].time_offset = offset;
            let mut segment = segment_with(p, 1, chord());
            segment.file.header.length = length;
            let mut state = SharedInversion::new();
            state.start(&segment);
            assert!(
                !state.enabled[1],
                "grid{grid} offset{offset} length{length}"
            );
        }
        let mut p = part(true);
        p.notes[0].time_offset = -96;
        let mut state = SharedInversion::new();
        state.start(&segment_with(p, 1, chord()));
        assert!(state.enabled[1]);
    }

    #[test]
    fn only_supported_meter_enters_shared_group_state() {
        let mut state = SharedInversion::new();
        for (beats, beat, grids) in [(3, 4, 4), (6, 8, 4), (4, 4, 8)] {
            let mut p = part(true);
            p.time_signature = TimeSignature {
                beats_per_measure: beats,
                beat,
                grids_per_beat: grids,
            };
            state.start(&segment_with(p, 1, chord()));
            assert!(!state.enabled[1], "{beats}/{beat}, grids{grids}");
        }
        let mut segment = segment_with(part(true), 1, chord());
        let PreparedEventKind::Style(style) = &mut segment.events[0].kind else {
            unreachable!()
        };
        std::sync::Arc::get_mut(style).unwrap().file.patterns[0]
            .time_signature
            .beats_per_measure = 3;
        state.start(&segment);
        assert!(!state.enabled[1]);
        state.start(&segment_with(part(true), 1, chord()));
        assert!(state.enabled[1]);
    }
}
