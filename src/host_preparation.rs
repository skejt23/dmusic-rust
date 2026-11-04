//! Bounded, caller-driven musical preparation. No wall clock or device policy.
use super::*;

/// Ownership of musical generation deadlines; independent of audio buffer size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreparationMode {
    /// Existing phrase generation during musical dispatch (the default).
    #[default]
    Eager,
    /// Explicit half-open deadlines supplied through `Performance::prepare_until`.
    /// Caller subdivision can change cross-part inversion; no worker is created.
    HostDriven,
}
/// Committed generation state, separate from the audible playback clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparationProgress {
    /// Incremented by each accepted play; natural loops keep it.
    pub epoch: u64,
    /// Absolute, exclusive endpoint; it never exceeds the finite source end.
    pub committed_until: Ticks,
    /// Every source traversal is committed; render may continue release tails.
    pub complete: bool,
}

#[derive(Clone, Copy)]
struct Phrase {
    start: u64,
    end: u64,
    pattern: usize,
    command: u8,
}

pub(super) struct HostPreparation {
    epoch: u64,
    segment: Segment,
    style: Arc<PreparedStyle>,
    chords: Vec<(u64, Arc<Chord>)>,
    map: Clock,
    origin: u64,
    cursor: u64,
    requested: u64,
    length: u64,
    total: u64,
    phrases: Vec<Phrase>,
    phrase_index: usize,
    groups: SharedInversion,
    sequence: u32,
}
fn unsupported() -> PlaybackError {
    PlaybackError::Unsupported(
        "host preparation requires a constant style and tempo (or root-only chord changes), \
         4/4 or 6/8 meter with 4 grids per beat, unique requested patterns, a single \
         variation (variation 1), play mode 14 and full-mask notes"
            .into(),
    )
}
impl HostPreparation {
    /// Run the host preflight to decide whether eager playback of a segment with
    /// root-only chord changes can use shared inversion. Eager playback keeps its
    /// own chord-window partition. The temporary plan is created and dropped on
    /// the control thread; it supplies eligibility, never deadlines, RNG draws or
    /// dispatch events.
    pub(super) fn supports_shared_inversion(
        segment: &Segment,
        clock: &Clock,
        max_channels: u32,
        limit: usize,
    ) -> bool {
        if !segment
            .0
            .events
            .iter()
            .any(|e| e.time > 0 && matches!(e.kind, PreparedEventKind::Chord(_)))
        {
            return false;
        }
        let Ok(plan) = Self::new(segment.clone(), clock, 0, 0, max_channels, limit) else {
            return false;
        };
        let [phrase] = plan.phrases.as_slice() else {
            return false;
        };
        // Eager Fill does not establish groove: it can inherit a previous
        // segment's value after displacing the default Normal command. Cache
        // only sources whose first scheduled command establishes the preflight's
        // groove 1 independently of prior playback or dispatch timing.
        if phrase.command != 0 {
            return false;
        }
        let pattern = &plan.style.file.patterns[phrase.pattern];
        // One scheduled pattern is required; an unused pattern of another class
        // does not create another phrase. Match Eager's primary pool as well:
        // its bit-mask class test can admit patterns that the exact-class host
        // preflight did not count. Never borrow eligibility from another choice.
        let mask = u16::from(phrase.command);
        let mut eligible = plan
            .style
            .file
            .patterns
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                (p.embellishment == mask || p.embellishment & mask != 0)
                    && p.groove_bottom <= 1
                    && p.groove_top >= 1
            });
        let unique_selected = eligible
            .next()
            .is_some_and(|(index, _)| index == phrase.pattern)
            && eligible.next().is_none();
        plan.chords.len() > 1
            && unique_selected
            && phrase.start == 0
            && phrase.end == plan.length
            && plan.length
                == measure_length(plan.style.file.time_signature)
                    * u64::from(pattern.length_measures)
    }

    /// All rejection and allocations occur on the controlling thread, before
    /// replacing the current preparation or changing queues/random/backend/clock.
    pub(super) fn new(
        segment: Segment,
        clock: &Clock,
        origin: u64,
        epoch: u64,
        max_channels: u32,
        limit: usize,
    ) -> Result<Self, PlaybackError> {
        let h = segment.0.file.header;
        let traversals = u64::from(h.repeats) + 1;
        if segment.0.events.len() > limit || traversals > limit as u64 {
            return Err(PlaybackError::CapacityExceeded("host lifetime work"));
        }
        if h.play_start != 0
            || h.loop_start != 0
            || (h.loop_end != 0 && h.loop_end != h.length)
            || h.length == 0
            || h.repeats == u32::MAX
        {
            return Err(unsupported());
        }
        let total = u64::from(h.length)
            .checked_mul(traversals)
            .and_then(|n| origin.checked_add(n))
            .ok_or(PlaybackError::TimeOverflow)?;
        if total > (1_u64 << 53) {
            return Err(PlaybackError::TimeOverflow);
        }
        let mut style = None;
        let mut chord = None;
        let mut later_chords = Vec::new();
        let mut tempo = None;
        for e in &segment.0.events {
            match &e.kind {
                PreparedEventKind::Style(s) if (-1..=0).contains(&e.time) && style.is_none() => {
                    style = Some(s.clone())
                }
                PreparedEventKind::Chord(c) if (-1..=0).contains(&e.time) && chord.is_none() => {
                    chord = Some(c.clone())
                }
                PreparedEventKind::Chord(c)
                    if e.time > 0 && (e.time as u64) < u64::from(h.length) =>
                {
                    later_chords.push((e.time as u64, c.clone()));
                }
                PreparedEventKind::Tempo(t) if (-1..=0).contains(&e.time) && tempo.is_none() => {
                    tempo = Some(*t)
                }
                PreparedEventKind::Band(_) if (-1..=0).contains(&e.time) => {}
                PreparedEventKind::Command(c)
                    if e.time >= 0
                        && (e.time as u64) < u64::from(h.length)
                        && c.command <= 1
                        && c.repeat_mode == 0
                        && c.groove_range == 0
                        && c.groove_level == 1 => {}
                _ => return Err(unsupported()),
            }
        }
        let (Some(style), Some(chord), Some(tempo)) = (style, chord, tempo) else {
            return Err(unsupported());
        };
        let sig = style.file.time_signature;
        // Only these meters are supported.
        if !matches!(
            (sig.beats_per_measure, sig.beat, sig.grids_per_beat),
            (4, 4, 4) | (6, 8, 4)
        ) || chord.subchords.len() != 1
        {
            return Err(unsupported());
        }
        validate_signature(sig)?;
        let measure = measure_length(sig);
        let mut chords = vec![(0, chord)];
        chords.extend(later_chords);
        chords.sort_unstable_by_key(|(at, _)| *at);
        if chords.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(unsupported());
        }
        if chords.len() > 1 {
            // Supported: canonical root-only changes inside one nonlooping 4/4
            // phrase. Other shared-state dimensions keep their guards.
            let initial = &chords[0].1;
            let first = &initial.subchords[0];
            let beat = measure / u64::from(sig.beats_per_measure);
            if (sig.beats_per_measure, sig.beat, sig.grids_per_beat) != (4, 4, 4)
                || h.repeats != 0
                || chords.iter().any(|(at, c)| {
                    c.subchords.len() != 1
                        || c.silent
                        || c.key != initial.key
                        || c.time != *at as i32
                        || u64::from(c.measure) != *at / measure
                        || u64::from(c.beat) != (*at % measure) / beat
                        || *at % beat != 0
                        || c.subchords.first().is_some_and(|sub| {
                            sub.chord_root > 11
                                || sub.chord_pattern != first.chord_pattern
                                || sub.scale_pattern != first.scale_pattern
                                || sub.scale_root != first.scale_root
                                || sub.inversion_points != first.inversion_points
                                || sub.levels != first.levels
                        })
                })
            {
                return Err(unsupported());
            }
        }
        let mut low = [128_i16; 256];
        let mut high = [-1_i16; 256];
        let mut shift_low = [128_i16; 256];
        let mut shift_high = [-128_i16; 256];
        if style.file.patterns.len() > limit {
            return Err(PlaybackError::CapacityExceeded("host patterns"));
        }
        let mut max_notes = 0;
        let mut audited_notes = 0_usize;
        let mut maximum_pattern_work = 0_usize;
        let mut minimum_span = u64::MAX;
        for pattern in &style.file.patterns {
            if pattern.time_signature != sig || pattern.length_measures == 0 {
                return Err(unsupported());
            }
            let span = u64::from(pattern.length_measures) * measure;
            minimum_span = minimum_span.min(span);
            let mut pattern_work = pattern.parts.len();
            if pattern_work > limit {
                return Err(PlaybackError::CapacityExceeded("host part plans"));
            }
            for r in &pattern.parts {
                audited_notes = audited_notes
                    .checked_add(style.file.parts.len())
                    .ok_or(PlaybackError::TimeOverflow)?;
                pattern_work = pattern_work
                    .checked_add(style.file.parts.len())
                    .ok_or(PlaybackError::TimeOverflow)?;
                if audited_notes > limit {
                    return Err(PlaybackError::CapacityExceeded("host part lookup"));
                }
                let part = style
                    .file
                    .parts
                    .iter()
                    .find(|p| p.part_id == r.part_id)
                    .ok_or_else(unsupported)?;
                audited_notes = audited_notes
                    .checked_add(part.notes.len())
                    .ok_or(PlaybackError::TimeOverflow)?;
                pattern_work = pattern_work
                    .checked_add(part.notes.len())
                    .ok_or(PlaybackError::TimeOverflow)?;
                if audited_notes > limit {
                    return Err(PlaybackError::CapacityExceeded("host note preflight"));
                }
                if part.time_signature != sig
                    || part.length_measures != pattern.length_measures
                    || !part.curves.is_empty()
                    || r.random_variation != 0
                    || u32::from(r.logical_part_id) >= max_channels
                    || part.invert_lower > part.invert_upper
                    || part.invert_upper > 127
                {
                    return Err(unsupported());
                }
                // Keep the one-context budget; also bound the whole-lifetime
                // checks and both note-context lookups.
                let extra = part
                    .notes
                    .len()
                    .checked_mul(chords.len() - 1)
                    .ok_or(PlaybackError::TimeOverflow)?;
                audited_notes = audited_notes
                    .checked_add(extra)
                    .ok_or(PlaybackError::TimeOverflow)?;
                pattern_work = pattern_work
                    .checked_add(extra.checked_mul(2).ok_or(PlaybackError::TimeOverflow)?)
                    .ok_or(PlaybackError::TimeOverflow)?;
                if audited_notes > limit {
                    return Err(PlaybackError::CapacityExceeded("host chord preflight"));
                }
                for (_, chord) in &chords {
                    let sub = chord
                        .subchords
                        .iter()
                        .find(|c| r.subchord_level < 32 && c.levels & (1 << r.subchord_level) != 0)
                        .unwrap_or(&chord.subchords[0]);
                    if !matches!(sub.inversion_points, 0x00ff_ffff | 0xffff_ffff)
                        || crate::music::variation::eligible(&part.variation_choices, sub)
                            != (1, false)
                    {
                        return Err(unsupported());
                    }
                    max_notes = max_notes.max(part.notes.len());
                    for n in &part.notes {
                        let flags = if n.play_mode_flags == 16 {
                            part.play_mode_flags
                        } else {
                            n.play_mode_flags
                        };
                        if flags != 14
                            || n.time_offset != 0
                            || n.time_range != 0
                            || n.duration_range != 0
                            || n.velocity_range != 0
                            || n.variation != 1
                            || note_offset(n.grid_start, 0, part.time_signature)? as u64 >= span
                        {
                            return Err(unsupported());
                        }
                        let v = convert(sub, chord.key, flags, n.music_value)?
                            .ok_or_else(unsupported)?;
                        let anchor = v
                            .style_value(sub.inversion_points, part.invert_lower, part.invert_upper)
                            .ok_or_else(unsupported)?;
                        if v.midi == 0 || anchor == 0 {
                            return Err(unsupported());
                        }
                        let id = usize::from(n.inversion_id);
                        let base = i16::from(v.midi);
                        let shift = i16::from(anchor) - base;
                        low[id] = low[id].min(base);
                        high[id] = high[id].max(base);
                        shift_low[id] = shift_low[id].min(shift);
                        shift_high[id] = shift_high[id].max(shift);
                    }
                }
            }
            maximum_pattern_work = maximum_pattern_work.max(pattern_work);
        }
        if (1..256).any(|id| {
            high[id] >= 0 && (low[id] + shift_low[id] <= 0 || high[id] + shift_high[id] > 127)
        }) {
            return Err(unsupported());
        }
        let length = u64::from(h.length);
        if minimum_span == u64::MAX {
            return Err(unsupported());
        }
        // Bound the lifetime and maximum work of one preparation request
        // before expanding plans. Shorter caller deadlines may add windows
        // across calls; each call stays bounded. Clipped tails count here.
        let commands = segment
            .0
            .events
            .iter()
            .filter(|e| matches!(e.kind, PreparedEventKind::Command(_)))
            .count() as u64;
        let phrases_bound = length
            .div_ceil(minimum_span)
            .checked_add(commands)
            .ok_or(PlaybackError::TimeOverflow)?;
        let windows_bound = length
            .div_ceil(768)
            .checked_add(phrases_bound)
            .ok_or(PlaybackError::TimeOverflow)?;
        let work = windows_bound
            .checked_mul(traversals)
            .and_then(|n| n.checked_mul(maximum_pattern_work as u64 + 1))
            .and_then(|n| n.checked_add(phrases_bound.checked_mul(traversals)?))
            .ok_or(PlaybackError::TimeOverflow)?;
        let controls = (segment.0.events.len() as u64)
            .checked_add(phrases_bound)
            .and_then(|n| n.checked_add(2))
            .and_then(|n| n.checked_mul(traversals))
            .ok_or(PlaybackError::TimeOverflow)?;
        if work > limit as u64 || controls > limit as u64 {
            return Err(PlaybackError::CapacityExceeded("host lifetime work"));
        }
        let mut commands: Vec<_> = segment
            .0
            .events
            .iter()
            .filter_map(|e| match &e.kind {
                PreparedEventKind::Command(c) => Some((e.time as u64, c.command)),
                _ => None,
            })
            .collect();
        commands.sort_unstable_by_key(|c| c.0);
        if commands.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(unsupported());
        }
        let mut pools = [None; 5];
        let mut counts = [0_usize; 5];
        for (i, pattern) in style.file.patterns.iter().enumerate() {
            if pattern.groove_bottom > 1 || pattern.groove_top < 1 {
                continue;
            }
            let class = match pattern.embellishment {
                0 => 0,
                1 => 1,
                4 => 2,
                2 => 3,
                8 => 4,
                _ => continue,
            };
            counts[class] += 1;
            pools[class] = Some(i);
        }
        let mut phrases = Vec::new();
        let mut at = 0;
        let mut next_command = 0;
        while at < length {
            let mut command = 0;
            if commands.get(next_command).is_some_and(|c| c.0 == at) {
                command = commands[next_command].1;
                next_command += 1;
            }
            if counts[usize::from(command)] != 1 {
                return Err(unsupported());
            }
            let index = pools[usize::from(command)].ok_or_else(unsupported)?;
            let pattern = &style.file.patterns[index];
            let authored_end = commands.get(next_command).map_or(length, |c| c.0);
            let end = (at + u64::from(pattern.length_measures) * measure)
                .min(authored_end)
                .min(length);
            if end <= at {
                return Err(unsupported());
            }
            if phrases.len() == limit {
                return Err(PlaybackError::CapacityExceeded("host phrase plans"));
            }
            phrases.push(Phrase {
                start: at,
                end,
                pattern: index,
                command,
            });
            at = end;
        }
        if chords.len() > 1 && phrases.len() != 1 {
            return Err(unsupported());
        }
        let max_duration = style
            .file
            .parts
            .iter()
            .flat_map(|p| &p.notes)
            .map(|n| u64::from(n.duration))
            .max()
            .unwrap_or(0);
        total
            .checked_add(max_duration)
            .ok_or(PlaybackError::TimeOverflow)?;
        let mut map = clock.clone();
        map.anchor_now(origin);
        map.set_rate(origin, tempo, sig)?;
        let mut groups = SharedInversion::new();
        groups.reserve(max_notes);
        groups.start_host();
        Ok(Self {
            epoch,
            segment,
            style,
            chords,
            map,
            origin,
            cursor: origin,
            requested: origin,
            length,
            total,
            phrases,
            phrase_index: 0,
            groups,
            sequence: 0,
        })
    }
    pub(super) fn progress(&self) -> PreparationProgress {
        PreparationProgress {
            epoch: self.epoch,
            committed_until: Ticks(self.cursor),
            complete: self.cursor == self.total,
        }
    }
    pub(super) fn check_render(&self, frame: u64) -> Result<(), PlaybackError> {
        if self.cursor != self.total && frame >= self.map.frame_at(self.cursor)? {
            return Err(PlaybackError::PreparationRequired {
                until: Ticks(self.cursor),
            });
        }
        Ok(())
    }
    pub(super) fn prepare(
        &mut self,
        deadline: u64,
        p: &mut Performance,
    ) -> Result<PreparationProgress, PlaybackError> {
        if deadline < self.requested {
            return Err(PlaybackError::InvalidConfiguration(
                "preparation deadline decreased",
            ));
        }
        if deadline == self.requested {
            return Ok(self.progress());
        }
        self.requested = deadline;
        if self.cursor == self.total {
            return Ok(self.progress());
        }
        let end = deadline.min(self.total);
        while self.cursor < end {
            let iteration = (self.cursor - self.origin) / self.length;
            let traversal = self.origin + iteration * self.length;
            let until = end
                .min(self.cursor.saturating_add(768))
                .min(traversal + self.length);
            if self.cursor == traversal {
                self.phrase_index = 0;
                p.add_control(
                    traversal,
                    Event::HostStart {
                        segment: self.segment.clone(),
                        iteration: iteration as u32,
                    },
                    Conflict::Append,
                )?;
                for e in &self.segment.0.events {
                    if !matches!(e.kind, PreparedEventKind::Command(_)) {
                        // Initial -1/0 state is applied at the traversal start;
                        // later chords stay future controls, never audible at 0.
                        let at = traversal + e.time.max(0) as u64;
                        p.add_control(at, Event::Source(e.kind.clone()), Conflict::Append)?;
                    }
                }
            }
            // A command clips the phrase, not the current <=768-tick window.
            for (index, phrase) in self.phrases.iter().enumerate().skip(self.phrase_index) {
                let start = traversal + phrase.start;
                if start >= until {
                    break;
                }
                let stop = traversal + phrase.end;
                if stop <= until {
                    self.phrase_index = index + 1;
                }
                let begin = self.cursor.max(start);
                let finish = until.min(stop);
                if begin >= finish {
                    continue;
                }
                if begin == start {
                    // The bounded preflight established one eligible pattern;
                    // keep the ordinary repeat-mode 0 selection draw once.
                    p.random.next()?;
                    p.add_control(
                        start,
                        Event::HostPhrase {
                            index: phrase.pattern,
                            command: phrase.command,
                            sequence: self.sequence,
                        },
                        Conflict::Append,
                    )?;
                    self.sequence = self.sequence.wrapping_add(1);
                }
                let pattern = &self.style.file.patterns[phrase.pattern];
                for r in &pattern.parts {
                    let part = self
                        .style
                        .file
                        .parts
                        .iter()
                        .find(|part| part.part_id == r.part_id)
                        .unwrap();
                    let chords = &self.chords;
                    self.groups
                        .prepare_resolved((start, begin, finish), part, 1, |nominal| {
                            let chord = chord_at(chords, nominal - traversal);
                            (&chord.subchords[0], chord.key)
                        })?;
                    for (index, n) in part.notes.iter().enumerate() {
                        let offset = note_offset(n.grid_start, 0, part.time_signature)? as u64;
                        if offset < begin - start || offset >= finish - start {
                            continue;
                        }
                        // groups.prepare already counted and consumed selected
                        // zero-duration members. They emit neither on nor off.
                        if n.duration == 0 {
                            continue;
                        }
                        let tick = start + offset;
                        let chord = chord_at(&self.chords, tick - traversal);
                        let sub = &chord.subchords[0];
                        let key = match self.groups.value(index) {
                            Some(v) => v,
                            None => convert(sub, chord.key, 14, n.music_value)?
                                .and_then(|v| {
                                    v.style_value(
                                        sub.inversion_points,
                                        part.invert_lower,
                                        part.invert_upper,
                                    )
                                })
                                .ok_or_else(unsupported)?,
                        };
                        p.add_music(
                            tick,
                            Event::NoteOn {
                                channel: u32::from(r.logical_part_id),
                                note: key,
                                velocity: n.velocity.clamp(1, 127),
                                duration: u64::from(n.duration),
                            },
                            Conflict::Append,
                        )?;
                    }
                }
            }
            self.cursor = until;
        }
        if self.cursor == self.total && end > self.origin {
            p.add_control(
                self.total,
                Event::HostEnd { explicit: false },
                Conflict::Append,
            )?;
        }
        Ok(self.progress())
    }
}

// Nonempty, sorted timeline was fully checked before accepting the plan.
fn chord_at(chords: &[(u64, Arc<Chord>)], local: u64) -> &Chord {
    let index = chords
        .partition_point(|(at, _)| *at <= local)
        .saturating_sub(1);
    &chords[index].1
}
