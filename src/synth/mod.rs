//! DLS synthesis translated from the GothicKit dmusic synthesizer.
//! Source: dmusic b73b270b, src/Synth.c and src/util/Tsf.c.
//! See THIRD_PARTY_NOTICES.md for the exact applicable notices.
mod envelope;
mod prepare;
#[cfg(test)]
mod tests;

use crate::{
    loader::{PreparedBand, PreparedDls, PresetSelection},
    performance::{Channels, PlaybackError, RenderBackend},
};
use envelope::{Envelope, Lfo, Lowpass, RELEASE, hertz};
pub(crate) use prepare::PreparedPreset;
use prepare::PreparedRegion;
use std::sync::Arc;

pub(super) fn gain(db: f32) -> f32 {
    if db > -100. {
        10f32.powf(db * 0.05)
    } else {
        0.
    }
}
fn decibels(value: f32) -> f32 {
    if value <= 0.00001 {
        -100.
    } else {
        (20. * f64::from(value).log10()) as f32
    }
}

/// dmusic quantizes each font to 16 bits before mixing. Saturation
/// explicitly defines the narrow edge where the C float-to-short cast can be
/// outside the signed range; NaN also has a defined Rust conversion to zero.
#[allow(clippy::excessive_precision)] // Preserve the pinned C source's thresholds verbatim.
fn quantize_i16(sample: f32) -> i32 {
    let value = if sample < -1.00004566 {
        i32::from(i16::MIN)
    } else if sample > 1.00001514 {
        i32::from(i16::MAX)
    } else {
        (sample * 32767.5) as i32
    };
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX))
}

#[derive(Clone, Copy, Debug)]
struct Controls {
    pan: f32,
    gain_hundredths_db: i32,
    volume: f32,
    expression: f32,
    modulation: f32,
    pitch: i32,
    pan_preview: Option<(u64, u64, f32)>,
    volume_preview: Option<(u64, u64, f32)>,
    expression_preview: Option<(u64, u64, f32)>,
    modulation_preview: Option<(u64, u64, f32)>,
}
impl Default for Controls {
    fn default() -> Self {
        Self {
            pan: 64. / 127.,
            gain_hundredths_db: 0,
            volume: 1.,
            expression: 1.,
            modulation: 0.,
            pitch: 8192,
            pan_preview: None,
            volume_preview: None,
            expression_preview: None,
            modulation_preview: None,
        }
    }
}
// Each MIDI controller contributes hundredths-of-dB attenuation.
// Quantize the final pan-plus-controller coefficient only after summation.
fn controller_hundredths_db(value: f32) -> i32 {
    let midi = (value.clamp(0., 1.) * 127.).round() as u8;
    if midi == 0 {
        -100_000
    } else {
        (4000. * (f64::from(midi) / 127.).log10()).trunc() as i32
    }
}
impl Controls {
    // Supported common output controls; source, pitch and caller clocks are separate.
    fn finite_filter_static_controls(self) -> bool {
        let valid = |v: f32| v.is_finite() && (0. ..=1.).contains(&v);
        valid(self.volume)
            && valid(self.expression)
            && valid(self.pan)
            && self.gain_hundredths_db
                == controller_hundredths_db(self.volume) + controller_hundredths_db(self.expression)
            && self.modulation == 0.
            && self.pitch == 8192
            && self.modulation_preview.is_none()
            && self.volume_preview.is_none_or(|(_, _, v)| valid(v))
            && self.expression_preview.is_none_or(|(_, _, v)| valid(v))
            && self.pan_preview.is_none_or(|(_, _, v)| valid(v))
    }
    fn update_gain(&mut self) {
        let volume = controller_hundredths_db(self.volume);
        let expression = controller_hundredths_db(self.expression);
        self.gain_hundredths_db = volume + expression;
    }
    fn previewed(mut self) -> Self {
        if let Some((_, _, v)) = self.pan_preview {
            self.pan = v;
        }
        if let Some((_, _, v)) = self.volume_preview {
            self.volume = v;
        }
        if let Some((_, _, v)) = self.expression_preview {
            self.expression = v;
        }
        if let Some((_, _, v)) = self.modulation_preview {
            self.modulation = v;
        }
        self.update_gain();
        self
    }
}
#[derive(Debug)]
struct FontSlot {
    collection: Option<Arc<PreparedDls>>,
    controls: Vec<Controls>,
    // dmusic remembers its preset independently for each collection/channel, even
    // while a different collection is bound to the performance channel.
    selected_presets: Vec<Option<Arc<PreparedPreset>>>,
}
#[derive(Debug)]
struct Channel {
    font: Option<usize>,
    preset: Option<Arc<PreparedPreset>>,
    transpose: i16,
    // Voice priority of the channel while the voice limit is reached.
    priority: u32,
    reset_volume: f32,
    reset_expression: f32,
    reset_modulation: f32,
    reset_pan: f32,
    reset_pitch: i32,
}
impl Default for Channel {
    fn default() -> Self {
        Self {
            font: None,
            preset: None,
            transpose: 0,
            priority: default_channel_priority(0),
            reset_volume: 1.,
            reset_expression: 1.,
            reset_modulation: 0.,
            reset_pan: 64. / 127.,
            reset_pitch: 8192,
        }
    }
}

/// Voices of a DirectMusic synthesizer port created without a voice count
/// (the Microsoft synthesizer accepts 32 then, for any number of channel
/// groups): what `IDirectMusicPerformance::Init` with `AddPort` gives.
pub const PORT_DEFAULT_VOICES: usize = 32;
/// Voices of the default synthesizer of `IDirectMusicPerformance8::InitAudio`
/// (`DMUS_AUDIOPARAMS::dwVoices`, documented default).
pub const AUDIOPATH_DEFAULT_VOICES: usize = 64;
/// Default voice priority of a performance channel on the DirectMusic
/// synthesizer port: MIDI channel 10 first, then channels 1 to 9 and 11 to 16
/// in descending order, repeated for every channel group.
fn default_channel_priority(channel: usize) -> u32 {
    const ORDER: [u32; 16] = [14, 13, 12, 11, 10, 9, 8, 7, 6, 15, 5, 4, 3, 2, 1, 0];
    0x8000_0000 | ORDER[channel % 16]
}
/// A released voice gives up its place once five sixths of its release time
/// have passed (the release has fallen by 80 of its 96 dB). Releases shorter
/// than a tenth of a second end with their envelope.
fn release_expired(voice: &Voice, now: u64, rate: f32) -> bool {
    let release = voice.region.amp.release;
    voice.off_order.is_some()
        && release >= 0.1
        && now.saturating_sub(voice.off_frame) as f32 >= release * rate * (5. / 6.)
}
/// Frames of the mixing period the port uses to retire a stolen voice.
fn steal_period(rate: f32) -> u64 {
    (rate as u64 / 50).max(1)
}

/// Every slot and DSP voice is allocated before rendering. Prepared presets
/// are kept alive until the synthesizer is dropped, so ending a voice cannot
/// destroy the final sample or instrument reference on the rendering thread.
pub(crate) struct Synth {
    rate: f32,
    volume_db: f32,
    dm_short_releases: bool,
    dm_velocity: bool,
    dm_sampler: bool,
    dm_onset: bool,
    channels: Vec<Channel>,
    fonts: Vec<FontSlot>,
    voices: Vec<Option<Voice>>,
    retained_presets: Vec<Option<Arc<PreparedPreset>>>,
    next_play_index: u64,
    next_off_index: u64,
    // Voices of the port: sounding voices allowed at once.
    voice_limit: usize,
    steal_scratch: Vec<f32>,
    ignored_controls: u64,
    render_clock: u64,
    pan_scope: bool,
    pan_bias: u32,
    dm_coefficients: bool,
    coefficient_stereo: bool,
    pan_frames: u64,
    pan_rendered: u64,
    pan_continuation: u64,
    caller_frames: u64,
    caller_end: u64,
}
impl Synth {
    pub(crate) fn new(
        sample_rate: u32,
        max_voices: usize,
        max_channels: usize,
    ) -> Result<Self, PlaybackError> {
        if !(8000..=384000).contains(&sample_rate)
            || max_voices == 0
            || max_voices > 65536
            || max_channels == 0
            || max_channels > 65536
        {
            return Err(PlaybackError::InvalidConfiguration(
                "invalid synthesizer rate or capacity",
            ));
        }
        let fonts = (0..64)
            .map(|_| FontSlot {
                collection: None,
                controls: vec![Controls::default(); max_channels],
                selected_presets: vec![None; max_channels],
            })
            .collect();
        Ok(Self {
            rate: sample_rate as f32,
            volume_db: 0.,
            dm_short_releases: true,
            dm_velocity: true,
            dm_sampler: true,
            dm_onset: true,
            channels: (0..max_channels)
                .map(|i| Channel {
                    priority: default_channel_priority(i),
                    ..Channel::default()
                })
                .collect(),
            fonts,
            voices: (0..max_voices).map(|_| None).collect(),
            retained_presets: (0..1024).map(|_| None).collect(),
            next_play_index: 0,
            next_off_index: 0,
            voice_limit: PORT_DEFAULT_VOICES,
            // One control span of interleaved stereo, allocated before rendering.
            steal_scratch: vec![0.; (sample_rate as usize / 20).max(1) * 2],
            ignored_controls: 0,
            render_clock: 0,
            pan_scope: false,
            pan_bias: 1,
            dm_coefficients: false,
            coefficient_stereo: true,
            pan_frames: 0,
            pan_rendered: 0,
            pan_continuation: 0,
            caller_frames: 0,
            caller_end: 0,
        })
    }
    // The Windows DirectMusic coefficient paths are implemented for stereo only;
    // mono output keeps the existing paths.
    pub(crate) fn set_output_channels(&mut self, channels: Channels) {
        self.dm_short_releases = channels == Channels::Stereo;
        self.dm_velocity = channels == Channels::Stereo;
        self.dm_sampler = channels == Channels::Stereo;
        self.dm_onset = channels == Channels::Stereo;
        self.coefficient_stereo = channels == Channels::Stereo;
        if !self.coefficient_stereo {
            self.dm_coefficients = false;
        }
    }
    /// Use the Windows DirectMusic pan/gain coefficient path where supported
    /// (stereo output at 22,050, 44,100 or 48,000 Hz).
    pub(crate) fn enable_dm_coefficients(&mut self) {
        self.dm_coefficients =
            self.coefficient_stereo && matches!(self.rate as u32, 22050 | 44100 | 48000);
        self.pan_bias = 1;
    }
    /// Set the voice count of the port (`DMUS_PORTPARAMS::dwVoices`): the
    /// voices sounding at once. A note starting at the limit retires one
    /// voice: of the lowest-priority channel, a released voice first (the one
    /// released earliest), else the voice started earliest. When every other
    /// voice belongs to a channel of higher priority, the new voice itself is
    /// retired. A retired voice plays on to the end of the next 20 ms mixing
    /// period and fades out linearly over the one after. A released voice ends
    /// after five sixths of its release time.
    pub(crate) fn set_voices(&mut self, voices: usize) {
        self.voice_limit = voices.max(1);
    }
    /// Makes room for one more voice on `channel` at the voice limit by retiring
    /// a sounding voice. When every sounding voice belongs to a channel of
    /// higher priority, returns the fade with which the new voice retires.
    fn admit_voice(&mut self, channel: u32) -> Option<(u64, u64)> {
        let limit = self.voice_limit;
        let (now, rate) = (self.render_clock, self.rate);
        for slot in &mut self.voices {
            if slot.as_ref().is_some_and(|v| release_expired(v, now, rate)) {
                *slot = None;
            }
        }
        let sounding = self
            .voices
            .iter()
            .flatten()
            .filter(|v| v.stolen.is_none())
            .count();
        if sounding < limit {
            return None;
        }
        let period = steal_period(self.rate);
        let fade = (self.render_clock / period + 2) * period;
        let fade = (fade, fade + period);
        let priority = self.channels[channel as usize].priority;
        let victim = self
            .voices
            .iter()
            .enumerate()
            .filter_map(|(slot, v)| {
                let v = v.as_ref().filter(|v| v.stolen.is_none())?;
                let own = self.channels[v.channel as usize].priority;
                (own <= priority).then_some((
                    own,
                    v.off_order.is_none(),
                    v.off_order.unwrap_or(v.play_index),
                    slot,
                ))
            })
            .min();
        let Some((_, _, _, slot)) = victim else {
            return Some(fade);
        };
        if let Some(voice) = &mut self.voices[slot] {
            voice.stolen = Some(fade);
        }
        None
    }
    fn retain_preset(&mut self, preset: &Arc<PreparedPreset>) -> Result<(), PlaybackError> {
        if self
            .retained_presets
            .iter()
            .flatten()
            .any(|p| Arc::ptr_eq(p, preset))
        {
            return Ok(());
        }
        let slot = self
            .retained_presets
            .iter_mut()
            .find(|p| p.is_none())
            .ok_or(PlaybackError::CapacityExceeded("retained synth presets"))?;
        *slot = Some(preset.clone());
        Ok(())
    }
    fn font(&mut self, collection: &Arc<PreparedDls>) -> Result<usize, PlaybackError> {
        if let Some(i) = self.fonts.iter().position(|s| {
            s.collection
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, collection))
        }) {
            return Ok(i);
        }
        let index = self
            .fonts
            .iter()
            .position(|s| s.collection.is_none())
            .ok_or(PlaybackError::CapacityExceeded("synth collections"))?;
        self.fonts[index].collection = Some(collection.clone());
        Ok(index)
    }
    fn controls(&self, channel: u32) -> Option<(usize, Controls)> {
        let channel = usize::try_from(channel).ok()?;
        let font = self.channels.get(channel)?.font?;
        Some((font, self.fonts[font].controls[channel]))
    }
    fn apply_volume(&mut self, channel: u32, cc: u8, value: f32) {
        let Some((font, _)) = self.controls(channel) else {
            return;
        };
        let controls = &mut self.fonts[font].controls[channel as usize];
        match cc {
            7 => controls.volume = value,
            11 => controls.expression = value,
            _ => unreachable!(),
        }
        controls.update_gain();
        if !self.pan_scope || self.pan_rendered == 0 {
            let controls = controls.previewed();
            for voice in self.voices.iter_mut().flatten() {
                if voice.font == font && voice.channel == channel {
                    voice.set_controls(controls);
                }
            }
        }
    }
    fn apply_pan(&mut self, channel: u32, pan: f32) {
        let Some((font, _)) = self.controls(channel) else {
            return;
        };
        self.fonts[font].controls[channel as usize].pan = pan;
        if !self.pan_scope || self.pan_rendered == 0 {
            let controls = self.fonts[font].controls[channel as usize].previewed();
            for voice in self.voices.iter_mut().flatten() {
                if voice.font == font && voice.channel == channel {
                    voice.set_controls(controls);
                }
            }
        }
    }
    fn apply_pitch(&mut self, channel: u32, value: i32) {
        let Some((font, _)) = self.controls(channel) else {
            return;
        };
        for voice in self.voices.iter_mut().flatten() {
            if voice.font == font && voice.channel == channel {
                voice.set_pitch(value, self.rate);
            }
        }
        self.fonts[font].controls[channel as usize].pitch = value;
    }
    /// Mixes the voices of `font`; `offset` is the frame of `output` inside the
    /// block being rendered.
    fn render_font(&mut self, font: usize, output: &mut [f32], channels: usize, offset: u64) {
        let begin = self.render_clock.saturating_add(offset);
        for slot in &mut self.voices {
            let Some(voice) = slot else {
                continue;
            };
            if voice.font != font {
                continue;
            }
            if release_expired(voice, begin, self.rate) {
                *slot = None;
                continue;
            }
            let controls = self.fonts[font].controls[voice.channel as usize];
            let Some((fade, end)) = voice.stolen else {
                if !voice.render(output, channels, self.rate, controls) {
                    *slot = None;
                }
                continue;
            };
            // A voice taken over: full level up to `fade`, then a linear fade to
            // silence at `end`.
            let frames = (output.len() / channels) as u64;
            if begin >= end || output.len() > self.steal_scratch.len() {
                *slot = None;
                continue;
            }
            if begin.saturating_add(frames) <= fade {
                if !voice.render(output, channels, self.rate, controls) {
                    *slot = None;
                }
                continue;
            }
            let scratch = &mut self.steal_scratch[..output.len()];
            scratch.fill(0.);
            let alive = voice.render(scratch, channels, self.rate, controls);
            let span = (end - fade).max(1) as f32;
            for (index, (to, from)) in output
                .chunks_mut(channels)
                .zip(scratch.chunks(channels))
                .enumerate()
            {
                let frame = begin + index as u64;
                let gain = if frame < fade {
                    1.
                } else {
                    end.saturating_sub(frame) as f32 / span
                };
                for (to, from) in to.iter_mut().zip(from) {
                    *to += from * gain;
                }
            }
            if !alive || begin.saturating_add(frames) >= end {
                *slot = None;
            }
        }
    }
}
impl RenderBackend for Synth {
    fn begin_render_block(&mut self, frames: u64) {
        if frames != 0 {
            self.caller_frames = frames;
            self.caller_end = self.render_clock.saturating_add(frames);
            for voice in self.voices.iter_mut().flatten() {
                voice.eg2_caller = None;
                voice.begin_bend_span(self.render_clock, self.caller_end, frames);
                // Real render calls set CC1 anchors; MIDI/scratch splits do not.
                voice.pitch_lfo_cc1_from = None;
                voice.pitch_lfo_cc1_forecast = [None; 4];
                voice.pitch_lfo_live_plan = None;
                voice.plan_eg2_release_caller(self.rate);
            }
        }
    }
    fn timed_control_preview_end(&self) -> Option<u64> {
        self.voices
            .iter()
            .flatten()
            .filter_map(|v| {
                v.attack_forecast_end()
                    .into_iter()
                    .chain(v.bend_preview_end())
                    .chain(v.live_pitch_lfo_preview_end())
                    .max()
            })
            .max()
    }
    fn clear_timed_control_preview(&mut self) {
        for v in self.voices.iter_mut().flatten() {
            v.attack_forecast = [[None; 4]; 2];
            v.bend_forecast = None;
            // Prospective state only: never clear a positively consumed plan.
            v.pitch_lfo_cc1_forecast = [None; 4];
        }
    }
    fn preview_timed_pitch(&mut self, channel: u32, value: i32, frame: u64, order: u64) {
        let Some((font, _)) = self.controls(channel) else {
            return;
        };
        for voice in self.voices.iter_mut().flatten() {
            if voice.font == font
                && voice.channel == channel
                && voice.bend_preview_end().is_some_and(|end| frame <= end)
                && voice
                    .bend_forecast
                    .is_none_or(|(f, o, _)| (frame, order) >= (f, o))
            {
                voice.bend_forecast = Some((frame, order, value.clamp(0, 16383)));
            }
        }
    }
    fn preview_timed_control(&mut self, channel: u32, cc: u8, value: f32, frame: u64, order: u64) {
        if cc == 121 {
            self.preview_timed_pitch(channel, 8192, frame, order);
            self.preview_timed_control(channel, 1, 0., frame, order);
            self.preview_timed_control(channel, 11, 1., frame, order);
            return;
        }
        let Some(index) = [1, 7, 10, 11].iter().position(|c| *c == cc) else {
            return;
        };
        let Some((font, _)) = self.controls(channel) else {
            return;
        };
        for v in self.voices.iter_mut().flatten() {
            if v.font != font || v.channel != channel {
                continue;
            }
            // A held pitch voice has an endpoint without an attack forecast.
            if cc == 1
                && v.live_pitch_lfo_preview_end()
                    .is_some_and(|end| frame >= v.clock && frame <= end)
            {
                v.queue_cc1_forecast(TimedControl {
                    value: value.clamp(0., 1.),
                    frame,
                    order,
                });
            }
            let Some(end) = v.attack_forecast_end() else {
                continue;
            };
            let current_end = v.current_forecast_span_end();
            for (slot, horizon) in v.attack_forecast.iter_mut().zip([current_end, end]) {
                if frame <= horizon
                    && slot[index].is_none_or(|old| (frame, order) >= (old.frame, old.order))
                {
                    slot[index] = Some(TimedControl {
                        value: value.clamp(0., 1.),
                        frame,
                        order,
                    });
                }
            }
        }
    }
    fn trajectory_render_limit(&self) -> u64 {
        self.voices
            .iter()
            .flatten()
            .filter(|v| {
                v.segmented_lfo()
                    || ((v.release_actual_slices || v.minimum_startup_release())
                        && (v.release.is_some() || v.deferred_off.is_some()))
            })
            .filter_map(|v| {
                let current = v.current_forecast_span_end();
                let next = if current > v.clock {
                    current
                } else if v.segmented_lfo() {
                    v.next_lfo_end(v.clock)
                } else {
                    v.next_release_end(v.clock)
                };
                (next > v.clock).then_some(next.saturating_sub(v.clock))
            })
            .min()
            .unwrap_or(u64::MAX)
    }
    fn control_span_limit(&self) -> u64 {
        (self.rate as u64 / 20).max(1)
    }
    fn begin_control_block(&mut self, frames: u64, continuation: u64) {
        if frames == 0 {
            return;
        }
        self.pan_scope = frames != 0;
        self.pan_frames = frames;
        // Windows DirectMusic internal spans pass through integer 100 ns/sample
        // conversion. Fractional-rate slices lose a coefficient sample at each join;
        // exact 50 ms spans (44,100/48,000 Hz) keep their phase without that carry.
        let rate = self.rate as u64;
        let slice = (rate / 20).max(1);
        let round_trip = slice * 10_000_000 / rate * rate / 10_000_000;
        let continuation = continuation.saturating_mul(slice - round_trip);
        self.pan_continuation = continuation;
        self.pan_rendered = 0;
        for font in &mut self.fonts {
            if font.collection.is_some() {
                for control in &mut font.controls {
                    control.pan_preview = None;
                    control.volume_preview = None;
                    control.expression_preview = None;
                    control.modulation_preview = None;
                }
            }
        }
        for voice in self.voices.iter_mut().flatten() {
            if voice.amp.segment < RELEASE
                && voice.release.is_some_and(|r| r.at >= voice.clock)
                && (!voice.release_actual_slices
                    || if voice.source44100_profile(self.rate as u32) {
                        voice.release_outer_end != self.caller_end
                    } else {
                        continuation == 0
                    })
            {
                voice.release = None;
                voice.release_target_db = 0.;
                voice.minimum_release = None;
            }
            if self.caller_frames <= self.rate as u64 / 20 {
                voice.attack_actual_slices = false;
            }
            voice.set_controls(self.fonts[voice.font].controls[voice.channel as usize]);
            voice.begin_pan(
                frames,
                self.rate,
                self.pan_bias,
                continuation,
                self.caller_frames,
                self.caller_end,
            );
        }
    }
    fn note_off_preview_end(&self, end: u64) -> u64 {
        self.voices
            .iter()
            .flatten()
            .filter(|v| v.release_actual_slices && v.amp.segment < RELEASE)
            .map(|v| {
                v.release_dm_end
                    .saturating_add(v.release_step_frames)
                    .min(v.release_outer_end)
                    .saturating_add(1)
            })
            .max()
            .unwrap_or(0)
            .max(end.saturating_add(1))
    }
    fn begin_note_off_preview(&mut self) {
        for v in self.voices.iter_mut().flatten() {
            v.off_previewed = false;
        }
    }
    fn end_note_off_preview(&mut self) {
        for v in self.voices.iter_mut().flatten() {
            if !v.off_previewed && v.amp.segment < RELEASE {
                v.eg2_caller = None;
                v.deferred_off = None;
                if v.pending_decay_off.take().is_some() {
                    v.refresh_decay_forecast_target();
                }
                let cancelled_first = v.first_caller_off.take().is_some();
                let cancelled_release = v.release.is_some_and(|r| r.at > v.clock);
                if cancelled_release {
                    v.release = None;
                    v.release_target_db = 0.;
                    v.minimum_release = None;
                }
                if cancelled_first || cancelled_release {
                    v.plan_attack_span();
                }
            }
        }
    }
    fn preview_note_off(&mut self, channel: u32, note: u8, frame: u64) {
        let earliest = self
            .voices
            .iter()
            .flatten()
            .filter(|v| {
                v.channel == channel
                    && v.midi_note == note
                    && v.amp.segment < RELEASE
                    && !v.off_previewed
            })
            .map(|v| v.play_index)
            .min();
        if let Some(play) = earliest {
            for voice in self.voices.iter_mut().flatten() {
                if voice.channel == channel
                    && voice.midi_note == note
                    && voice.play_index == play
                    && voice.amp.segment < RELEASE
                {
                    voice.off_previewed = true;
                    voice.plan_eg2_pending(frame, self.rate);
                    voice.plan_note_off(frame, self.rate);
                }
            }
        }
    }
    fn preview_pan(&mut self, channel: u32, value: f32, frame: u64, order: u64) {
        self.preview_control(channel, 10, value, frame, order);
    }
    fn preview_control(&mut self, channel: u32, cc: u8, value: f32, frame: u64, order: u64) {
        let Some((font, _)) = self.controls(channel) else {
            return;
        };
        if cc == 121 {
            self.preview_control(channel, 1, 0., frame, order);
        }
        let (cc, value) = if cc == 121 { (11, 1.) } else { (cc, value) };
        let controls = &mut self.fonts[font].controls[channel as usize];
        let preview = match cc {
            1 => &mut controls.modulation_preview,
            7 => &mut controls.volume_preview,
            10 => &mut controls.pan_preview,
            11 => &mut controls.expression_preview,
            _ => return,
        };
        if preview.is_some_and(|(f, o, _)| (f, o) > (frame, order)) {
            return;
        }
        *preview = Some((frame, order, value.clamp(0., 1.)));
        let controls = controls.previewed();
        for voice in self.voices.iter_mut().flatten() {
            if voice.font == font && voice.channel == channel {
                voice.set_controls(controls);
            }
        }
    }
    fn end_control_block(&mut self) {
        if self.pan_scope {
            for voice in self.voices.iter_mut().flatten() {
                voice.pan_tail = [voice.pan_left, voice.pan_right, voice.pan_mono];
                voice.ramp_raw_tail = voice.ramp_raw_current;
                if !(voice.attack_actual_slices
                    && voice.attack.is_some()
                    && voice.release.is_none()
                    && voice.clock < voice.attack_span_end)
                    && !(voice.release_actual_slices
                        && (voice.release.is_some() || voice.deferred_off.is_some())
                        && voice.clock < voice.release_dm_end)
                {
                    voice.snap_pan();
                }
            }
        }
        self.pan_scope = false;
    }
    fn band(&mut self, band: &Arc<PreparedBand>) -> Result<(), PlaybackError> {
        // Validate capacity for every assignment before changing any channel.
        if band
            .instruments
            .iter()
            .any(|i| i.assignment.channel as usize >= self.channels.len())
        {
            return Err(PlaybackError::CapacityExceeded("synth channels"));
        }
        for instrument in &band.instruments {
            if let Some(candidate) = instrument.selection.candidate() {
                self.retain_preset(candidate)?;
            }
            let font = self.font(&instrument.collection)?;
            let i = instrument.assignment.channel as usize;
            let selected = &mut self.fonts[font].selected_presets[i];
            match &instrument.selection {
                PresetSelection::Exact(preset) => *selected = Some(preset.clone()),
                PresetSelection::RetainOrDefault(default) => {
                    if selected.is_none() {
                        *selected = default.clone();
                    }
                }
            }
            let channel = &mut self.channels[i];
            channel.font = Some(font);
            channel.preset = selected.clone();
            if instrument.assignment.options & 128 != 0 {
                channel.transpose = instrument.assignment.transpose;
            }
            if instrument.assignment.options & 0x800 != 0 {
                channel.priority = instrument.assignment.channel_priority;
            }
            if instrument.assignment.options & 32 != 0 {
                let pan = f32::from(instrument.assignment.pan) / 127.;
                self.channels[i].reset_pan = pan;
                self.apply_pan(i as u32, pan);
            }
            if instrument.assignment.options & 64 != 0 {
                let volume = f32::from(instrument.assignment.volume) / 127.;
                self.channels[i].reset_volume = volume;
                self.apply_volume(i as u32, 7, volume);
            }
        }
        Ok(())
    }
    fn note_on(&mut self, channel: u32, note: u8, velocity: u8) -> Result<(), PlaybackError> {
        if velocity == 0 {
            return self.note_off(channel, note);
        }
        let Some((font, controls)) = self.controls(channel) else {
            return Ok(());
        };
        let binding = &self.channels[channel as usize];
        let Some(preset) = binding.preset.clone() else {
            return Ok(());
        };
        let key = i32::from(note) + i32::from(binding.transpose);
        let play = self.next_play_index;
        self.next_play_index = self.next_play_index.wrapping_add(1);
        for region in &preset.regions {
            if key < i32::from(region.key_low)
                || key > i32::from(region.key_high)
                || u16::from(velocity) < region.velocity_low
                || u16::from(velocity) > region.velocity_high
            {
                continue;
            }
            if region.group != 0 {
                for v in self.voices.iter_mut().flatten() {
                    if v.font == font
                        && Arc::ptr_eq(&v.preset, &preset)
                        && v.region.group == region.group
                    {
                        v.end(self.rate, true);
                        if v.off_order.is_none() {
                            v.off_order = Some(self.next_off_index);
                            v.off_frame = self.render_clock;
                            self.next_off_index = self.next_off_index.wrapping_add(1);
                        }
                    }
                }
            }
            let retire = self.admit_voice(channel);
            let slot = self
                .voices
                .iter()
                .position(Option::is_none)
                .or_else(|| {
                    self.voices
                        .iter()
                        .enumerate()
                        .filter_map(|(i, v)| {
                            v.as_ref()
                                .filter(|v| v.amp.segment == RELEASE)
                                .map(|v| (i, v.amp.release_samples(self.rate) - v.amp.remaining))
                        })
                        .max_by(|(left_index, left), (right_index, right)| {
                            left.cmp(right).then_with(|| right_index.cmp(left_index))
                        })
                        .map(|(i, _)| i)
                })
                .ok_or(PlaybackError::CapacityExceeded("synth voices"))?;
            let mut voice = Voice::new(
                region.clone(),
                preset.clone(),
                font,
                channel,
                key,
                velocity,
                play,
                controls,
                self.volume_db,
                self.rate,
                self.dm_velocity,
                self.dm_coefficients,
            );
            voice.stolen = retire;
            voice.dm_short_releases = self.dm_short_releases;
            voice.dm_sampler = self.dm_sampler;
            voice.dm_onset = self.dm_onset;
            voice.midi_note = note;
            voice.clock = self.render_clock;
            voice.lfo_on = self.render_clock;
            voice.begin_bend_span(self.render_clock, self.caller_end, self.caller_frames);
            if self.pan_scope {
                let remaining = self.pan_frames.saturating_sub(self.pan_rendered);
                let parameters = voice.amp.parameters;
                // A note dispatched exactly at the previous caller end has no
                // audio span yet. Keep its immediate startup unplanned
                // until the first positive caller; controller state still applies.
                let defer_empty_startup = remaining == 0
                    && voice.dm_onset
                    && voice.minimum_startup_source(self.rate as u32)
                    && matches!(self.rate as u32, 22050 | 44100 | 48000)
                    && parameters.attack == 0.
                    && parameters.delay == 0.
                    && parameters.hold == 0.
                    && parameters.decay == 0.
                    && parameters.sustain == 1.
                    && voice.region.mod_lfo_pitch == 0
                    && voice.region.vib_lfo_pitch == 0
                    && voice.region.mod_env_pitch == 0
                    && voice.region.mod_lfo_volume == 0
                    && voice.region.mod_lfo_cc1_volume == 0
                    && !voice.region.filter_enabled;
                if !defer_empty_startup {
                    voice.begin_pan(
                        remaining,
                        self.rate,
                        self.pan_bias,
                        self.pan_continuation,
                        self.caller_frames,
                        self.caller_end,
                    );
                }
                voice.set_controls(controls.previewed());
            }
            self.voices[slot] = Some(voice);
        }
        Ok(())
    }
    fn note_off(&mut self, channel: u32, note: u8) -> Result<(), PlaybackError> {
        // A note-off addresses the original channel/note, even after a band
        // changes the channel's collection, preset or transposition.
        let earliest = self
            .voices
            .iter()
            .flatten()
            .filter(|v| v.channel == channel && v.midi_note == note && v.amp.segment < RELEASE)
            .map(|v| v.play_index)
            .min();
        if let Some(play) = earliest {
            for v in self.voices.iter_mut().flatten() {
                if v.channel == channel
                    && v.midi_note == note
                    && v.play_index == play
                    && v.amp.segment < RELEASE
                {
                    v.end(self.rate, false);
                    if v.off_order.is_none() {
                        v.off_order = Some(self.next_off_index);
                        v.off_frame = self.render_clock;
                        self.next_off_index = self.next_off_index.wrapping_add(1);
                    }
                }
            }
        }
        Ok(())
    }
    fn all_notes_off(&mut self) -> Result<(), PlaybackError> {
        for v in self.voices.iter_mut().flatten() {
            if v.amp.segment < RELEASE {
                v.end(self.rate, false);
                if v.off_order.is_none() {
                    v.off_order = Some(self.next_off_index);
                    v.off_frame = self.render_clock;
                    self.next_off_index = self.next_off_index.wrapping_add(1);
                }
            }
        }
        Ok(())
    }
    fn reset(&mut self) -> Result<(), PlaybackError> {
        for i in 0..self.channels.len() {
            if self.channels[i].font.is_some() {
                self.apply_volume(i as u32, 7, self.channels[i].reset_volume);
                self.apply_volume(i as u32, 11, self.channels[i].reset_expression);
                self.apply_pan(i as u32, self.channels[i].reset_pan);
                self.apply_pitch(i as u32, self.channels[i].reset_pitch);
                self.control(i as u32, 1, self.channels[i].reset_modulation, None)?;
            }
        }
        Ok(())
    }
    fn control(
        &mut self,
        channel: u32,
        cc: u8,
        value: f32,
        reset: Option<f32>,
    ) -> Result<(), PlaybackError> {
        if !value.is_finite() {
            return Err(PlaybackError::InvalidData("nonfinite control".into()));
        }
        if self.controls(channel).is_none() {
            return Ok(());
        }
        if cc == 1 {
            if let Some(reset) = reset {
                self.channels[channel as usize].reset_modulation = reset.clamp(0., 1.);
            }
            let (font, _) = self.controls(channel).unwrap();
            self.fonts[font].controls[channel as usize].modulation = value.clamp(0., 1.);
            if !self.pan_scope || self.pan_rendered == 0 {
                let controls = self.fonts[font].controls[channel as usize].previewed();
                for voice in self.voices.iter_mut().flatten() {
                    if voice.font == font && voice.channel == channel {
                        voice.set_controls(controls);
                    }
                }
            }
            return Ok(());
        }
        if cc == 121 {
            self.control(channel, 1, 0., None)?;
            // Windows DirectMusic MIDI reset: expression and pitch return to their
            // neutral values; channel volume and pan are retained. This is
            // distinct from reset(), which restores score/band curve defaults.
            self.apply_volume(channel, 11, 1.);
            self.apply_pitch(channel, 8192);
            return Ok(());
        }
        if !matches!(cc, 7 | 10 | 11) {
            self.ignored_controls = self.ignored_controls.saturating_add(1);
            return Ok(());
        }
        if let Some(reset) = reset {
            match cc {
                7 => self.channels[channel as usize].reset_volume = reset,
                11 => self.channels[channel as usize].reset_expression = reset,
                10 => self.channels[channel as usize].reset_pan = reset,
                _ => unreachable!("supported controller checked"),
            }
        }
        match cc {
            7 | 11 => self.apply_volume(channel, cc, value.clamp(0., 1.)),
            10 => self.apply_pan(channel, value.clamp(0., 1.)),
            _ => unreachable!("supported controller checked"),
        }
        Ok(())
    }
    fn pitch_bend(
        &mut self,
        channel: u32,
        value: i32,
        reset: Option<i32>,
    ) -> Result<(), PlaybackError> {
        if self.controls(channel).is_none() {
            return Ok(());
        }
        if let Some(reset) = reset {
            self.channels[channel as usize].reset_pitch = reset.clamp(0, 16383);
        }
        self.apply_pitch(channel, value.clamp(0, 16383));
        Ok(())
    }
    fn render(&mut self, output: &mut [f32], channels: Channels) -> Result<(), PlaybackError> {
        let count = channels.count();
        if !output.len().is_multiple_of(count) {
            return Err(PlaybackError::InvalidData("incomplete output frame".into()));
        }
        if !self.pan_scope {
            self.begin_render_block((output.len() / count) as u64);
        }
        let limit = self.control_span_limit() as usize;
        if !self.pan_scope && output.len() / count > limit {
            for (index, chunk) in output.chunks_mut(limit * count).enumerate() {
                self.begin_control_block((chunk.len() / count) as u64, index as u64);
                self.render(chunk, channels)?;
                self.end_control_block();
            }
            return Ok(());
        }
        let auto_pan = !self.pan_scope;
        if auto_pan {
            self.begin_control_block((output.len() / count) as u64, 0);
        }
        output.fill(0.);
        // Reference mixing traverses fonts in loading order, then voice slots.
        for font in 0..self.fonts.len() {
            if self.fonts[font].collection.is_none() {
                continue;
            }
            self.render_font(font, output, count, 0);
        }
        if output.iter().any(|sample| !sample.is_finite()) {
            output.fill(0.);
            if auto_pan {
                self.end_control_block();
            }
            return Err(PlaybackError::NonfiniteOutput);
        }
        self.pan_rendered = self
            .pan_rendered
            .saturating_add((output.len() / count) as u64);
        self.render_clock = self
            .render_clock
            .saturating_add((output.len() / count) as u64);
        if auto_pan {
            self.end_control_block();
        }
        Ok(())
    }
    fn render_i16(&mut self, output: &mut [i16], channels: Channels) -> Result<(), PlaybackError> {
        let count = channels.count();
        if !output.len().is_multiple_of(count) {
            return Err(PlaybackError::InvalidData("incomplete output frame".into()));
        }
        if !self.pan_scope {
            self.begin_render_block((output.len() / count) as u64);
        }
        let limit = self.control_span_limit() as usize;
        if !self.pan_scope && output.len() / count > limit {
            for (index, chunk) in output.chunks_mut(limit * count).enumerate() {
                self.begin_control_block((chunk.len() / count) as u64, index as u64);
                self.render_i16(chunk, channels)?;
                self.end_control_block();
            }
            return Ok(());
        }
        let auto_pan = !self.pan_scope;
        if auto_pan {
            self.begin_control_block((output.len() / count) as u64, 0);
        }
        output.fill(0);
        let mut scratch = [0f32; 512];
        for font in 0..self.fonts.len() {
            if self.fonts[font].collection.is_none() {
                continue;
            }
            // dmusic renders 16-bit output in blocks of 512 scalar samples:
            // 512 mono frames or 256 interleaved-stereo frames.
            let mut invalid = false;
            for (index, block) in output.chunks_mut(512).enumerate() {
                let floats = &mut scratch[..block.len()];
                floats.fill(0.);
                self.render_font(font, floats, count, (index * 512 / count) as u64);
                if floats.iter().any(|sample| !sample.is_finite()) {
                    invalid = true;
                    break;
                }
                for (to, from) in block.iter_mut().zip(floats) {
                    let mixed = i32::from(*to) + quantize_i16(*from);
                    *to = mixed.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                }
            }
            if invalid {
                output.fill(0);
                if auto_pan {
                    self.end_control_block();
                }
                return Err(PlaybackError::NonfiniteOutput);
            }
        }
        self.pan_rendered = self
            .pan_rendered
            .saturating_add((output.len() / count) as u64);
        self.render_clock = self
            .render_clock
            .saturating_add((output.len() / count) as u64);
        if auto_pan {
            self.end_control_block();
        }
        Ok(())
    }
    fn set_volume(&mut self, volume: f32) -> Result<(), PlaybackError> {
        if !volume.is_finite() || !(0.0..=16.0).contains(&volume) {
            return Err(PlaybackError::InvalidConfiguration(
                "synth volume must be finite and between 0 and 16",
            ));
        }
        let next = decibels(volume);
        let change = next - self.volume_db;
        // Intentional Rust API correction: the next output changes for notes
        // already playing, rather than only for future note-ons as in C.
        for voice in self.voices.iter_mut().flatten() {
            voice.gain_db += change;
        }
        self.volume_db = next;
        Ok(())
    }
}

// Windows DirectMusic EG1 release traverses the 1000-unit level domain.
// Attenuation is rounded up to hundredths of a dB and combined with
// pan/controllers before final 0.1 dB coefficient quantization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReleaseBoundaryCause {
    Scope,
    VirtualFirst,
    Intrinsic,
}
// A first-caller note-off during decay keeps the inclusive endpoint without
// reusing the attack-only off+1 interpolation span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReleaseOrigin {
    Ordinary,
    FirstCallerDecay,
    FirstCallerAttack,
}
impl ReleaseOrigin {
    fn inclusive_boundary(self, boundary: u64) -> u64 {
        if boundary != 0 && matches!(self, Self::FirstCallerDecay | Self::FirstCallerAttack) {
            boundary.saturating_add(1)
        } else {
            boundary
        }
    }
}
#[derive(Clone, Copy, Debug)]
struct ReleaseTrajectory {
    at: u64,
    // Zero from full sustain; unfinished attacks carry their current EG level.
    initial_units: u64,
    duration: u64,
    // Windows DirectMusic skips a release subdivision whose remaining span is <= 100 frames.
    minimum_interval: u64,
    first_boundary: u64,
    first_call_end: u64,
    dm_loop_exit: bool,
    minimum_startup: bool,
}
impl ReleaseTrajectory {
    fn attenuation(self, frame: u64) -> f64 {
        Self::attenuation_at(self.at, self.initial_units, self.duration, frame)
    }
    fn attenuation_at(at: u64, initial_units: u64, duration: u64, frame: u64) -> f64 {
        let elapsed = frame.saturating_sub(at).min(duration);
        // Windows DirectMusic truncates the remaining duration after scaling by the
        // current EG distance. Dividing by the original full-sustain duration misses
        // gain-update boundaries when release starts during attack.
        let remaining_units = 1000 - initial_units.min(1000);
        let remaining_frames = (duration * remaining_units / 1000).max(1);
        let units =
            (initial_units + (elapsed * remaining_units).div_ceil(remaining_frames)).min(1000);
        -((units * 9600).div_ceil(1000) as f64) * 0.01
    }
    fn boundary(self, frame: u64, end: u64, small_call: bool) -> u64 {
        self.boundary_with_cause(frame, end, small_call).0
    }
    fn boundary_with_cause(
        self,
        frame: u64,
        end: u64,
        small_call: bool,
    ) -> (u64, ReleaseBoundaryCause) {
        let mut next = end;
        let mut cause = ReleaseBoundaryCause::Scope;
        // Subdivision timing follows the same remaining EG distance as attenuation.
        let duration = if self.dm_loop_exit {
            (self.duration * (1000 - self.initial_units.min(1000)) / 1000).max(1)
        } else {
            self.duration
        };
        let mut divisor = 4;
        let mut interval = (duration / divisor).max(1);
        while self.dm_loop_exit
            && self.at.saturating_add(interval) < frame.saturating_add(self.minimum_interval)
            && divisor > 1
        {
            divisor /= 2;
            interval = (duration / divisor).max(1);
        }
        for (at, owner) in [
            (self.first_boundary, ReleaseBoundaryCause::VirtualFirst),
            (
                if small_call { end } else { self.at + interval },
                if small_call {
                    ReleaseBoundaryCause::Scope
                } else {
                    ReleaseBoundaryCause::Intrinsic
                },
            ),
        ] {
            if at > frame && at >= self.first_call_end {
                // Preserve the original chosen frame. If virtual and intrinsic
                // causes coincide, the intrinsic stage boundary still exists.
                if at < next || (at == next && owner == ReleaseBoundaryCause::Intrinsic) {
                    next = at;
                    cause = owner;
                }
            }
        }
        (next, cause)
    }
}

#[derive(Clone, Copy, Debug)]
struct MinimumReleaseContinuation {
    startup_end: u64,
    caller_end: u64,
    step: u64,
}

#[derive(Clone, Copy, Debug)]
struct OnsetRamp {
    at: u64,
    duration: u32,
    bias: u32,
}
impl OnsetRamp {
    fn level(self, frame: u64) -> f32 {
        let age = frame.saturating_sub(self.at);
        if age >= u64::from(self.duration) {
            return 1.;
        }
        let steps = (age + u64::from(self.bias)) / 4 * 4;
        steps as f32 / self.duration as f32
    }
}

// At 22,050 Hz, attack interpolation uses ceil(50 ms), anchored at note-on
// and capped at the render call end. Musical/control scheduling stays separate.
const DM_ATTACK_SLICE_FRAMES: u64 = 22050_u64.div_ceil(20);

#[derive(Clone, Copy, Debug)]
// Windows DirectMusic full-sustain EG1 attack at 22,050 Hz stereo.
// Endpoint progress is quantized before logarithmic attenuation. These values
// reproduce Windows DirectMusic output, not the inherited C envelope.
struct AttackTrajectory {
    at: u64,
    duration: u64,
}
impl AttackTrajectory {
    fn units(self, frame: u64) -> u64 {
        let index = ((frame.saturating_sub(self.at) * 200) / self.duration).min(200);
        if index == 0 {
            return 1000;
        }
        (-20. * (index as f64 / 200.).log10() / 0.096).ceil() as u64
    }
    fn attenuation(self, frame: u64) -> f64 {
        let index = ((frame.saturating_sub(self.at) * 200) / self.duration).min(200);
        if index == 0 {
            return -100.;
        }
        -((self.units(frame) * 96).div_ceil(10) as f64) * 0.01
    }
}

// Authored decay: remaining EG clock and per-caller subdivision.
// Startup, held sustain and release are planned separately.
#[derive(Clone, Copy, Debug)]
struct DecayTrajectory {
    at: u64,
    units: u64,
    remaining: u64,
}
impl DecayTrajectory {
    fn end(self) -> u64 {
        self.at.saturating_add(self.remaining)
    }
    fn units_at(self, frame: u64) -> u64 {
        let elapsed = frame.saturating_sub(self.at).min(self.remaining);
        (elapsed * self.units / self.remaining.max(1)).min(self.units)
    }
    fn attenuation(self, frame: u64) -> f64 {
        -((self.units_at(frame) * 96).div_ceil(10) as f64) * 0.01
    }
    fn boundary(self, frame: u64, caller_end: u64) -> u64 {
        let mut divisor = 4;
        let mut interval = (self.remaining / divisor).max(1);
        while self.at.saturating_add(interval) < frame.saturating_add(101) && divisor > 1 {
            divisor /= 2;
            interval = (self.remaining / divisor).max(1);
        }
        let candidate = self.at.saturating_add(interval);
        let end = caller_end.min(self.end());
        if candidate > frame {
            end.min(candidate)
        } else {
            end
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TimedControl {
    value: f32,
    frame: u64,
    order: u64,
}

// Live-CC1 source plan; absolute bounds survive MIDI splits.
#[derive(Clone, Copy, Debug)]
struct LivePitchLfoPlan {
    begin: u64,
    end: u64,
    start: f64,
    increment: f64,
    stride: u64,
}

// Exact integer authored timecents only. Sentinel/default and fractional stages
// remain on their existing paths. The conversion is bounded before the cast.
fn dm_eg_frames(timecents: i32) -> Option<u64> {
    if !(-11950..=8000).contains(&timecents) {
        return None;
    }
    let frames = (22050. * 2f64.powf(f64::from(timecents) / 1200.)).floor();
    (frames.is_finite() && frames >= 1. && frames < u64::MAX as f64).then_some(frames as u64)
}

// Analytic positive stages carry their existing attenuation. A zero-decay attack
// instead bridges its emitted amplitude to held sustain at the original endpoint.
#[derive(Clone, Copy, Debug)]
struct OwnedEgCarry {
    attack: Option<AttackTrajectory>,
    decay: Option<DecayTrajectory>,
    bridge: Option<(u64, u64, f64, f64)>,
    zero_basis: bool,
}
impl OwnedEgCarry {
    fn end(self) -> u64 {
        self.bridge.map_or_else(
            || {
                self.decay.map_or_else(
                    || self.attack.map_or(0, |a| a.at.saturating_add(a.duration)),
                    |d| d.end(),
                )
            },
            |b| b.1,
        )
    }
    fn attenuation(self, frame: u64) -> f64 {
        if let Some(a) = self.attack
            && frame < a.at.saturating_add(a.duration)
        {
            return a.attenuation(frame);
        }
        self.decay.map_or(0., |d| d.attenuation(frame))
    }
    fn gain(self, frame: u64, anchor_db: f64) -> f32 {
        if let Some((at, end, from, to)) = self.bridge {
            let t = frame.saturating_sub(at).min(end.saturating_sub(at)) as f64
                / end.saturating_sub(at).max(1) as f64;
            let amplitude = from + (to - from) * t;
            return if from > 0. {
                (amplitude / from) as f32
            } else {
                amplitude as f32
            };
        }
        if self.zero_basis {
            let amplitude = 10f64.powf(self.attenuation(frame) * 0.05);
            if let Some(a) = self.attack
                && frame < a.at.saturating_add(a.duration)
            {
                let initial = 10f64.powf(anchor_db * 0.05);
                return ((amplitude - initial).max(0.) / (1. - initial).max(f64::EPSILON)).min(1.)
                    as f32;
            }
            return amplitude as f32;
        }
        10f64.powf((self.attenuation(frame) - anchor_db) * 0.05) as f32
    }
}

// EG2 sampler plan; musical note-off identity is tracked separately.
#[derive(Clone, Copy, Debug)]
struct Eg2Caller {
    begin: u64,
    end: u64,
    off: u64,
    start: f64,
    target: f64,
    delta_cents: u32,
}
impl Eg2Caller {
    fn pitch_stride(self) -> u64 {
        let duration = self.end - self.begin;
        if self.delta_cents == 0 {
            512
        } else {
            (duration * 8 / u64::from(self.delta_cents))
                .div_ceil(4)
                .saturating_mul(4)
                .clamp(4, 512)
        }
    }
}

#[derive(Debug)]
struct Voice {
    region: Arc<PreparedRegion>,
    preset: Arc<PreparedPreset>,
    font: usize,
    channel: u32,
    key: i32,
    midi_note: u8,
    play_index: u64,
    // Order of the note-off among all voices; None while the note is held.
    off_order: Option<u64>,
    // Render clock of the note-off.
    off_frame: u64,
    // Taken over at the voice limit: full level up to the first frame, silent
    // from the second.
    stolen: Option<(u64, u64)>,
    clock: u64,
    short_loop_consumed: bool,
    scope_end: u64,
    scope_frames: u64,
    release_span_end: u64,
    release_span_cause: ReleaseBoundaryCause,
    release_actual_slices: bool,
    // An immediate startup can retain its endpoint through an interrupted
    // first ramp without opting into the 22050 Hz release clock.
    minimum_release: Option<MinimumReleaseContinuation>,
    release_dm_end: u64,
    release_dm_start: u64,
    release_step_frames: u64,
    release_outer_end: u64,
    release_outer_frames: u64,
    deferred_off: Option<u64>,
    eg2_actual_off: Option<u64>,
    eg2_caller: Option<Eg2Caller>,
    // Bend at the start of the real gain span, independent of later dispatch.
    eg2_span_bend: i32,
    off_previewed: bool,
    pending_decay_off: Option<u64>,
    first_caller_off: Option<u64>,
    release: Option<ReleaseTrajectory>,
    release_target_db: f64,
    dm_sustain_units: Option<u16>,
    dm_decay_duration: Option<u64>,
    dm_eg_owned: bool,
    dm_attack_duration: Option<u64>,
    dm_release_duration: Option<u64>,
    decay_fallback: Option<Envelope>,
    decay_unconsumed_clock: Option<(u32, u32, u64)>,
    decay: Option<DecayTrajectory>,
    decay_target_db: f64,
    decay_carry_db: Option<f64>,
    decay_scope_left: bool,
    decay_carry: Option<OwnedEgCarry>,
    decay_carry_at_db: f64,
    decay_carry_gain: f32,
    decay_span_end: u64,
    dm_short_releases: bool,
    controls: Controls,
    position: f64,
    pitch_input: f64,
    pitch_factor: f64,
    bend_actual: i32,
    bend_from: i32,
    bend_begin: u64,
    bend_end: u64,
    bend_caller_frames: u64,
    bend_forecast: Option<(u64, u64, i32)>,
    gain_db: f32,
    velocity_legacy_db: f32,
    velocity_hundredths_db: i32,
    dm_velocity: bool,
    dm_sampler: bool,
    dm_filter: bool,
    dm_onset: bool,
    lfo_on: u64,
    lfo_target_db: f64,
    lfo_segment_end: u64,
    lfo_rate: f64,
    dm_lfo_windows32: bool,
    eg2_attack_entry: bool,
    eg2_attack_owned: bool,
    eg2_attack_consumed: bool,
    pitch_lfo_cc1_actual: u8,
    pitch_lfo_cc1_initial: u8,
    pitch_lfo_cc1_started: bool,
    pitch_lfo_cc1_from: Option<u8>,
    // Queued CC1 changes for the current caller, sorted by (frame, order).
    // Bounded and allocation-free; callers of <= 256 frames consult only the
    // latest entry.
    pitch_lfo_cc1_forecast: [Option<TimedControl>; 4],
    pitch_lfo_live_owned: bool,
    pitch_lfo_live_plan: Option<LivePitchLfoPlan>,
    pitch_lfo_segment_begin: u64,
    pitch_lfo_segment_end: u64,
    pitch_gain_begin: u64,
    pitch_gain_end: u64,
    pitch_gain_from: [f32; 2],
    pitch_gain_target: [f32; 2],
    pitch_gain_current: [f32; 2],
    pitch_gain_stride: u32,
    onset_planned: bool,
    onset: Option<OnsetRamp>,
    attack: Option<AttackTrajectory>,
    attack_target_db: f64,
    attack_span_end: u64,
    attack_plan_end: u64,
    attack_actual_slices: bool,
    // A logical render span is <= 1102 frames and crosses at most one attack
    // boundary. Two fixed targets avoid allocating during rendering.
    attack_forecast: [[Option<TimedControl>; 4]; 2],
    pan_left: f32,
    pan_right: f32,
    pan_mono: f32,
    dm_coefficients: bool,
    pan_lifecycle_target: [f32; 3],
    pan_target: [f32; 3],
    pan_tail: [f32; 3],
    pan_from: [f32; 3],
    pan_position: u32,
    pan_duration: u32,
    pan_stride: u32,
    pan_bias: u32,
    pan_continuation: u64,
    ramp_raw_current: [f64; 3],
    ramp_raw_target: [f64; 3],
    ramp_raw_from: [f64; 3],
    ramp_raw_tail: [f64; 3],
    loop_start: usize,
    loop_end: usize,
    amp: Envelope,
    modulation: Envelope,
    filter: Lowpass,
    finite_filter: Option<envelope::RoundedFiniteFilter>,
    // Output-stage selection, fixed at voice creation. Controls, pitch and
    // caller clocks keep their own state.
    finite_filter_output_stage: bool,
    mod_lfo: Lfo,
    vib_lfo: Lfo,
}
impl Voice {
    #[allow(clippy::too_many_arguments)]
    fn new(
        region: Arc<PreparedRegion>,
        preset: Arc<PreparedPreset>,
        font: usize,
        channel: u32,
        key: i32,
        velocity: u8,
        play_index: u64,
        controls: Controls,
        global_db: f32,
        rate: f32,
        dm_velocity: bool,
        dm_coefficients: bool,
    ) -> Self {
        // Record the selected architecture before the static coefficient path
        // excludes modulation. Larger-caller LFO behavior follows 32-bit Windows.
        let dm_lfo_windows32 = dm_coefficients;
        // Immediate reduced sustain uses a single Windows DirectMusic EG attenuation.
        // Authored/fractional EG and other routes/rates/layouts keep the C fallback.
        let p = region.amp;
        let exact_release = region
            .dm_release_timecents
            .and_then(dm_eg_frames)
            .filter(|d| *d > 256);
        let exact_attack = region.dm_attack_timecents.and_then(dm_eg_frames);
        let positive_decay = region
            .dm_decay_timecents
            .and_then(dm_eg_frames)
            .filter(|_| p.decay > 0.)
            .filter(|duration| {
                region.dm_sustain_units.is_some_and(|u| {
                    duration
                        .checked_mul(u64::from(u))
                        .is_some_and(|d| d / 1000 > 256)
                })
            });
        // Check authored raw validity separately from generic conversion.
        // Lower-bound integral stages whose generic conversion is zero are accepted
        // here, but that case is not verified against Windows DirectMusic.
        let integral_or_absent = |raw: Option<i32>| {
            raw.is_none_or(|v| {
                v == i32::MIN || (v & 0xffff == 0 && (-12000..=8000).contains(&(v >> 16)))
            })
        };
        let zero_attack = p.attack == 0. && integral_or_absent(region.dm_attack_raw);
        let zero_decay = p.decay == 0. && integral_or_absent(region.dm_decay_raw);
        let stage_absent_or_zero = |raw: Option<i32>| raw.is_none_or(|v| v == i32::MIN);
        let authored_profile = region.dm_decay_connections
            && stage_absent_or_zero(region.dm_delay_raw)
            && stage_absent_or_zero(region.dm_hold_raw)
            && exact_release.is_some()
            && (zero_attack || exact_attack.is_some())
            && (zero_decay || positive_decay.is_some())
            && velocity == 127
            && controls.volume == 1.
            && controls.expression == 1.
            && (controls.pan * 127.).round() == 64.
            && region.pan == 0.
            && region.attenuation == 0.;
        let dm_sustain_units = region.dm_sustain_units.filter(|units| {
            (1..1000).contains(units)
                && region.tune == 0
                && region.keytrack == 100
                && key == region.root
                && controls.pitch == 8192
                && dm_coefficients
                && dm_velocity
                && rate == 22050.
                && region.sample_rate == 22050
                && (p.attack == 0. || authored_profile)
                && p.delay == 0.
                && p.hold == 0.
                && (p.decay == 0. || (authored_profile && positive_decay.is_some()))
                && !region.filter_enabled
                && region.mod_lfo_pitch == 0
                && region.vib_lfo_pitch == 0
                && region.mod_env_pitch == 0
                && region.mod_lfo_volume == 0
                && region.mod_lfo_cc1_volume == 0
        });
        let dm_decay_duration =
            positive_decay.filter(|_| authored_profile && dm_sustain_units.is_some());
        let dm_eg_owned = dm_sustain_units.is_some()
            && authored_profile
            && (p.attack > 0. || dm_decay_duration.is_some());
        let dm_attack_duration = dm_eg_owned.then(|| {
            if p.attack == 0. {
                rate as u64 / 1000
            } else {
                exact_attack.unwrap()
            }
        });
        let dm_release_duration = exact_release.filter(|_| dm_eg_owned);
        let decay_fallback = dm_eg_owned.then(|| Envelope::new(region.amp, true, velocity, rate));
        let mut amplitude_parameters = region.amp;
        if dm_sustain_units.is_some() {
            // The Windows DirectMusic coefficient path applies the EG level exactly once.
            amplitude_parameters.sustain = 1.;
            // The Windows DirectMusic stage applies decay in the combined coefficient.
            // Keep original region parameters and the unused fallback intact.
            if dm_decay_duration.is_some() {
                amplitude_parameters.decay = 0.;
            }
        }
        // Immutable authored profile plus current entry controls. This does not
        // rule out future control events.
        let generator_entry = region.finite_filter_authored
            && dm_velocity
            && dm_coefficients
            && matches!(rate as u32, 22050 | 44100 | 48000)
            && region.sample_rate == rate as u32
            && key == 60
            && region.root == 60
            && region.tune == 0
            && region.keytrack == 100
            && !region.looping
            && region.pan == 0.
            && region.attenuation == 0.
            && region.amp.delay == 0.
            && region.amp.attack == 0.
            && region.amp.hold == 0.
            && region.amp.decay == 0.
            && region.amp.sustain == 1.
            && velocity == 127
            && controls.pan == 64. / 127.
            && controls.expression == 1.
            && controls.modulation == 0.
            && controls.pitch == 8192
            && region
                .samples
                .get(..22)
                .is_some_and(|v| v.iter().all(|x| *x == 0.));
        let finite_filter = if region.filter_enabled && generator_entry {
            region
                .finite_filter_coefficients
                .map(envelope::RoundedFiniteFilter::from_coefficients)
        } else {
            None
        };
        // The Windows DirectMusic coefficient path covers only these envelope,
        // filter and modulation settings; others keep the generic output path.
        let dm_coefficients = dm_coefficients && {
            let p = region.amp;
            p.delay == 0.
                && p.hold == 0.
                && (p.decay == 0. || dm_decay_duration.is_some())
                && (p.sustain == 1. || dm_sustain_units.is_some())
                && (p.attack == 0. || (rate == 22050. && region.sample_rate == 22050))
                && (!region.filter_enabled || finite_filter.is_some())
                && region.mod_lfo_pitch == 0
                && region.vib_lfo_pitch == 0
                && region.mod_env_pitch == 0
                && region.mod_lfo_volume == 0
                && region.mod_lfo_cc1_volume == 0
        };
        // Inspect authored region metadata, not the normalized running EG.
        let finite_filter_output_stage = region.finite_filter_lifecycle_authored
            && finite_filter.is_some()
            && dm_coefficients
            && dm_velocity
            && matches!(rate as u32, 22050 | 44100 | 48000)
            && region.sample_rate == rate as u32
            && region.root == 60
            && key == 60
            && region.tune == 0
            && region.keytrack == 100
            && !region.looping
            && region.pan == 0.
            && region.attenuation == 0.
            && region.amp.delay == 0.
            && region.amp.attack == 0.
            && region.amp.hold == 0.
            && region.amp.decay == 0.
            && region.amp.sustain == 1.
            && region.dm_release_timecents == Some(-1200)
            && region.dm_pitch_lfo.is_none()
            && region.dm_pitch_lfo_count == 0
            && region.mod_lfo_pitch == 0
            && region.vib_lfo_pitch == 0
            && region.mod_env_pitch == 0
            && region.mod_lfo_volume == 0
            && region.mod_lfo_cc1_volume == 0
            && velocity == 127
            && controls.finite_filter_static_controls()
            && region
                .samples
                .get(..22)
                .is_some_and(|v| v.iter().all(|x| *x == 0.));
        let mut out = Self {
            clock: 0,
            short_loop_consumed: false,
            scope_end: 0,
            scope_frames: 0,
            release_span_end: 0,
            release_span_cause: ReleaseBoundaryCause::Scope,
            release_actual_slices: false,
            minimum_release: None,
            release_dm_end: 0,
            release_dm_start: 0,
            release_step_frames: 1103,
            release_outer_end: 0,
            release_outer_frames: 0,
            deferred_off: None,
            eg2_actual_off: None,
            eg2_caller: None,
            eg2_span_bend: controls.pitch,
            off_previewed: false,
            pending_decay_off: None,
            first_caller_off: None,
            release: None,
            release_target_db: 0.,
            dm_sustain_units,
            dm_decay_duration,
            dm_eg_owned,
            dm_attack_duration,
            dm_release_duration,
            decay_fallback,
            decay_unconsumed_clock: None,
            decay: None,
            decay_target_db: 0.,
            decay_carry_db: None,
            decay_scope_left: false,
            decay_carry: None,
            decay_carry_at_db: 0.,
            decay_carry_gain: 1.,
            decay_span_end: 0,
            dm_short_releases: true,
            controls,
            position: 0.,
            pitch_input: 0.,
            pitch_factor: 0.,
            bend_actual: controls.pitch,
            bend_from: controls.pitch,
            bend_begin: 0,
            bend_end: 0,
            bend_caller_frames: 0,
            bend_forecast: None,
            // Host volume stays linear outside Windows DirectMusic coefficient quantization.
            gain_db: global_db
                - if dm_coefficients {
                    0.
                } else {
                    region.attenuation
                },
            velocity_legacy_db: decibels(1. / (f32::from(velocity) / 127.)),
            velocity_hundredths_db: controller_hundredths_db(f32::from(velocity) / 127.),
            dm_velocity,
            dm_sampler: true,
            dm_filter: true,
            dm_onset: true,
            lfo_on: 0,
            lfo_target_db: 0.,
            lfo_segment_end: 0,
            lfo_rate: f64::from(rate),
            dm_lfo_windows32,
            eg2_attack_entry: region.dm_eg2_attack_authored && dm_lfo_windows32 && dm_velocity,
            eg2_attack_owned: false,
            eg2_attack_consumed: false,
            pitch_lfo_cc1_actual: (controls.modulation * 127.).round() as u8,
            pitch_lfo_cc1_initial: (controls.modulation * 127.).round() as u8,
            pitch_lfo_cc1_started: false,
            pitch_lfo_cc1_from: None,
            pitch_lfo_cc1_forecast: [None; 4],
            pitch_lfo_live_owned: false,
            pitch_lfo_live_plan: None,
            pitch_lfo_segment_begin: 0,
            pitch_lfo_segment_end: 0,
            pitch_gain_begin: 0,
            pitch_gain_end: 0,
            pitch_gain_from: [0.; 2],
            pitch_gain_target: [0.; 2],
            pitch_gain_current: [0.; 2],
            pitch_gain_stride: 4,
            onset_planned: false,
            onset: None,
            attack: None,
            attack_target_db: 0.,
            attack_span_end: 0,
            attack_plan_end: 0,
            attack_actual_slices: false,
            attack_forecast: [[None; 4]; 2],
            pan_left: 0.,
            pan_right: 0.,
            pan_mono: 0.,
            dm_coefficients,
            pan_lifecycle_target: [0.; 3],
            pan_target: [0.; 3],
            pan_tail: [0.; 3],
            pan_from: [0.; 3],
            pan_position: 0,
            pan_duration: 1,
            pan_stride: 4,
            pan_bias: 0,
            pan_continuation: 0,
            ramp_raw_current: [0.; 3],
            ramp_raw_target: [0.; 3],
            ramp_raw_from: [0.; 3],
            ramp_raw_tail: [0.; 3],
            loop_start: if region.looping { region.loop_start } else { 0 },
            loop_end: if region.looping { region.loop_end } else { 0 },
            amp: Envelope::new(amplitude_parameters, true, velocity, rate),
            modulation: Envelope::new(region.modulation, false, velocity, rate),
            filter: Lowpass::new(hertz(region.filter_cutoff as f32) / rate, region.filter_q),
            finite_filter,
            finite_filter_output_stage,
            mod_lfo: Lfo::new(region.mod_lfo_delay, region.mod_lfo_frequency, rate),
            vib_lfo: Lfo::new(region.vib_lfo_delay, region.vib_lfo_frequency, rate),
            region,
            preset,
            font,
            channel,
            key,
            midi_note: key as u8,
            play_index,
            off_order: None,
            off_frame: 0,
            stolen: None,
        };
        out.set_controls(controls);
        out.snap_pan();
        out.set_pitch(controls.pitch, rate);
        out
    }
    // Stereo 22,050 Hz amplitude LFO. The 32-bit Windows even-caller subset
    // uses an immediate/full-sustain envelope, no authored delay/filter/pitch
    // modulation and at most 1024 caller frames. Other profiles use the
    // generic path.
    fn has_dm_lfo(&self) -> bool {
        self.dm_velocity
            && self.lfo_rate == 22050.
            && (self.scope_frames <= 256
                || (self.scope_frames <= 1024
                    && self.dm_lfo_windows32
                    && self.bend_caller_frames > 0
                    && self.bend_caller_frames <= 1024
                    && self.bend_caller_frames.is_multiple_of(2)
                    && self.region.dm_lfo_delay.is_none()
                    && self.amp.parameters.attack == 0.
                    && self.amp.parameters.delay == 0.
                    && self.amp.parameters.hold == 0.
                    && self.amp.parameters.decay == 0.
                    && self.amp.parameters.sustain == 1.
                    && !self.region.filter_enabled))
            && (self.region.mod_lfo_volume != 0 || self.region.mod_lfo_cc1_volume != 0)
            && self.region.mod_lfo_pitch == 0
            && self.region.vib_lfo_pitch == 0
            && self.region.mod_env_pitch == 0
    }
    fn plan_lfo_segment(&mut self) {
        self.lfo_segment_end = self.scope_end;
        if self.has_dm_lfo() && self.scope_frames > 256 {
            let frequency = self
                .region
                .dm_lfo_frequency
                .map_or(5., |c| 8.175798915643707 * 2f64.powf(f64::from(c) / 1200.));
            let step = (frequency * 16777216. / self.lfo_rate).floor().min(7600.) as u64;
            let duration = 2097152u64.checked_div(step).unwrap_or(u64::MAX).max(1);
            self.lfo_segment_end = self.scope_end.min(self.clock.saturating_add(duration));
            let startup_end = self.lfo_on.saturating_add(22);
            if self.clock < startup_end {
                self.lfo_segment_end = self.lfo_segment_end.min(startup_end);
            }
            self.pan_duration = self.lfo_segment_end.saturating_sub(self.clock).max(1) as u32;
        }
    }
    fn segmented_lfo(&self) -> bool {
        self.has_dm_lfo() && self.scope_frames > 256
    }
    // Windows DirectMusic DC slope joins establish an eighth-cycle limit;
    // startup/caller boundaries restart interpolation, never oscillator phase.
    fn next_lfo_end(&self, at: u64) -> u64 {
        let frequency = self
            .region
            .dm_lfo_frequency
            .map_or(5., |c| 8.175798915643707 * 2f64.powf(f64::from(c) / 1200.));
        let step = (frequency * 16777216. / self.lfo_rate).floor().min(7600.) as u64;
        let duration = 2097152u64.checked_div(step).unwrap_or(u64::MAX).max(1);
        let end = self.scope_end.min(at.saturating_add(duration));
        if at < self.lfo_on.saturating_add(22) {
            end.min(self.lfo_on.saturating_add(22))
        } else {
            end
        }
    }
    // Pitch-LFO route. Caller/depth/release restrictions follow the existing
    // trajectory domains, not a per-depth lookup.
    fn fixed_pitch_lfo_profile(&self) -> bool {
        let Some(c) = self.region.dm_pitch_lfo else {
            return false;
        };
        // Scope follows immutable authored stages, before any other normalization.
        let p = self.region.amp;
        let (frequency, delay) = if c.source == 1 {
            (self.region.dm_lfo_frequency, self.region.dm_lfo_delay)
        } else {
            (self.region.dm_vib_frequency, self.region.dm_vib_delay)
        };
        self.region.dm_pitch_lfo_count == 1
            && matches!(c.source, 1 | 9)
            && matches!(c.control, 0 | 0x81)
            && c.destination == 3
            && c.transform == 0
            && c.scale & 0xffff == 0
            && (-1200..=1200).contains(&(c.scale >> 16))
            && c.scale != 0
            && frequency.is_none_or(|f| f == 0)
            && delay.is_none()
            && self.dm_lfo_windows32
            && self.dm_sampler
            && self.dm_onset
            && self.lfo_rate == 22050.
            && self.region.sample_rate == 22050
            && self.region.tune == 0
            && self.region.keytrack == 100
            && self.key == self.region.root
            && self.controls.pitch == 8192
            && self.bend_actual == 8192
            && self.bend_caller_frames > 0
            && self.bend_caller_frames <= 1024
            && self.bend_caller_frames.is_multiple_of(2)
            && !self.region.looping
            && !self.region.filter_enabled
            && self.region.mod_env_pitch == 0
            && self.region.mod_lfo_volume == 0
            && self.region.mod_lfo_cc1_volume == 0
            && p.attack == 0.
            && p.delay == 0.
            && p.hold == 0.
            && p.decay == 0.
            && p.sustain == 1.
            && p.dm_release.is_finite()
            && p.dm_release > 0.
    }
    fn live_pitch_lfo_profile(&self) -> bool {
        self.fixed_pitch_lfo_profile()
            && self.dm_lfo_windows32
            && self
                .region
                .dm_pitch_lfo
                .is_some_and(|c| c.source == 1 && c.control == 0x81)
    }
    fn live_pitch_lfo_preview_end(&self) -> Option<u64> {
        // Larger callers forecast the whole caller; each eighth-cycle
        // segment then targets the CC1 byte in force at its own end.
        let end = if self.bend_caller_frames > 256 {
            self.bend_end
        } else {
            self.fixed_pitch_lfo_bounds().1
        };
        (self.live_pitch_lfo_profile() && self.clock < end).then_some(end)
    }
    fn live_pitch_lfo_selected(&self) -> bool {
        self.live_pitch_lfo_profile() && (self.pitch_lfo_live_owned || self.cc1_forecast_changes())
    }
    /// Latest queued CC1 change (the only entry consulted by callers <=256).
    fn latest_cc1_forecast(&self) -> Option<TimedControl> {
        self.pitch_lfo_cc1_forecast.iter().flatten().last().copied()
    }
    fn queue_cc1_forecast(&mut self, control: TimedControl) {
        let key = (control.frame, control.order);
        let slots = &mut self.pitch_lfo_cc1_forecast;
        if let Some(slot) = slots
            .iter_mut()
            .flatten()
            .find(|c| (c.frame, c.order) == key)
        {
            *slot = control;
            return;
        }
        let len = slots.iter().flatten().count();
        let at = slots[..len]
            .iter()
            .flatten()
            .position(|c| (c.frame, c.order) > key)
            .unwrap_or(len);
        if len == slots.len() {
            // Full: keep the latest queued change.
            if at < len {
                return;
            }
            slots.copy_within(1.., 0);
            slots[len - 1] = Some(control);
            return;
        }
        slots.copy_within(at..len, at + 1);
        slots[at] = Some(control);
    }
    /// CC1 byte in force at end: the last queued change at or before it.
    fn cc1_forecast_at(&self, end: u64) -> u8 {
        let byte = |c: TimedControl| (c.value * 127.).round() as u8;
        if self.bend_caller_frames <= 256 {
            return self
                .latest_cc1_forecast()
                .filter(|c| c.frame <= end)
                .map_or(self.pitch_lfo_cc1_actual, byte);
        }
        self.pitch_lfo_cc1_forecast
            .iter()
            .flatten()
            .rfind(|c| c.frame <= end)
            .map_or(self.pitch_lfo_cc1_actual, |c| byte(*c))
    }
    fn cc1_forecast_changes(&self) -> bool {
        let from = self.pitch_lfo_cc1_from.unwrap_or(self.pitch_lfo_cc1_actual);
        let byte = |c: &TimedControl| (c.value * 127.).round() as u8;
        if self.bend_caller_frames <= 256 {
            return self
                .latest_cc1_forecast()
                .is_some_and(|c| c.frame <= self.fixed_pitch_lfo_bounds().1 && byte(&c) != from);
        }
        self.pitch_lfo_cc1_forecast
            .iter()
            .flatten()
            .any(|c| c.frame <= self.bend_end && byte(c) != from)
    }
    fn has_fixed_pitch_lfo(&self) -> bool {
        if !self.fixed_pitch_lfo_profile() {
            return false;
        }
        let c = self.region.dm_pitch_lfo.expect("pitch LFO route present");
        // Old constant histories and other profiles keep their exact eligibility.
        c.control == 0
            || (self.pitch_lfo_cc1_actual == self.pitch_lfo_cc1_initial
                && self.pitch_lfo_cc1_actual == (self.controls.modulation * 127.).round() as u8)
            || self.live_pitch_lfo_selected()
    }
    fn fixed_pitch_lfo_cents(&self, frame: u64) -> i32 {
        self.fixed_pitch_lfo_cents_at_control(frame, self.pitch_lfo_cc1_actual)
    }
    fn fixed_pitch_lfo_cents_at_control(&self, frame: u64, cc1: u8) -> i32 {
        let c = self.region.dm_pitch_lfo.expect("pitch LFO route present");
        let frequency = if c.source == 1 {
            self.region.dm_lfo_frequency
        } else {
            self.region.dm_vib_frequency
        };
        let step = if frequency.is_some() { 6220 } else { 3804 };
        let elapsed = frame.saturating_sub(self.lfo_on);
        let index = (elapsed.wrapping_mul(step) >> 16) & 255;
        let percent = (100. * (index as f64 * std::f64::consts::TAU / 256.).sin()).trunc() as i32;
        let mut depth = c.scale >> 16;
        if c.control == 0x81 {
            depth = depth * i32::from(cc1) / 127;
        }
        percent * depth / 100
    }
    fn fixed_pitch_lfo_caller_bounds(&self) -> (u64, u64) {
        let startup_end = self.lfo_on.saturating_add(22);
        if self.bend_caller_frames > 256 {
            // Larger callers use the Windows DirectMusic eighth-LFO-cycle
            // interpolation segments (as for the amplitude LFO), from
            // the caller start, with the 22-frame startup boundary.
            let c = self.region.dm_pitch_lfo.expect("pitch LFO route present");
            let frequency = if c.source == 1 {
                self.region.dm_lfo_frequency
            } else {
                self.region.dm_vib_frequency
            };
            let step: u64 = if frequency.is_some() { 6220 } else { 3804 };
            let eighth = (2_097_152 / step).max(1);
            let mut begin = self.bend_begin;
            // Bounded: at most 1024/eighth + 2 segments per caller.
            while begin < self.bend_end {
                let mut end = self.bend_end.min(begin + eighth);
                if begin < startup_end {
                    end = end.min(startup_end);
                }
                if self.clock < end {
                    return (begin, end);
                }
                begin = end;
            }
            return (self.bend_end, self.bend_end);
        }
        let begin = if self.bend_begin < startup_end && self.clock >= startup_end {
            startup_end
        } else {
            self.bend_begin
        };
        let end = if begin < startup_end {
            self.bend_end.min(startup_end)
        } else {
            self.bend_end
        };
        (begin, end)
    }
    // Intrinsic stage boundaries come from the release planner.
    // Virtual first-boundary and scratch joins do not reset pitch age/horizon.
    fn plan_fixed_pitch_lfo_segment(&mut self) {
        if !self.fixed_pitch_gain_eligible() {
            self.pitch_lfo_segment_end = 0;
            return;
        }
        let (caller_begin, caller_end) = self.fixed_pitch_lfo_caller_bounds();
        // The first release boundary (off + off-caller length, next caller only)
        // also ends a pitch-LFO segment; scratch joins do not.
        let end = if matches!(
            self.release_span_cause,
            ReleaseBoundaryCause::Intrinsic | ReleaseBoundaryCause::VirtualFirst
        ) && self.release_span_end > self.clock
        {
            caller_end.min(self.release_span_end)
        } else {
            caller_end
        };
        let begin = if self.pitch_lfo_segment_end == 0 {
            caller_begin
        } else if self.clock >= self.pitch_lfo_segment_end {
            self.clock.max(caller_begin)
        } else {
            self.pitch_lfo_segment_begin.max(caller_begin)
        };
        self.pitch_lfo_segment_begin = begin;
        self.pitch_lfo_segment_end = end;
    }
    fn fixed_pitch_lfo_bounds(&self) -> (u64, u64) {
        if self.pitch_lfo_segment_end > self.clock {
            (self.pitch_lfo_segment_begin, self.pitch_lfo_segment_end)
        } else {
            self.fixed_pitch_lfo_caller_bounds()
        }
    }
    fn fixed_pitch_lfo_plan(&mut self) -> Option<(f64, f64, u64, u64)> {
        if !self.has_fixed_pitch_lfo() {
            return None;
        }
        let (begin, end) = self.fixed_pitch_lfo_bounds();
        let live = self.live_pitch_lfo_selected();
        if live
            && let Some(plan) = self.pitch_lfo_live_plan
            && plan.begin == begin
            && plan.end == end
            && self.clock < end
        {
            return Some((plan.start, plan.increment, plan.stride, plan.begin));
        }
        let duration = end.saturating_sub(begin).max(1);
        let (from, to) = if live {
            let from_cc1 = if begin == self.bend_begin {
                self.pitch_lfo_cc1_from.unwrap_or(self.pitch_lfo_cc1_actual)
            } else {
                self.pitch_lfo_cc1_actual
            };
            let target_cc1 = self.cc1_forecast_at(end);
            (
                self.fixed_pitch_lfo_cents_at_control(begin, from_cc1),
                self.fixed_pitch_lfo_cents_at_control(end, target_cc1),
            )
        } else {
            (
                self.fixed_pitch_lfo_cents(begin),
                self.fixed_pitch_lfo_cents(end),
            )
        };
        let start = Self::quantized_pitch(f64::from(from));
        let target = Self::quantized_pitch(f64::from(to));
        let delta = from.abs_diff(to);
        let mut stride = if delta == 0 {
            512
        } else {
            (duration * 8 / u64::from(delta))
                .div_ceil(4)
                .saturating_mul(4)
                .clamp(4, 512)
        };
        // The startup envelope and source clock use their minimum common grain.
        if begin < self.lfo_on.saturating_add(22) && end == self.lfo_on.saturating_add(22) {
            stride = stride.min(4);
        }
        stride = stride.min(u64::from(self.pan_stride));
        let increment = if delta == 0 {
            0.
        } else {
            ((target - start) * stride as f64 / duration as f64 * 1048576.).round_ties_even()
                / 1048576.
        };
        if live {
            self.pitch_lfo_live_owned = true;
            self.pitch_lfo_live_plan = Some(LivePitchLfoPlan {
                begin,
                end,
                start,
                increment,
                stride,
            });
        }
        Some((start, increment, stride, begin))
    }
    // Gain is planned separately. The generic pan state remains untouched
    // because the pitch-LFO plan consumes its grain and internal release age.
    fn fixed_pitch_gain_eligible(&self) -> bool {
        self.release.is_some()
            && self.dm_velocity
            && self.has_fixed_pitch_lfo()
            && self.region.dm_pitch_lfo.is_some_and(|c| {
                c.control == 0 || (c.scale >> 16) * i32::from(self.pitch_lfo_cc1_actual) / 127 != 0
            })
    }
    fn fixed_pitch_gain_target(&self, frame: u64) -> [f32; 2] {
        let position =
            ((self.controls.pan * 127.).round() + (self.region.pan * 128.).trunc()).clamp(0., 127.);
        let attenuation = f64::from(self.controls.gain_hundredths_db + self.velocity_hundredths_db)
            / 100.
            + self.release.map_or(0., |r| r.attenuation(frame))
            - f64::from(self.region.attenuation_tenths) / 10.;
        let coefficient = |amount: Option<f32>| {
            let pan_db = amount.map_or(0., |amount| {
                if amount <= 0. {
                    -25.
                } else {
                    (10. * (f64::from(amount) / 127.).log10()).max(-25.)
                }
            });
            let tenths = ((pan_db + attenuation) * 10.).trunc();
            (4095. * 10f64.powf(tenths / 200.)).floor() as f32 / 4096.
        };
        if let Some(channel) = self.fixed_output_channel() {
            let mut out = [0.; 2];
            out[channel] = coefficient(None);
            out
        } else {
            [
                coefficient(Some(127. - position)),
                coefficient(Some(position)),
            ]
        }
    }
    fn plan_fixed_pitch_gain(&mut self, pitch_stride: u64) {
        if !self.fixed_pitch_gain_eligible() {
            self.pitch_gain_end = 0;
            return;
        }
        let release = self.release.expect("eligible release");
        // The first release boundary (off + off-caller length) ends a gain span here,
        // as do intrinsic quarter/half/end and caller/state horizons.
        // Larger-caller pitch-LFO voices end each gain span at the
        // eighth-cycle release slice, like their pitch segments.
        let horizon = if self.bend_caller_frames > 256
            && self.release_actual_slices
            && self.release_dm_end > self.clock
        {
            self.scope_end.min(self.release_dm_end)
        } else {
            self.scope_end
        };
        let end = release.boundary(self.clock, horizon, self.scope_frames <= 8);
        if self.pitch_gain_end == end && end > self.clock {
            return;
        }
        self.pitch_gain_from = if self.pitch_gain_end == 0 {
            self.fixed_pitch_gain_target(self.clock)
        } else if self.clock >= self.pitch_gain_end {
            self.pitch_gain_target
        } else {
            self.pitch_gain_current
        };
        self.pitch_gain_begin = self.clock;
        self.pitch_gain_end = end;
        self.pitch_gain_target = self.fixed_pitch_gain_target(end);
        // Windows DirectMusic derives the shared grain from the release attenuation
        // change in hundredths of a dB, not from quantized pan coefficient ratios.
        let largest_delta = ((release.attenuation(end) - release.attenuation(self.clock)).abs()
            * 100.)
            .round() as u32
            / 2;
        let duration = end
            .saturating_sub(self.clock)
            .max(1)
            .min(u64::from(u32::MAX)) as u32;
        let frames = duration
            .saturating_mul(8)
            .checked_div(largest_delta)
            .unwrap_or(512);
        self.pitch_gain_stride =
            (((frames.min(512) + 3) & !3).clamp(4, 512)).min(pitch_stride as u32);
    }
    fn fixed_pitch_gain_at(&mut self, frame: u64) -> Option<[f32; 2]> {
        if self.pitch_gain_end == 0 {
            return None;
        }
        let duration = self
            .pitch_gain_end
            .saturating_sub(self.pitch_gain_begin)
            .max(1);
        let bias = if duration <= 8 { 0 } else { self.pan_bias };
        let elapsed = frame.saturating_sub(self.pitch_gain_begin) + 1 + u64::from(bias);
        let stride = u64::from(self.pitch_gain_stride);
        let steps = elapsed / stride * stride;
        let phase = steps as f32 / duration as f32;
        for ch in 0..2 {
            self.pitch_gain_current[ch] = self.pitch_gain_from[ch]
                + (self.pitch_gain_target[ch] - self.pitch_gain_from[ch]) * phase;
        }
        Some(self.pitch_gain_current)
    }
    fn lfo_start(&self) -> u64 {
        self.lfo_on
            .saturating_add(self.region.dm_lfo_delay.map_or(0, |c| {
                if c <= -32768 {
                    0
                } else {
                    (2f64.powf(f64::from(c) / 1200.) * self.lfo_rate) as u64
                }
            }))
    }
    fn dm_lfo_db(&self, frame: u64) -> f64 {
        if self.clock < self.lfo_start() {
            return 0.;
        }
        // The Windows DirectMusic default 5 Hz differs from an explicitly authored
        // zero (8.1758 Hz). The LFO uses a 24-bit accumulator and a 22,050 Hz
        // phase-step ceiling; do not generalize the ceiling to other rates.
        let frequency = self
            .region
            .dm_lfo_frequency
            .map_or(5., |c| 8.175798915643707 * 2f64.powf(f64::from(c) / 1200.));
        let step = (frequency * 16777216. / self.lfo_rate).floor().min(7600.) as u64;
        let elapsed = frame.saturating_sub(self.lfo_start());
        let index = (elapsed.wrapping_mul(step) >> 16) & 255;
        // The 256-bin sine table is truncated to integer percent before scaling.
        let level = (100. * (index as f64 * std::f64::consts::TAU / 256.).sin()).trunc();
        // Windows DirectMusic truncates CC1 depth in hundredths first, then the signed
        // oscillator contribution; combining either step changes rounding.
        let cc = (self.controls.modulation * 127.).round() as i32;
        let depth =
            self.region.mod_lfo_volume * 10 + self.region.mod_lfo_cc1_volume * 10 * cc / 127;
        (level * f64::from(depth) / 100.).trunc() / 100.
    }
    // Fixed root/unity profile at 44,100 Hz. Current dispatch and cached controller
    // state must both match; interrupted trajectories are handled separately.
    fn source44100_profile(&self, rate: u32) -> bool {
        self.region.sample_rate == 44100
            && rate == 44100
            && self.key == self.region.root
            && self.region.tune == 0
            && self.region.keytrack == 100
            && self.controls.pitch == 8192
            && self.bend_actual == 8192
    }
    fn minimum_startup_source(&self, rate: u32) -> bool {
        self.region.sample_rate == 22050 || self.source44100_profile(rate)
    }
    fn dm_release_slice_frames(&self) -> u64 {
        // A larger-caller pitch-LFO voice forecasts its off only
        // within the eighth-LFO-cycle segment that contains it.
        if self.bend_caller_frames > 256 && self.has_fixed_pitch_lfo() {
            let frequency = self.region.dm_pitch_lfo.and_then(|c| {
                if c.source == 1 {
                    self.region.dm_lfo_frequency
                } else {
                    self.region.dm_vib_frequency
                }
            });
            let step: u64 = if frequency.is_some() { 6220 } else { 3804 };
            return (2_097_152 / step).max(1);
        }
        if self.region.sample_rate == 44100 && self.minimum_startup_source(self.lfo_rate as u32) {
            (self.lfo_rate as u64).div_ceil(20)
        } else {
            1103
        }
    }
    fn higher_minimum_startup(&self) -> bool {
        self.attack_actual_slices
            && self.amp.parameters.attack == 0.
            && self.minimum_startup_source(self.lfo_rate as u32)
            && matches!(self.lfo_rate as u32, 44100 | 48000)
    }
    fn minimum_startup_release(&self) -> bool {
        self.release.is_some_and(|r| r.minimum_startup)
    }
    fn current_forecast_span_end(&self) -> u64 {
        if self.segmented_lfo() {
            return self.lfo_segment_end;
        }
        if (self.release_actual_slices || self.minimum_startup_release()) && self.release.is_some()
        {
            self.release_span_end
        } else if self.release_actual_slices && self.deferred_off.is_some() {
            self.release_dm_end
        } else {
            self.attack_span_end
        }
    }
    fn next_release_end(&self, at: u64) -> u64 {
        let limit = if let Some(minimum) = self.minimum_release {
            if at < minimum.startup_end {
                minimum.startup_end.min(minimum.caller_end)
            } else if minimum.step > 0 {
                at.saturating_add(minimum.step).min(minimum.caller_end)
            } else {
                minimum.caller_end
            }
        } else if self.minimum_startup_release() {
            self.scope_end
        } else {
            at.saturating_add(self.release_step_frames)
                .min(self.release_outer_end)
        };
        self.release
            .map_or(limit, |r| r.boundary(at, limit, self.scope_frames <= 8))
    }
    fn attack_forecast_end(&self) -> Option<u64> {
        if self.segmented_lfo() {
            return Some(self.next_lfo_end(self.lfo_segment_end.max(self.clock)));
        }
        if (self.release_actual_slices || self.minimum_startup_release())
            && (self.release.is_some() || self.deferred_off.is_some())
        {
            return Some(self.next_release_end(self.current_forecast_span_end().max(self.clock)));
        }
        if !self.attack_actual_slices || self.release.is_some() {
            return None;
        }
        let attack = self.attack?;
        if self.amp.parameters.attack == 0. {
            return Some(self.attack_plan_end);
        }
        Some(
            self.attack_span_end
                .saturating_add(DM_ATTACK_SLICE_FRAMES)
                .min(self.attack_plan_end)
                .min(attack.at.saturating_add(attack.duration)),
        )
    }
    fn set_controls(&mut self, controls: Controls) {
        if self.dm_eg_owned && !self.decay_controls_eligible(controls) {
            if self.clock == self.lfo_on {
                self.restore_unconsumed_decay();
            } else {
                self.carry_decay_level();
            }
        }
        // Outer-caller previews can include controls after this LFO endpoint.
        // The segment uses actual state plus its own timed forecast in render.
        if self.segmented_lfo() {
            return;
        }
        // Generic previews target logical spans. This attack uses exact-frame
        // forecasts refreshed immediately before rendering its own slice.
        if (self.decay.is_some() && self.release.is_none())
            || (self.attack_actual_slices && self.attack.is_some() && self.release.is_none())
            || ((self.release_actual_slices || self.minimum_startup_release())
                && (self.release.is_some() || self.deferred_off.is_some()))
        {
            return;
        }
        self.set_controls_inner(controls);
    }
    fn refresh_attack_controls(&mut self, mut controls: Controls) {
        if !((self.attack_actual_slices && self.attack.is_some() && self.release.is_none())
            || ((self.release_actual_slices || self.minimum_startup_release())
                && (self.release.is_some() || self.deferred_off.is_some())))
        {
            return;
        }
        controls = self.forecast_controls(controls, self.current_forecast_span_end());
        self.set_controls_inner(controls);
    }
    fn forecast_controls(&self, mut controls: Controls, end: u64) -> Controls {
        for (i, cc) in [1, 7, 10, 11].into_iter().enumerate() {
            if let Some(c) = self
                .attack_forecast
                .iter()
                .filter_map(|slot| slot[i])
                .filter(|c| c.frame <= end)
                .max_by_key(|c| (c.frame, c.order))
            {
                match cc {
                    1 => controls.modulation = c.value,
                    7 => controls.volume = c.value,
                    10 => controls.pan = c.value,
                    11 => controls.expression = c.value,
                    _ => {}
                }
            }
        }
        controls.update_gain();
        controls
    }
    fn sustain_units(&self) -> u64 {
        u64::from(self.dm_sustain_units.unwrap_or(0))
    }
    fn held_sustain_db(&self) -> f64 {
        if let Some(carried) = self.decay_carry_db {
            return carried;
        }
        if self.release.is_none() && self.attack.is_none() && self.decay.is_none() {
            -((self.sustain_units() * 96).div_ceil(10) as f64) * 0.01
        } else {
            0.
        }
    }
    // Fixed placement uses the same no-pan coefficient at every stage.
    // Limited to the supported architecture/rate/layout and authored profile.
    fn fixed_output_channel(&self) -> Option<usize> {
        if self.dm_coefficients
            && self.lfo_rate == 22050.
            && self.region.sample_rate == 22050
            && self.key == self.region.root
        {
            self.region.fixed_output_channel
        } else {
            None
        }
    }
    fn fixed_output<T: Copy + Default>(&self, values: [T; 3]) -> [T; 3] {
        let Some(channel) = self.fixed_output_channel() else {
            return values;
        };
        let mut out = [T::default(); 3];
        out[channel] = values[2];
        out[2] = values[2];
        out
    }
    fn set_controls_inner(&mut self, controls: Controls) {
        if self.dm_eg_owned && !self.decay_controls_eligible(controls) {
            if self.clock == self.lfo_on {
                self.restore_unconsumed_decay();
            } else {
                self.carry_decay_level();
            }
        }
        self.controls = controls;
        self.lfo_target_db = if self.has_dm_lfo() {
            self.dm_lfo_db(if self.lfo_segment_end > self.clock {
                self.lfo_segment_end
            } else {
                self.scope_end
            })
        } else {
            0.
        };
        let position =
            ((controls.pan * 127.).round() + (self.region.pan * 128.).trunc()).clamp(0., 127.);
        // Note velocity contributes hundredths of a dB before
        // pan/controller output-coefficient rounding, just like CC7/CC11.
        let velocity_db = if self.dm_velocity {
            self.velocity_hundredths_db
        } else {
            0
        };
        let gain_db = controls.gain_hundredths_db + velocity_db;
        let attenuation = f64::from(gain_db) / 100.
            + self.release_target_db
            + self.attack_target_db
            + self.decay_target_db
            + self.held_sustain_db()
            + self.lfo_target_db;
        let legacy_coefficient = |amount: Option<f32>| {
            let pan_db = amount.map_or(0., |a| {
                if a <= 0. {
                    -25.
                } else {
                    (10. * (f64::from(a) / 127.).log10()).max(-25.)
                }
            });
            gain(
                (if self.has_dm_lfo() {
                    ((pan_db + attenuation) * 10.).trunc().min(0.)
                } else {
                    ((pan_db + attenuation) * 10.).trunc()
                } * 0.1) as f32,
            )
        };
        self.pan_lifecycle_target = [
            legacy_coefficient(Some(127. - position)),
            legacy_coefficient(Some(position)),
            legacy_coefficient(None),
        ];
        self.pan_lifecycle_target = self.fixed_output(self.pan_lifecycle_target);
        self.pan_target = if self.dm_coefficients {
            let coefficient = |amount: Option<f32>| {
                let pan_db = amount.map_or(0., |a| {
                    if a <= 0. {
                        -25.
                    } else {
                        (10. * (f64::from(a) / 127.).log10()).max(-25.)
                    }
                });
                let tenths = ((pan_db + attenuation
                    - f64::from(self.region.attenuation_tenths) / 10.)
                    * 10.)
                    .trunc();
                (4095. * 10f64.powf(tenths / 200.)).floor() as f32 / 4096.
            };
            [
                coefficient(Some(127. - position)),
                coefficient(Some(position)),
                coefficient(None),
            ]
        } else {
            self.pan_lifecycle_target
        };
        self.pan_target = self.fixed_output(self.pan_target);
        // The interpolation clock uses attenuation before final 0.1 dB coefficient
        // rounding. Windows DirectMusic also truncates pan attenuation to hundredths
        // here; keep the separate output coefficient calculation above.
        let ramp_db = f64::from(gain_db) * 0.01
            + self.release_target_db
            + self.attack_target_db
            + self.decay_target_db
            + self.held_sustain_db()
            + self.lfo_target_db;
        let raw = |amount: Option<f32>| {
            let pan_db = amount.map_or(0., |a| {
                if a <= 0. {
                    -25.
                } else {
                    (10. * (f64::from(a) / 127.).log10()).max(-25.)
                }
            });
            if ramp_db <= -100. {
                0.
            } else {
                10f64.powf(((pan_db * 100.).trunc() * 0.01 + ramp_db) * 0.05)
            }
        };
        self.ramp_raw_target =
            self.fixed_output([raw(Some(127. - position)), raw(Some(position)), raw(None)]);
        self.update_pan_stride();
    }
    fn snap_pan(&mut self) {
        [self.pan_left, self.pan_right, self.pan_mono] = self.pan_target;
        self.pan_from = self.pan_target;
        self.ramp_raw_current = self.ramp_raw_target;
        self.ramp_raw_from = self.ramp_raw_target;
    }
    fn begin_pan(
        &mut self,
        frames: u64,
        rate: f32,
        bias: u32,
        continuation: u64,
        caller_frames: u64,
        caller_end: u64,
    ) {
        if self.dm_eg_owned && self.clock == self.lfo_on {
            self.decay_unconsumed_clock = Some((
                frames.min((rate as u64 / 20).max(1)).max(1) as u32,
                if frames <= 8 { 0 } else { bias },
                continuation,
            ));
        }
        if self.dm_eg_owned && caller_frames > 0 {
            if self.clock == self.lfo_on {
                if !self.decay_caller_eligible(caller_frames) {
                    self.restore_unconsumed_decay();
                }
            } else if !self.decay_caller_eligible(caller_frames) {
                self.carry_decay_level();
            }
        }
        self.scope_end = self.clock.saturating_add(frames);
        self.scope_frames = frames;
        if self
            .minimum_release
            .is_some_and(|m| self.clock >= m.caller_end || caller_end != m.caller_end)
        {
            self.minimum_release = None;
        }
        // The release clock also partitions envelope/LFO processing.
        // Unsupported stages and modulation routes keep the old clock.
        let parameters = self.amp.parameters;
        self.release_actual_slices = self.dm_short_releases
            && (rate == 22050.
                || (rate == 44100.
                    && self.region.sample_rate == 44100
                    && self.minimum_startup_source(rate as u32)
                    && parameters.attack == 0.))
            && caller_end > self.clock
            && parameters.delay == 0.
            && parameters.hold == 0.
            && parameters.decay == 0.
            && parameters.sustain == 1.
            && self.region.mod_lfo_pitch == 0
            && self.region.vib_lfo_pitch == 0
            && self.region.mod_env_pitch == 0
            && self.region.mod_lfo_volume == 0
            && self.region.mod_lfo_cc1_volume == 0
            && !self.region.filter_enabled;
        // Coefficient timestamp carry is zero at 44,100 Hz. It is not a caller
        // identity: release slices survive logical coefficient-span joins.
        let release_continuation =
            if self.release_actual_slices && self.source44100_profile(rate as u32) {
                u64::from(caller_end == self.release_outer_end)
            } else {
                continuation
            };
        // Higher-rate minimum startup is handled separately from the
        // 22,050 Hz authored attack and release clocks.
        let higher_minimum_startup = self.dm_onset
            && self.minimum_startup_source(rate as u32)
            && matches!(rate as u32, 44100 | 48000)
            && caller_end > self.clock
            && parameters.attack == 0.
            && parameters.delay == 0.
            && parameters.hold == 0.
            && parameters.decay == 0.
            && parameters.sustain == 1.
            && self.region.mod_lfo_pitch == 0
            && self.region.vib_lfo_pitch == 0
            && self.region.mod_env_pitch == 0
            && self.region.mod_lfo_volume == 0
            && self.region.mod_lfo_cc1_volume == 0
            && !self.region.filter_enabled;
        self.release_outer_end = caller_end;
        if release_continuation == 0 || !self.onset_planned {
            self.release_outer_frames = if self.source44100_profile(rate as u32) {
                caller_frames
            } else {
                caller_end.saturating_sub(self.clock)
            };
        }
        if self.release_actual_slices && (release_continuation == 0 || self.release_dm_end == 0) {
            self.release_dm_start = self.clock;
            self.release_step_frames = self.dm_release_slice_frames();
            self.release_dm_end = self
                .clock
                .saturating_add(self.release_step_frames)
                .min(caller_end);
            self.deferred_off = None;
        }
        if self.release_actual_slices
            && release_continuation != 0
            && (self.release.is_some() || self.deferred_off.is_some())
            && self.clock < self.release_dm_end
        {
            return;
        }

        self.attack_actual_slices = self.dm_onset
            && ((rate == 22050. && caller_frames > rate as u64 / 20)
                || ((self.release_actual_slices || higher_minimum_startup)
                    && self.amp.parameters.attack == 0.
                    && self.attack.is_some()));
        self.attack_plan_end = if self.attack_actual_slices {
            caller_end
        } else {
            self.scope_end
        };
        // Logical slice joins may precede the voice boundary. Continue
        // the existing interpolator until that boundary instead of snapping it.
        if self.attack_actual_slices
            && self.attack.is_some()
            && self.release.is_none()
            && continuation != 0
            && self.clock < self.attack_span_end
        {
            return;
        }
        let fixed_pitch_release = self.has_fixed_pitch_lfo();
        if let Some(release) = &mut self.release {
            // The pitch-LFO release route follows this rule too.
            // The extra first release boundary belongs to the immediate next
            // caller. Tiny intervening callers cannot carry it forward.
            if (self.release_actual_slices || release.minimum_startup || fixed_pitch_release)
                && release_continuation == 0
                && release.at <= self.clock
                && self.clock >= release.first_call_end
                && release.first_boundary > caller_end
            {
                release.first_boundary = 0;
            }
            if release.at >= self.clock && release.duration <= frames && !self.dm_short_releases {
                self.release = None;
                self.release_target_db = 0.;
                self.set_controls(self.controls);
            } else if release.first_call_end == 0 {
                release.dm_loop_exit = self.dm_short_releases;
                release.first_boundary = release.at.saturating_add(if self.release_actual_slices {
                    self.release_outer_frames.max(1)
                } else {
                    frames.max(1)
                });
                release.first_call_end = if self.release_actual_slices {
                    self.release_dm_end
                } else {
                    self.scope_end
                };
            }
        }
        self.pan_from = [self.pan_left, self.pan_right, self.pan_mono];
        self.ramp_raw_from = self.ramp_raw_current;
        self.pan_position = 0;
        self.pan_continuation = continuation;
        // The 32-bit Windows small-buffer fallback uses the 64-bit phase.
        self.pan_bias = if frames <= 8 { 0 } else { bias };
        // Windows DirectMusic slices cap at 50 ms using integral sample counts.
        // Keep the capped caller span across event splits and per-font scratch blocks.
        // The update grain derives from the relative attenuation change.
        self.pan_duration = frames.min((rate as u64 / 20).max(1)).max(1) as u32;
        // At 22,050 Hz, an immediate EG1 attack has a 22-frame minimum.
        // A contained immediate startup keeps its direct ramp. When it crosses
        // the first caller, use the Windows DirectMusic attack endpoints and timed
        // controls. Delay, hold, decay, reduced sustain and unsupported routes keep
        // their existing path. Authored attacks are handled separately.
        if !self.onset_planned {
            self.onset_planned = true;
            let parameters = self.amp.parameters;
            if self.dm_onset
                && (rate == 22050. || higher_minimum_startup)
                && ((self.amp.segment == 2 && parameters.attack > 0.)
                    || ((higher_minimum_startup
                        || self.dm_sustain_units.is_some()
                        || (self.release_actual_slices
                            && frames < 22
                            && caller_end.saturating_sub(self.clock) < 22))
                        && self.amp.segment == 5
                        && self.amp.level == 1.
                        && parameters.attack == 0.))
                && parameters.delay == 0.
                && parameters.hold == 0.
                && parameters.decay == 0.
                && parameters.sustain == 1.
            {
                self.attack = Some(AttackTrajectory {
                    at: self.clock,
                    duration: self.dm_attack_duration.unwrap_or_else(|| {
                        ((parameters.attack * rate) as u64).max((rate as u64) / 1000)
                    }),
                });
                if parameters.attack == 0. {
                    self.attack_actual_slices = true;
                    self.attack_plan_end = caller_end;
                }
                self.pan_from = [0.; 3];
                self.ramp_raw_from = [0.; 3];
                [self.pan_left, self.pan_right, self.pan_mono] = [0.; 3];
                self.ramp_raw_current = [0.; 3];
            }
            if self.dm_onset
                && rate == 22050.
                && frames >= 22
                && self.dm_sustain_units.is_none()
                && self.amp.segment == 5
                && self.amp.level == 1.
                && self.amp.parameters.attack == 0.
            {
                self.onset = Some(OnsetRamp {
                    at: self.clock,
                    duration: 22,
                    bias: self.pan_bias + 1,
                });
            }
        }
        self.plan_lfo_segment();
        if self.region.mod_lfo_volume != 0 || self.region.mod_lfo_cc1_volume != 0 {
            self.set_controls(self.controls);
        }
        self.update_pan_stride();
        if self.attack_actual_slices && self.attack.is_some() && self.release.is_none() {
            self.pan_continuation = 0;
            self.pan_bias = bias;
        }
        if self.release_actual_slices
            && let Some(onset) = self.onset
        {
            let end = onset.at + u64::from(onset.duration);
            if end > self.clock {
                self.release_dm_end = self.release_dm_end.min(end);
            }
        }
        self.plan_attack_span();
        self.plan_decay_span();
        self.plan_release_span();
        // Fractional 50 ms joins keep the preceding coefficient sample.
        if self.release.is_some_and(|r| r.dm_loop_exit) {
            self.pan_continuation = if self.release_actual_slices {
                0
            } else {
                continuation
            };
        }
    }
    fn plan_attack_span(&mut self) {
        if self.release.is_some() {
            return;
        }
        let Some(attack) = self.attack else {
            return;
        };
        let end = if self.attack_actual_slices {
            self.clock.saturating_add(DM_ATTACK_SLICE_FRAMES)
        } else {
            self.attack_plan_end
        }
        .min(self.attack_plan_end)
        .min(attack.at.saturating_add(attack.duration));
        self.attack_span_end = end;
        // The stage at this endpoint sets the target. Virtual attack
        // spans before completion target attack; a span consuming completion
        // targets sustain through the same combined controller interpolator.
        self.attack_target_db = if self.dm_sustain_units.is_some()
            && self.dm_decay_duration.is_none()
            && end >= attack.at.saturating_add(attack.duration)
        {
            -((self.sustain_units() * 96).div_ceil(10) as f64) * 0.01
        } else {
            attack.attenuation(end)
        };
        // Preserve internal-slice continuation and its preceding coefficient;
        // resetting it would shift the 50 ms joins at 22,050 Hz.
        self.pan_position = 0;
        self.pan_duration = end.saturating_sub(self.clock).max(1) as u32;
        self.set_controls_inner(self.controls);
    }
    fn decay_controls_eligible(&self, controls: Controls) -> bool {
        controls.volume == 1.
            && controls.expression == 1.
            && (controls.pan * 127.).round() == 64.
            && controls.pitch == 8192
            && self.bend_actual == 8192
    }
    fn decay_caller_eligible(&self, frames: u64) -> bool {
        (16..=256).contains(&frames) && frames.is_multiple_of(2)
    }
    fn restore_unconsumed_decay(&mut self) {
        self.pending_decay_off = None;
        if let Some(fallback) = self.decay_fallback.take() {
            self.amp = fallback;
            self.dm_decay_duration = None;
            self.dm_eg_owned = false;
            self.dm_attack_duration = None;
            self.dm_release_duration = None;
            self.dm_sustain_units = None;
            self.decay = None;
            self.decay_target_db = 0.;
            self.decay_carry_db = None;
            self.decay_scope_left = false;
            self.decay_carry = None;
            self.decay_carry_at_db = 0.;
            self.decay_carry_gain = 1.;
            self.decay_span_end = 0;
            self.attack = None;
            self.attack_target_db = 0.;
            self.attack_actual_slices = false;
            self.onset = None;
            self.release = None;
            self.release_target_db = 0.;
            self.release_actual_slices = false;
            self.minimum_release = None;
            self.first_caller_off = None;
            self.deferred_off = None;
            self.dm_coefficients = false;
            self.gain_db -= self.region.attenuation;
            let (duration, bias, continuation) =
                self.decay_unconsumed_clock.take().unwrap_or((1, 0, 0));
            self.pan_position = 0;
            self.pan_duration = duration;
            self.pan_bias = bias;
            self.pan_continuation = continuation;
            self.set_controls_inner(self.controls);
            self.snap_pan();
        }
    }
    // Leaving the scope blocks new Windows DirectMusic interpolation/release
    // plans, not the forward clock of an established stage. The fixed coefficient
    // anchor holds the already-emitted level; the same remaining-clock trajectory
    // contributes only its relative attenuation thereafter, exactly once.
    fn carry_decay_level(&mut self) {
        self.decay_scope_left = true;
        self.activate_decay_carry();
    }
    fn activate_decay_carry(&mut self) {
        self.pending_decay_off = None;
        if !self.dm_eg_owned {
            return;
        }
        let attack = self.attack;
        let decay = self.decay.or_else(|| {
            attack.and_then(|a| {
                self.dm_decay_duration.map(|duration| {
                    let units = self.sustain_units();
                    DecayTrajectory {
                        at: a.at.saturating_add(a.duration),
                        units,
                        remaining: (duration * units / 1000).max(1),
                    }
                })
            })
        });
        let controls_db =
            f64::from(self.controls.gain_hundredths_db + self.velocity_hundredths_db) * 0.01;
        let control_basis = 10f64.powf(controls_db * 0.05);
        let emitted = self.pan_mono;
        // The pre-update control basis belongs to the emitted coefficient.
        // A muted basis cannot erase recoverable analytic EG state.
        let analytic = attack.map_or_else(
            || decay.map_or(self.held_sustain_db(), |d| d.attenuation(self.clock)),
            |a| a.attenuation(self.clock),
        );
        let envelope = if control_basis > 0. && emitted > 0. {
            f64::from(emitted) / control_basis
        } else if control_basis == 0. {
            10f64.powf(analytic * 0.05)
        } else {
            0.
        };
        let zero_basis = envelope == 0.;
        let held = 10f64.powf(-((self.sustain_units() * 96).div_ceil(10) as f64) / 2000.);
        let bridge = if let Some(a) = attack
            && decay.is_none()
        {
            Some((self.clock, a.at.saturating_add(a.duration), envelope, held))
        } else if zero_basis && attack.is_none() {
            decay.map(|d| (self.clock, d.end(), 0., held))
        } else {
            None
        };
        let carry = OwnedEgCarry {
            attack,
            decay,
            bridge,
            zero_basis,
        };
        self.decay_carry_at_db = carry.attenuation(self.clock);
        self.decay_carry = (self.clock < carry.end()).then_some(carry);
        self.decay_carry_gain = 1.;
        self.decay_carry_db = Some(if zero_basis {
            0.
        } else {
            20. * envelope.log10()
        });
        self.dm_eg_owned = false;
        self.dm_decay_duration = None;
        self.dm_attack_duration = None;
        self.dm_release_duration = None;
        self.dm_sustain_units = None;
        self.decay_fallback = None;
        self.decay = None;
        self.decay_target_db = 0.;
        self.decay_span_end = 0;
        self.attack = None;
        self.attack_target_db = 0.;
        self.attack_actual_slices = false;
        self.onset = None;
        self.release = None;
        self.release_target_db = 0.;
        self.release_actual_slices = false;
        self.minimum_release = None;
        self.first_caller_off = None;
        self.deferred_off = None;
        self.amp.level = 1.;
        if self.amp.segment < RELEASE {
            self.amp.segment = 5;
            self.amp.slope = 0.;
            self.amp.remaining = i32::MAX;
        }
        if zero_basis {
            self.set_controls_inner(self.controls);
            self.snap_pan();
            self.decay_carry_gain = 0.;
        }
    }
    fn carried_decay_gain(&self, frame: u64) -> f32 {
        self.decay_carry.map_or(self.decay_carry_gain, |d| {
            d.gain(frame, self.decay_carry_at_db)
        })
    }
    fn finish_decay_carry(&mut self) {
        self.decay_carry_gain = self.carried_decay_gain(self.clock);
        self.decay_carry = None;
    }
    fn release_duration(&self, rate: f32) -> u64 {
        self.dm_release_duration
            .unwrap_or_else(|| (self.amp.parameters.dm_release * rate).max(1.) as u64)
    }
    fn plan_decay_span(&mut self) {
        if self.release.is_some() || self.attack.is_some() {
            return;
        }
        if self.dm_decay_duration.is_some()
            && (self.decay_scope_left
                || !self.decay_controls_eligible(self.controls)
                || !self.decay_caller_eligible(self.bend_caller_frames))
        {
            self.carry_decay_level();
            return;
        }
        let Some(decay) = self.decay else {
            return;
        };
        if self.clock >= self.scope_end {
            return;
        }
        let end = decay.boundary(self.clock, self.scope_end);
        self.decay_span_end = end;
        self.decay_target_db = self.decay_endpoint_at(end);
        self.pan_position = 0;
        self.pan_duration = end.saturating_sub(self.clock).max(1) as u32;
        self.pan_continuation = 0;
        self.set_controls_inner(self.controls);
    }
    // A pending off changes one coefficient endpoint, not the current stage.
    // Internal decay joins keep the message until the span containing the off.
    fn decay_endpoint_at(&self, end: u64) -> f64 {
        let Some(decay) = self.decay else {
            return 0.;
        };
        if let Some(at) = self.pending_decay_off
            && at > self.clock
            && at < end
            && at < decay.end()
        {
            ReleaseTrajectory::attenuation_at(
                at,
                decay.units_at(at),
                self.release_duration(self.lfo_rate as f32),
                end,
            )
        } else {
            decay.attenuation(end)
        }
    }
    fn refresh_decay_forecast_target(&mut self) {
        if self.decay.is_some() && self.release.is_none() && self.clock < self.decay_span_end {
            // Retarget the existing clock without reanchoring or consuming EG.
            self.decay_target_db = self.decay_endpoint_at(self.decay_span_end);
            self.set_controls_inner(self.controls);
        }
    }
    fn update_pan_stride(&mut self) {
        // Windows DirectMusic resolves the change in hundredths, then truncates the
        // relative difference to 0.02 dB units. Quantizing endpoints separately
        // changes small ramp periods. Keep a separate pre-coefficient trajectory
        // for interrupted ramps. The pitch-release path shares this raw
        // relative-attenuation grain.
        let (from, to) = (self.ramp_raw_from, self.ramp_raw_target);
        let mut largest_delta = 0u32;
        for (from, to) in from.into_iter().zip(to) {
            if from == to {
                continue;
            }
            if from == 0. || to == 0. {
                largest_delta = u32::MAX;
                break;
            }
            let hundredths = (2000. * (to / from).log10()).abs().round() as u32;
            largest_delta = largest_delta.max(hundredths / 2);
        }
        // Each update covers eight attenuation units (0.16 dB). Windows DirectMusic
        // truncates the frame quotient before rounding up to four-frame groups,
        // capped at 512.
        let frames = self
            .pan_duration
            .saturating_mul(8)
            .checked_div(largest_delta)
            .unwrap_or(512);
        self.pan_stride = ((frames.min(512) + 3) & !3).clamp(4, 512);
    }
    fn advance_pan(&mut self) {
        // Small release subdivisions and the final minimum-startup
        // span use the small-buffer architecture phase.
        let bias = if (self.release.is_some_and(|r| r.dm_loop_exit)
            || ((self.attack_actual_slices
                || (self.release_actual_slices && self.amp.parameters.attack == 0.))
                && self.attack.is_some()
                && self.release.is_none()))
            && self.pan_duration <= 8
        {
            0
        } else {
            self.pan_bias
        };
        self.pan_position = self.pan_position.saturating_add(1);
        // Internal slices carry the preceding coefficient samples before
        // advancing the next slice. Keep that state.
        if u64::from(self.pan_position) + u64::from(bias) <= self.pan_continuation {
            [self.pan_left, self.pan_right, self.pan_mono] = self.pan_tail;
            self.ramp_raw_current = self.ramp_raw_tail;
            return;
        }
        if self.pan_from == self.pan_target
            && (!self.dm_coefficients || self.ramp_raw_from == self.ramp_raw_target)
        {
            [self.pan_left, self.pan_right, self.pan_mono] = self.pan_target;
            self.ramp_raw_current = self.ramp_raw_target;
            return;
        }
        let position =
            (u64::from(self.pan_position) + u64::from(bias)).saturating_sub(self.pan_continuation);
        let steps = position / u64::from(self.pan_stride) * u64::from(self.pan_stride);
        let duration = u64::from(self.pan_duration)
            .saturating_sub(self.pan_continuation)
            .max(1);
        let phase = steps as f32 / duration as f32;
        // Envelope interpolation can overshoot on the last grouped
        // sample, then resets at the exact next subdivision.
        let phase = if self.attack.is_some()
            || self.decay.is_some()
            || self.release.is_some_and(|r| r.dm_loop_exit)
        {
            phase
        } else {
            phase.min(1.)
        };
        self.pan_left = self.pan_from[0] + (self.pan_target[0] - self.pan_from[0]) * phase;
        self.pan_right = self.pan_from[1] + (self.pan_target[1] - self.pan_from[1]) * phase;
        self.pan_mono = self.pan_from[2] + (self.pan_target[2] - self.pan_from[2]) * phase;
        for i in 0..3 {
            self.ramp_raw_current[i] = self.ramp_raw_from[i]
                + (self.ramp_raw_target[i] - self.ramp_raw_from[i]) * f64::from(phase);
        }
    }
    fn begin_bend_span(&mut self, begin: u64, end: u64, caller_frames: u64) {
        self.bend_from = self.bend_actual;
        self.bend_begin = begin;
        self.bend_end = end;
        self.bend_caller_frames = caller_frames;
        self.bend_forecast = None;
    }
    fn bend_preview_end(&self) -> Option<u64> {
        (self.dm_sampler
            && ((self.lfo_rate == 22050. && self.region.sample_rate == 22050)
                || (self.dm_lfo_windows32
                    && matches!(self.lfo_rate as u32, 44100 | 48000)
                    && self.region.sample_rate == self.lfo_rate as u32))
            && self.region.tune == 0
            && self.region.keytrack == 100
            && self.bend_caller_frames > 0
            && self.bend_caller_frames <= 1102
            && self.bend_caller_frames.is_multiple_of(2)
            && ((self.region.mod_lfo_volume == 0 && self.region.mod_lfo_cc1_volume == 0)
                || self.bend_caller_frames <= 256)
            && self.region.mod_lfo_pitch == 0
            && self.region.vib_lfo_pitch == 0
            && (self.region.mod_env_pitch == 0
                || self.eg2_profile(self.lfo_rate as f32, 2).is_some())
            && self.clock < self.bend_end)
            .then_some(self.bend_end)
            .map(|end| {
                if self.eg2_profile(self.lfo_rate as f32, 2).is_some() {
                    self.eg2_caller
                        .and_then(|p| self.eg2_release_span(p))
                        .map_or(end, |(_, span_end)| span_end)
                } else {
                    end
                }
            })
    }
    fn quantized_pitch(cents: f64) -> f64 {
        let octave = (cents / 1200.).trunc();
        let remaining = cents - octave * 1200.;
        let semitones = (remaining / 100.).trunc();
        let fine = remaining - semitones * 100.;
        let quantized = |c: f64| {
            let o = (c / 1200.).floor();
            let m = (2f64.powf(c.rem_euclid(1200.) / 1200.) * 4096.).floor();
            (m * 2f64.powf(o)).floor() / 4096.
        };
        (quantized(semitones * 100.) * quantized(fine) * 2f64.powf(octave) * 4096.).floor() / 4096.
    }
    // Q12 endpoints, four-frame subdivision rounding and Q20 increment.
    // The source increment advances one frame before each subdivision boundary.
    fn bend_plan(&self) -> Option<(f64, f64, u64)> {
        // Eligible EG2 and bend share one source-step consumer below.
        if self.eg2_profile(self.lfo_rate as f32, 2).is_some() {
            return None;
        }
        self.bend_preview_end()?;
        let from = ((self.bend_from - 8192) * 200).div_euclid(8192);
        let target = self.bend_forecast.map_or(self.bend_actual, |(_, _, v)| v);
        let to = ((target - 8192) * 200).div_euclid(8192);
        let base = Self::quantized_pitch(f64::from(self.key - self.region.root) * 100.);
        let endpoint = |c| (base * Self::quantized_pitch(f64::from(c)) * 4096.).floor() / 4096.;
        let start = endpoint(from);
        let duration = self.bend_end.saturating_sub(self.bend_begin).max(1);
        let delta = from.abs_diff(to);
        if delta == 0 {
            return Some((start, 0., 512));
        }
        let stride = (duration * 8 / u64::from(delta))
            .div_ceil(4)
            .saturating_mul(4)
            .clamp(4, 512)
            .min(u64::from(self.pan_stride));
        let increment = ((endpoint(to) - start) * stride as f64 / duration as f64 * 1048576.)
            .round_ties_even()
            / 1048576.;
        Some((start, increment, stride))
    }
    fn eg2_attack_controls(controls: Controls) -> bool {
        controls.volume == 1.
            && controls.expression == 1.
            && controls.pan == 64. / 127.
            && controls.pitch == 8192
            && controls.modulation == 0.
    }
    // The first positive render must match strictly. Afterwards, downstream pan
    // may change without replacing the EG2 source clock with its shadow.
    // Gain, bend and modulation are not covered by this source profile.
    fn eg2_attack_source_controls(controls: Controls) -> bool {
        controls.volume == 1.
            && controls.expression == 1.
            && controls.pitch == 8192
            && controls.modulation == 0.
    }
    fn eg2_attack_profile(&self, rate: f32) -> bool {
        self.eg2_attack_entry
            && self.dm_sampler
            && self.dm_onset
            && self.dm_lfo_windows32
            && self.dm_velocity
            && rate == 22050.
            && self.region.sample_rate == 22050
            && self.key == self.region.root
            && self.region.root == 60
            && self.region.tune == 0
            && self.region.keytrack == 100
            && !self.region.looping
            && !self.region.filter_enabled
            && Self::eg2_attack_source_controls(self.controls)
            && self.bend_actual == 8192
    }
    // A first caller keeps its minimum startup even when the actual off
    // arrives inside it. Forecast metadata is kept distinct from actual dispatch.
    fn eg2_startup_release(&self) -> Option<(OnsetRamp, ReleaseTrajectory)> {
        let onset = self.onset?;
        let release = self.release?;
        let end = onset.at.saturating_add(u64::from(onset.duration));
        (self.eg2_attack_owned
            && self.eg2_attack_profile(self.lfo_rate as f32)
            && self.bend_caller_frames == 256
            && self.region.modulation.release == 0.
            && self.dm_coefficients
            && onset.at == self.lfo_on
            && onset.duration == 22
            && self.clock < end
            && release.at > onset.at
            && release.at < end)
            .then_some((onset, release))
    }
    // (start, Q20 increment, shared grain, absolute span begin/end).
    // The immediate EG1 endpoint defines the first source span; it is not a
    // source-position correction.
    fn eg2_attack_plan(&self) -> Option<(f64, f64, u64, u64, u64)> {
        if !self.eg2_attack_owned
            || !self.eg2_attack_profile(self.lfo_rate as f32)
            || !matches!(self.bend_caller_frames, 128 | 256)
            || self.amp.segment >= RELEASE
            || self.eg2_attack_release_plan(self.lfo_rate as f32).is_some()
        {
            return None;
        }
        let duration = (self.region.modulation.attack * self.lfo_rate as f32) as u64;
        let attack_end = self.lfo_on.saturating_add(duration);
        let depth = self.region.mod_env_pitch;
        if self.clock >= attack_end {
            return Some((
                Self::quantized_pitch(f64::from(depth)),
                0.,
                512,
                attack_end,
                u64::MAX,
            ));
        }
        let startup_end = self.lfo_on.saturating_add(self.lfo_rate as u64 / 1000);
        let mut begin = self.bend_begin.max(self.lfo_on);
        let mut end = self.bend_end.min(attack_end);
        if begin == self.lfo_on {
            if self.clock < startup_end {
                end = end.min(startup_end);
            } else {
                begin = startup_end;
            }
        }
        if end <= begin || self.clock < begin || self.clock >= end || duration == 0 {
            return None;
        }
        let endpoint = |at: u64| {
            let units = (at.saturating_sub(self.lfo_on).min(duration) * 1000 / duration) as u32;
            let level = units as f32 / 1000.0_f32;
            let cents = (level * depth as f32) as i32;
            (cents, Self::quantized_pitch(f64::from(cents)))
        };
        let (from, start) = endpoint(begin);
        let (to, target) = endpoint(end);
        let delta = from.abs_diff(to);
        let span = end - begin;
        let gain_grain = if begin == self.lfo_on {
            4
        } else {
            u64::from(self.pan_stride)
        };
        let grain = if delta == 0 {
            512
        } else {
            (span * 8 / u64::from(delta))
                .div_ceil(4)
                .saturating_mul(4)
                .clamp(4, 512)
        }
        .min(gain_grain);
        let increment =
            ((target - start) * grain as f64 / span as f64 * 1048576.).round_ties_even() / 1048576.;
        Some((start, increment, grain, begin, end))
    }
    // The same queued/actual off sets both source endpoints. Forecasting can
    // change a future endpoint without consuming the off or reanchoring its caller.
    fn eg2_attack_release_plan(&self, rate: f32) -> Option<Eg2Caller> {
        let release = self.release?;
        let actual = self.eg2_actual_off;
        let at = actual.unwrap_or(release.at);
        if !self.eg2_attack_owned
            || !self.eg2_attack_profile(rate)
            || self.bend_caller_frames != 256
            || self.region.modulation.release != 0.
        {
            return None;
        }
        let duration = (self.region.modulation.attack * rate) as u64;
        if duration == 0 || at < self.lfo_on || at >= self.lfo_on.saturating_add(duration) {
            return None;
        }
        let mut begin = self.bend_begin.max(self.lfo_on);
        let mut end = self.bend_end;
        let owner = Eg2Caller {
            begin,
            end,
            off: at,
            start: 1.,
            target: 1.,
            delta_cents: 0,
        };
        if let Some((gain_begin, gain_end)) = self.eg2_release_span(owner) {
            begin = begin.max(gain_begin);
            end = end.min(gain_end);
        }
        // Source startup keeps its minimum span regardless of a
        // longer gain forecast. Actual dispatch preserves that span's start.
        let startup_end = self.lfo_on.saturating_add(rate as u64 / 1000);
        if begin < startup_end {
            if self.clock < startup_end {
                end = end.min(startup_end);
            } else {
                begin = startup_end;
            }
        }
        if begin >= end
            || self.clock < begin
            || self.clock >= end
            || (actual.is_none() && at >= end)
        {
            return None;
        }
        let endpoint = |frame: u64| {
            if frame > at {
                return (1., 0_i32);
            }
            let units = (frame.saturating_sub(self.lfo_on).min(duration) * 1000 / duration) as u32;
            let level = units as f32 / 1000.0_f32;
            let cents = (level * self.region.mod_env_pitch as f32) as i32;
            (Self::quantized_pitch(f64::from(cents)), cents)
        };
        let (start, from) = endpoint(begin);
        let (target, to) = endpoint(end);
        Some(Eg2Caller {
            begin,
            end,
            off: at,
            start,
            target,
            delta_cents: from.abs_diff(to),
        })
    }
    fn set_pitch(&mut self, bend: i32, rate: f32) {
        let leaves_source44100 = self.source44100_profile(rate as u32) && bend != 8192;
        if self.dm_eg_owned && bend != 8192 && self.clock == self.lfo_on {
            self.restore_unconsumed_decay();
        } else if self.dm_eg_owned && bend != 8192 {
            self.carry_decay_level();
        }
        if self.dm_sustain_units.is_some()
            && bend != 8192
            && self.clock == self.lfo_on
            && self.amp.segment < RELEASE
        {
            // A same-frame pitch event can follow note creation before any
            // audio. Roll back only this unconsumed immediate initialization;
            // running voices retain their installed state after later bends.
            self.dm_sustain_units = None;
            self.amp.parameters = self.region.amp;
            self.amp.level = self.region.amp.sustain;
            self.dm_coefficients = false;
            self.attack = None;
            self.attack_target_db = 0.;
            self.attack_actual_slices = false;
            self.onset = None;
            self.release = None;
            self.release_target_db = 0.;
            self.release_actual_slices = false;
            self.minimum_release = None;
            self.first_caller_off = None;
            self.deferred_off = None;
            self.set_controls_inner(self.controls);
            self.snap_pan();
        }
        self.bend_actual = bend;
        if leaves_source44100 {
            // Stop starting new 44,100 Hz source slice plans immediately. Keep the
            // already rendered envelope/source history; a bend is not a reset.
            self.release_actual_slices = false;
            self.attack_actual_slices = false;
        }
        if self.clock == self.bend_begin {
            self.bend_from = bend;
        }
        let shift = if bend == 8192 {
            0.
        } else {
            bend as f32 / 16383. * 2. * 2. - 2.
        };
        let note = f64::from(self.key) + f64::from(self.region.tune) / 100.;
        let adjusted = f64::from(self.region.root)
            + (note - f64::from(self.region.root)) * (f64::from(self.region.keytrack) / 100.)
            + f64::from(shift);
        self.pitch_input = adjusted * 100.;
        self.pitch_factor = f64::from(self.region.sample_rate)
            / (2f64.powf(f64::from(self.region.root) * 100. / 1200.) * f64::from(rate));
    }
    // Completed-decay slicing applies to 32-bit Windows only. Check this profile
    // both where actual slices are planned and where their interpolation is
    // retargeted.
    fn completed_decay_slice_profile(&self) -> bool {
        self.dm_onset
            && self.region.amp.attack > 0.
            && self.release_actual_slices
            && self.lfo_rate == 22050.
            && self.region.sample_rate == 22050
            && self.dm_coefficients
    }
    fn release_origin(&self, at: u64) -> ReleaseOrigin {
        if at == self.clock
            && self.dm_eg_owned
            && !self.decay_scope_left
            && self.release_actual_slices
            && self.decay_controls_eligible(self.controls)
            && self.decay_caller_eligible(self.bend_caller_frames)
            && self
                .release_outer_end
                .saturating_sub(self.release_outer_frames)
                == self.lfo_on
            && at < self.release_outer_end
            && self
                .decay
                .is_some_and(|d| d.at > self.lfo_on && d.at <= at && at < d.end())
        {
            ReleaseOrigin::FirstCallerDecay
        } else {
            ReleaseOrigin::Ordinary
        }
    }
    // The existing first-join planner may handle an off strictly inside this
    // authored attack, never at its completion.
    fn owned_unfinished_first_off(&self, at: u64) -> bool {
        self.dm_eg_owned
            && !self.decay_scope_left
            && self.decay_carry_db.is_none()
            && self.release.is_none()
            && self.dm_onset
            && self.release_actual_slices
            && self.lfo_rate == 22050.
            && self.region.sample_rate == 22050
            && self.dm_coefficients
            && self.dm_attack_duration.is_some_and(|d| d > 0)
            && self.dm_decay_duration.is_some_and(|d| d > 0)
            && self.decay.is_none()
            && self.decay_controls_eligible(self.controls)
            && self.decay_caller_eligible(self.bend_caller_frames)
            && self
                .release_outer_end
                .saturating_sub(self.release_outer_frames)
                == self.lfo_on
            && at < self.release_outer_end
            && at < self.scope_end
            && self.attack.is_some_and(|a| {
                a.at == self.lfo_on && at > a.at && at < a.at.saturating_add(a.duration)
            })
    }
    fn plan_note_off(&mut self, at: u64, rate: f32) {
        self.plan_note_off_with_join(at, rate);
    }
    // Return provenance only when this invocation installs the first-join branch.
    // Preview, an already installed release, and all other branches return false.
    fn plan_note_off_with_join(&mut self, at: u64, rate: f32) -> bool {
        // A private unrendered replacement must restore the unedited attack
        // plan before selecting its path. No emitted state is rolled back.
        if let Some(previous) = self.first_caller_off
            && previous != at
            && self.owned_unfinished_first_off(previous)
            && self.attack.is_some_and(|a| self.clock == a.at)
        {
            self.first_caller_off = None;
            self.deferred_off = None;
            self.plan_attack_span();
        }
        let owned_attack_off = self.owned_unfinished_first_off(at)
            && (self.attack.is_some_and(|a| self.clock == a.at)
                || (self.first_caller_off == Some(at) && self.clock <= at))
            && at < self.attack_span_end;
        // Each preview replaces the previous horizon, even when the replacement
        // cannot be used below. Restore only its unconsumed endpoint; keep
        // emitted coefficients, interpolation age and logical envelope intact.
        if self.pending_decay_off.take().is_some() {
            self.refresh_decay_forecast_target();
        }
        if self.decay_carry_db.is_some() {
            return false;
        }
        // Actual off can change the target of an existing decay span.
        // Its interpolation clock/anchor belong to that span, while release
        // progress begins from the logical EG units at dispatch.
        let interrupted_decay_clock = (self.dm_eg_owned
            && !self.decay_scope_left
            && self.decay.is_some()
            && at == self.clock
            && self.clock < self.decay_span_end)
            .then_some((
                self.decay_span_end,
                self.pan_from,
                self.ramp_raw_from,
                self.pan_position,
                self.pan_duration,
                self.pan_bias,
                self.pan_continuation,
            ));
        if let Some(duration) = self.dm_decay_duration {
            let start = self
                .lfo_on
                .saturating_add(self.dm_attack_duration.unwrap_or(rate as u64 / 1000));
            let end = start.saturating_add(duration * self.sustain_units() / 1000);
            if !owned_attack_off
                && at < end
                && (at != self.clock || self.decay.is_none() || self.decay_scope_left)
            {
                if at > self.clock
                    && at <= self.scope_end
                    && self.dm_eg_owned
                    && (self.decay.is_some()
                        || self
                            .attack
                            .is_some_and(|a| at >= a.at.saturating_add(a.duration)))
                    && !self.decay_scope_left
                    && self.decay_controls_eligible(self.controls)
                    && self.decay_caller_eligible(self.bend_caller_frames)
                {
                    self.pending_decay_off = Some(at);
                    self.refresh_decay_forecast_target();
                }
                return false;
            }
            // An unfinished decay keeps its metadata until the actual off.
        }
        // An eligible-start voice keeps its installed EG state after a live
        // pitch change. Do not create a new Windows DirectMusic reduced-sustain
        // release outside the centered-pitch profile; already-running
        // trajectories are not converted or reset.
        if self.dm_sustain_units.is_some() && self.bend_actual != 8192 && self.release.is_none() {
            return false;
        }
        if self.first_caller_off == Some(at) && self.clock < at {
            return false;
        }
        if (self.release_actual_slices || self.higher_minimum_startup())
            && self.attack.is_some_and(|a| self.clock == a.at)
            && at > self.clock
            && at < self.attack_span_end
        {
            self.first_caller_off = Some(at);
            self.deferred_off = Some(at);
            self.attack_span_end = at + 1;
            let units = self.attack.unwrap().units(at);
            let duration = self.release_duration(rate);
            let remaining = 1000 - units.min(1000);
            let frames = (duration * remaining / 1000).max(1);
            let target_units = (units + remaining.div_ceil(frames)).min(1000);
            self.attack_target_db = -((target_units * 96).div_ceil(10) as f64) * 0.01;
            self.pan_duration = (at + 1 - self.clock) as u32;
            self.set_controls_inner(self.controls);
            return false;
        }
        if self.release_actual_slices
            && at > self.clock
            && at > self.release_dm_end.saturating_add(1)
        {
            self.deferred_off = Some(at);
            return false;
        }
        if self
            .onset
            .is_some_and(|r| at < r.at + u64::from(r.duration))
            && !self.eg2_startup_release().is_some_and(|(_, r)| r.at == at)
        {
            self.onset = None;
        }
        if self.release.is_some() {
            return false;
        }
        // Keep the attack metadata until actual dispatch so a forecast ending
        // at a caller boundary can be cancelled/replanned without losing it.
        let initial_units = if let Some(decay) = self.decay {
            decay.units_at(at)
        } else if let Some(attack) = self.attack {
            let startup_end = attack.at.saturating_add(attack.duration);
            if at > startup_end || (at == startup_end && !self.higher_minimum_startup()) {
                return false;
            }
            if self.higher_minimum_startup() {
                self.minimum_release = Some(MinimumReleaseContinuation {
                    startup_end: if self.first_caller_off == Some(at) {
                        at + 1
                    } else {
                        startup_end
                    },
                    caller_end: self.release_outer_end,
                    step: 0,
                });
            }
            attack.units(at)
        } else {
            if self.amp.segment != 5 || self.amp.level != 1. {
                return false;
            }
            self.sustain_units()
        };
        let duration = self.release_duration(rate);
        if initial_units != 0 && duration <= self.scope_frames && !self.release_actual_slices {
            return false;
        }
        // This supports a short release whose zero target is known in this
        // caller, including short releases that cross its end.
        if duration <= self.scope_frames && self.clock < self.scope_end && !self.dm_short_releases {
            return false;
        }
        // Only the supported attack/full-sustain profiles reach this path.
        // Other stages and reduced sustain use the generic path.
        if self.release_actual_slices && self.attack.is_some() && self.attack_span_end > self.clock
        {
            self.release_dm_end = self.release_dm_end.min(self.attack_span_end);
        }
        let first_join = self.first_caller_off == Some(at)
            && at == self.clock
            && at.saturating_add(1) < self.scope_end;
        let origin = if first_join {
            ReleaseOrigin::Ordinary
        } else if at == self.clock && self.first_caller_off == Some(at) && owned_attack_off {
            // An actual attack release can keep an inclusive virtual
            // boundary without installing the attack-only first join.
            ReleaseOrigin::FirstCallerAttack
        } else {
            self.release_origin(at)
        };
        let first_target_db = self.attack_target_db;
        if !first_join {
            self.pan_from = [self.pan_left, self.pan_right, self.pan_mono];
            self.ramp_raw_from = self.ramp_raw_current;
        }
        self.attack_target_db = 0.;
        self.decay = None;
        self.decay_target_db = 0.;
        self.release = Some(ReleaseTrajectory {
            at,
            initial_units,
            duration,
            minimum_interval: 101,
            dm_loop_exit: self.dm_short_releases,
            minimum_startup: self.minimum_release.is_some(),
            first_boundary: origin.inclusive_boundary(
                if self.release_actual_slices
                    && at.saturating_sub(
                        self.release_outer_end
                            .saturating_sub(self.release_outer_frames),
                    ) >= self.dm_release_slice_frames()
                {
                    0
                } else if self.clock < self.scope_end {
                    at.saturating_add(if self.release_actual_slices {
                        if self.source44100_profile(self.lfo_rate as u32) {
                            self.release_outer_frames
                                .min(self.dm_release_slice_frames())
                                .max(1)
                        } else {
                            self.release_outer_frames.max(1)
                        }
                    } else {
                        self.scope_frames.max(1)
                    })
                } else {
                    0
                },
            ),
            first_call_end: if self.clock < self.scope_end {
                if self.release_actual_slices {
                    self.release_dm_end
                } else {
                    self.scope_end
                }
            } else {
                0
            },
        });
        if first_join {
            // Logical off dispatch keeps the already planned first
            // ramp through off+1. Its target is one sample into release.
            self.release_span_end = at.saturating_add(1);
            self.release_span_cause = ReleaseBoundaryCause::Scope;
            self.release_target_db = first_target_db;
            if let Some(release) = &mut self.release
                && release.first_boundary != 0
            {
                release.first_boundary = release.first_boundary.saturating_add(1);
            }
        } else {
            self.plan_release_span();
        }
        if let Some((end, from, raw_from, position, duration, bias, continuation)) =
            interrupted_decay_clock
            && (self.release_span_end == end
                || (origin == ReleaseOrigin::FirstCallerDecay
                    && self.completed_decay_slice_profile()
                    && self.release_span_end > self.clock
                    && self.release_span_end < end
                    && end - self.release_span_end < u64::from(duration)
                    && u64::from(position) < u64::from(duration) - (end - self.release_span_end)))
        {
            self.pan_from = from;
            self.ramp_raw_from = raw_from;
            self.pan_position = position;
            // A shorter target changes the endpoint, not the already consumed
            // anchor/age. The guard bounds this subtraction and conversion.
            self.pan_duration = duration - (end - self.release_span_end) as u32;
            self.pan_bias = bias;
            self.pan_continuation = continuation;
            self.update_pan_stride();
        }
        first_join
    }
    fn plan_release_span(&mut self) {
        let Some(mut release) = self.release else {
            return;
        };
        if self.clock >= self.scope_end {
            return;
        }
        let limit = if self.release_actual_slices {
            self.release_dm_end
        } else {
            self.scope_end
        };
        let limit = if let Some(minimum) = self.minimum_release {
            if self.clock < minimum.startup_end {
                limit.min(minimum.startup_end)
            } else if minimum.step > 0 && self.clock < minimum.caller_end {
                limit
                    .min(self.clock.saturating_add(minimum.step))
                    .min(minimum.caller_end)
            } else {
                limit
            }
        } else {
            limit
        };
        let limit =
            if self.has_dm_lfo() && self.scope_frames > 256 && self.lfo_segment_end > self.clock {
                limit.min(self.lfo_segment_end)
            } else {
                limit
            };
        let (end, cause) = release.boundary_with_cause(self.clock, limit, self.scope_frames <= 8);
        if self.has_dm_lfo() && self.scope_frames > 256 {
            self.lfo_segment_end = end;
        }
        if release.dm_loop_exit
            && end < limit
            && end
                < if self.release_actual_slices {
                    release.at.saturating_add(
                        self.release_outer_frames
                            .min(self.dm_release_slice_frames()),
                    )
                } else {
                    release.first_boundary
                }
        {
            release.first_boundary = 0;
            self.release = Some(release);
        }
        self.release_span_end = end;
        self.eg2_span_bend = self.bend_actual;
        self.release_span_cause = cause;
        self.release_target_db = release.attenuation(end);
        self.pan_position = 0;
        self.pan_duration = (end - self.clock).max(1) as u32;
        self.pan_continuation = 0;
        self.set_controls_inner(self.controls);
    }
    fn end(&mut self, rate: f32, quick: bool) {
        // Keep one actual-off epoch. A matching pending caller survives
        // dispatch; a quick/replacement off cancels it.
        if quick {
            self.eg2_actual_off = None;
            self.eg2_caller = None;
        } else if self.eg2_actual_off.is_none() {
            if self.region.dm_eg2.is_some_and(|p| {
                self.modulation.segment == 5
                    && self.modulation.slope == 0.
                    && self.modulation.level == p.level
            }) || (self.eg2_attack_owned
                && self.eg2_attack_profile(rate)
                && self.bend_caller_frames == 256
                && self.clock
                    < self
                        .lfo_on
                        .saturating_add((self.region.modulation.attack * rate) as u64))
            {
                self.eg2_actual_off = Some(self.clock);
            }
            if self.eg2_caller.is_some_and(|p| p.off != self.clock) {
                self.eg2_caller = None;
            }
        }
        // This is actual dispatch. Preview never consumes the envelope state.
        self.pending_decay_off = None;
        // A completed authored attack still holds its consumed interpolation
        // endpoint here: render has not yet performed the stage transition.
        // Keep this distinct from an off strictly inside the attack.
        let terminal_step = if !quick
            && self.dm_eg_owned
            && !self.decay_scope_left
            && self.decay_carry_db.is_none()
            && self.release.is_none()
            && self.decay.is_none()
            && self.dm_onset
            && self.release_actual_slices
            && self.lfo_rate == 22050.
            && self.region.sample_rate == 22050
            && self.dm_coefficients
            && self.dm_attack_duration.is_some_and(|d| d > 0)
            && self.dm_decay_duration.is_some_and(|d| d > 0)
            && self.amp.parameters.attack > 0.
            && self.decay_controls_eligible(self.controls)
            && self.decay_caller_eligible(self.bend_caller_frames)
            && self
                .release_outer_end
                .saturating_sub(self.release_outer_frames)
                == self.lfo_on
            && self.clock < self.release_outer_end
            && self.clock < self.scope_end
            && self.attack_span_end == self.clock
            && self.pan_position == self.pan_duration
            && self.pan_continuation == 0
            && self.attack.is_some_and(|a| {
                a.at == self.lfo_on
                    && self.clock == a.at.saturating_add(a.duration)
                    && a.duration == u64::from(self.pan_duration)
            }) {
            // This is the existing coefficient consumption coordinate,
            // not a new offset of the musical dispatch clock.
            u64::from(self.pan_position)
                .checked_add(u64::from(self.pan_bias))
                .and_then(|n| n.checked_sub(self.pan_continuation))
                .filter(|&n| {
                    n > 0 && n <= self.dm_release_slice_frames() && n <= self.release_outer_frames
                })
        } else {
            None
        };
        if let Some(step) = terminal_step {
            // Perform the ordinary completed-attack transition before generic
            // carry can discard it; do not render/advance an extra frame.
            self.attack = None;
            self.attack_target_db = 0.;
            self.amp.segment = 5;
            self.amp.level = 1.;
            self.amp.slope = 0.;
            self.amp.remaining = i32::MAX;
            let duration = self.dm_decay_duration.unwrap();
            let units = self.sustain_units();
            self.decay = Some(DecayTrajectory {
                at: self.clock,
                units,
                remaining: (duration * units / 1000).max(1),
            });
            self.pan_continuation = 0;
            self.set_controls(self.controls);
            self.snap_pan();
            self.plan_decay_span();
            self.release_step_frames = step;
            self.release_dm_end = self.clock.saturating_add(step).min(self.release_outer_end);
        }
        if !quick
            && self.dm_eg_owned
            && !self.decay_scope_left
            && self.decay.is_some()
            && self.decay_controls_eligible(self.controls)
            && self.decay_caller_eligible(self.bend_caller_frames)
        {
            // The completed first-caller decay must plan against the actual
            // off slice, not the enclosing caller's stale endpoint.
            // Keep the unfinished-attack/first-join path below unchanged.
            if terminal_step.is_none()
                && self.completed_decay_slice_profile()
                && self.release.is_none()
                && self.release_origin(self.clock) == ReleaseOrigin::FirstCallerDecay
            {
                let start = self
                    .release_outer_end
                    .saturating_sub(self.release_outer_frames);
                let step = self
                    .clock
                    .saturating_sub(start)
                    .clamp(1, self.dm_release_slice_frames());
                let end = self.clock.saturating_add(step).min(self.release_outer_end);
                if end < self.release_dm_end {
                    self.release_step_frames = step;
                    self.release_dm_end = end;
                }
            }
            self.plan_note_off(self.clock, rate);
        }
        // Actual dispatch transfers this pending attack plan before generic
        // carry can consume it. An attempted transfer is not a successful one.
        let owned_attack_off = !quick
            && self.first_caller_off == Some(self.clock)
            && self.owned_unfinished_first_off(self.clock);
        let installed_first_join =
            owned_attack_off && self.plan_note_off_with_join(self.clock, rate);
        let installed_attack_release =
            owned_attack_off && self.release.is_some_and(|r| r.at == self.clock);
        if self.dm_eg_owned
            && (quick || self.attack.is_some() || self.decay.is_some())
            && !installed_attack_release
        {
            self.activate_decay_carry();
        }
        if self.decay_carry.is_some() {
            self.finish_decay_carry();
        }
        self.deferred_off = None;
        if !quick
            && self.release_actual_slices
            && self.clock
                > self
                    .release_outer_end
                    .saturating_sub(self.release_outer_frames)
        {
            // The successful first join already covers this span.
            // Subsequent slices consume its endpoint, not dispatch's start.
            let endpoint = if installed_first_join {
                self.release_span_end
            } else if let Some(step) = terminal_step {
                self.release_outer_end
                    .saturating_sub(self.release_outer_frames)
                    .saturating_add(step)
            } else {
                self.clock
            };
            self.release_step_frames = endpoint
                .saturating_sub(
                    self.release_outer_end
                        .saturating_sub(self.release_outer_frames),
                )
                .clamp(1, self.dm_release_slice_frames());
            if self.release.is_none() {
                self.release_dm_end = self
                    .clock
                    .saturating_add(self.release_step_frames)
                    .min(self.release_outer_end);
            }
        }
        if !quick && self.attack.is_some() {
            if self.release.is_some_and(|r| r.at > self.clock) {
                self.release = None;
                self.release_target_db = 0.;
                self.minimum_release = None;
            }
            self.plan_note_off(self.clock, rate);
        }
        if !quick && let Some(minimum) = &mut self.minimum_release {
            // The minimum-startup remainder keeps the actual off-relative
            // subspan until this caller ends; the 22,050 Hz release clock is separate.
            let endpoint = if self.first_caller_off == Some(self.clock) {
                self.clock.saturating_add(1)
            } else {
                self.clock
            };
            minimum.step = endpoint.saturating_sub(
                self.release_outer_end
                    .saturating_sub(self.release_outer_frames),
            );
        }
        if self.attack.take().is_some() && (quick || self.release.is_none()) {
            self.attack_target_db = 0.;
            self.set_controls(self.controls);
            // Unsupported/quick interruptions use the generic fallback.
            // Remove the attack coefficient so amplitude is not applied twice.
            self.snap_pan();
        }
        if quick {
            self.minimum_release = None;
            if let Some(release) = self.release.take() {
                self.amp.level = gain(release.attenuation(self.clock) as f32);
                // The fallback carries the complete instantaneous EG level.
                self.dm_sustain_units = None;
                self.release_target_db = 0.;
                self.set_controls(self.controls);
                self.snap_pan();
            }
        } else {
            // An actual earlier off supersedes a forecast; forecasting may
            // shape coefficients, but cannot defer musical dispatch.
            if self.release.is_some_and(|release| release.at > self.clock) {
                self.release = None;
                self.release_target_db = 0.;
                self.minimum_release = None;
            }
            self.plan_note_off(self.clock, rate);
        }
        // Only actual dispatch releases the completed attack/decay plan.
        // Forecast/preview keeps it. An installed release continues with its
        // original clock, units and interpolation through later scope changes.
        if !quick && self.release.is_some() {
            self.dm_eg_owned = false;
        }
        self.first_caller_off = None;
        self.amp.end(rate, quick);
        self.modulation.end(rate, quick);
        if self.region.loop_release {
            self.loop_end = self.loop_start;
        }
    }
    // Immediate-stage, fixed-profile EG2 sampler plan.
    // Mutable profile transitions are not supported.
    fn eg2_profile(&self, rate: f32, channels: usize) -> Option<prepare::DmEg2> {
        let prepared = self.region.dm_eg2?;
        let admitted = channels == 2
            && rate == 22050.
            && self.region.sample_rate == 22050
            && self.dm_sampler
            && self.dm_velocity
            && self.dm_onset
            && self.dm_lfo_windows32
            && self.bend_caller_frames == 256
            && self.key == self.region.root
            && self.region.tune == 0
            && self.region.keytrack == 100
            && self.velocity_hundredths_db == 0
            && self.region.pan == 0.
            && self.region.attenuation == 0.
            && self.region.fixed_output_channel.is_none()
            && !self.region.looping
            && !self.region.loop_release
            && !self.region.filter_enabled
            && self.region.dm_pitch_lfo_count == 0
            && self.region.dm_pitch_lfo.is_none()
            && self.region.mod_lfo_pitch == 0
            && self.region.vib_lfo_pitch == 0
            && self.region.mod_lfo_volume == 0
            && self.region.mod_lfo_cc1_volume == 0
            && self.region.mod_env_pitch == prepared.depth_cents
            && (1..=1000).contains(&prepared.sustain_units)
            && self.region.modulation.sustain == prepared.level;
        admitted.then_some(prepared)
    }
    fn dm_eg2_ratio(&self, rate: f32, channels: usize) -> Option<f64> {
        let prepared = self.eg2_profile(rate, channels)?;
        (self.modulation.segment == 5
            && self.modulation.slope == 0.
            && self.modulation.level == prepared.level)
            .then_some(prepared.ratio)
    }
    // Absolute integer-unit EG2 release clock.
    // Raw preparation fixes immediate stages and immediate or -1200 release.
    fn eg2_endpoint(&self, at: u64, frame: u64, rate: f32) -> Option<(f64, i32)> {
        let p = self.eg2_profile(rate, 2)?;
        let elapsed = frame.saturating_sub(at);
        if elapsed == 0 {
            return Some((p.ratio, (p.level * p.depth_cents as f32).trunc() as i32));
        }
        let duration = (self.region.modulation.release * rate) as u64;
        let sustain = u64::from(p.sustain_units);
        let units = if duration == 0 {
            0
        } else {
            let remaining = (duration * sustain / 1000).max(1);
            let progress = (elapsed.min(duration) * sustain).div_ceil(remaining);
            sustain.saturating_sub(progress) as u16
        };
        // Consume absolute EG units from the actual off epoch.
        let level = 1. - f32::from(1000 - units) / 1000.;
        let cents = (level * p.depth_cents as f32).trunc();
        Some((Self::quantized_pitch(f64::from(cents)), cents as i32))
    }
    fn eg2_plan(&self, at: u64, rate: f32) -> Option<Eg2Caller> {
        let begin = self.bend_begin;
        let end = self.bend_end;
        if self.clock != begin || begin >= end || self.bend_caller_frames != end - begin {
            return None;
        }
        let (start, from) = self.eg2_endpoint(at, begin, rate)?;
        let (target, to) = self.eg2_endpoint(at, end, rate)?;
        Some(Eg2Caller {
            begin,
            end,
            off: at,
            start,
            target,
            delta_cents: from.abs_diff(to),
        })
    }
    fn plan_eg2_release_caller(&mut self, rate: f32) {
        if let Some(at) = self.eg2_actual_off {
            self.eg2_caller = self.eg2_plan(at, rate);
        }
    }
    fn plan_eg2_pending(&mut self, at: u64, rate: f32) {
        if self.eg2_actual_off.is_some() {
            return;
        }
        // Re-preview of the same enclosing caller keeps its original tuple.
        if self
            .eg2_caller
            .is_some_and(|p| p.off == at && p.begin == self.bend_begin && p.end == self.bend_end)
        {
            return;
        }
        self.eg2_caller = None;
        let Some(p) = self.eg2_profile(rate, 2) else {
            return;
        };
        if at < self.clock
            || at < self.bend_begin
            || at >= self.bend_end
            || self.modulation.segment != 5
            || self.modulation.slope != 0.
            || self.modulation.level != p.level
        {
            return;
        }
        // New plans require the real caller start; never invent a past state
        // after partial rendering/cancellation/replanning. Such histories are
        // outside the complete-caller forecast handled here.
        self.eg2_caller = self.eg2_plan(at, rate);
    }
    // The pending-off tuple holds musical identity and the off epoch. The
    // gain planner determines the source-consumption span within that caller.
    fn eg2_release_span(&self, caller: Eg2Caller) -> Option<(u64, u64)> {
        self.release?;
        let end = self.release_span_end.min(caller.end);
        let begin = self
            .release_span_end
            .saturating_sub(u64::from(self.pan_duration))
            .max(caller.begin);
        (begin <= self.clock && self.clock < end).then_some((begin, end))
    }
    fn eg2_consumption_plan(&self, rate: f32, channels: usize) -> Option<Eg2Caller> {
        let prepared = self.eg2_profile(rate, channels)?;
        let mut plan = if let Some(plan) = self.eg2_caller {
            plan
        } else {
            let held = self.dm_eg2_ratio(rate, channels)?;
            Eg2Caller {
                begin: self.bend_begin,
                end: self.bend_end,
                off: 0, // Unused for a transient held consumption tuple.
                start: held,
                target: held,
                delta_cents: 0,
            }
        };
        if self.clock < plan.begin || self.clock >= plan.end {
            return None;
        }
        let mut bend_from = self.bend_from;
        if self.eg2_caller.is_some()
            && let Some((begin, end)) = self.eg2_release_span(plan)
        {
            plan.begin = begin;
            plan.end = end;
            bend_from = self.eg2_span_bend;
            let (start, from) = self.eg2_endpoint(plan.off, begin, rate)?;
            let (target, to) = self.eg2_endpoint(plan.off, end, rate)?;
            plan.start = start;
            plan.target = target;
            plan.delta_cents = from.abs_diff(to);
        }
        let target = self
            .bend_forecast
            .filter(|(frame, _, _)| *frame <= plan.end)
            .map_or(self.bend_actual, |(_, _, value)| value);
        if bend_from == 8192 && target == 8192 {
            return Some(plan);
        }
        let from_bend = ((bend_from - 8192) * 200).div_euclid(8192);
        let to_bend = ((target - 8192) * 200).div_euclid(8192);
        let (from_eg, to_eg) = if self.eg2_caller.is_some() {
            (
                self.eg2_endpoint(plan.off, plan.begin, rate)?.1,
                self.eg2_endpoint(plan.off, plan.end, rate)?.1,
            )
        } else {
            let held = (prepared.level * prepared.depth_cents as f32).trunc() as i32;
            (held, held)
        };
        // Sum both destinations at each span endpoint, then quantize.
        plan.start = Self::quantized_pitch(f64::from(from_eg + from_bend));
        plan.target = Self::quantized_pitch(f64::from(to_eg + to_bend));
        plan.delta_cents = (from_eg + from_bend).abs_diff(to_eg + to_bend);
        Some(plan)
    }
    fn eg2_step(&self, p: Eg2Caller, frame: u64) -> Option<f64> {
        if frame < p.begin || frame >= p.end {
            return None;
        }
        // Gain and pitch consume the same bounded caller grain.
        let duration = p.end - p.begin;
        let stride = p.pitch_stride().min(u64::from(self.pan_stride));
        let increment = ((p.target - p.start) * stride as f64 / duration as f64 * 1048576.)
            .round_ties_even()
            / 1048576.;
        let groups = (frame - p.begin + 1) / stride;
        Some(((p.start + increment * groups as f64) * 4096.).floor() / 4096.)
    }
    // With fixed-unity controls, Windows DirectMusic keeps short forward-loop
    // metadata but consumes the full wave and one loop-start terminal guard
    // without wrapping. Other source/pitch/layout/caller profiles use the
    // generic path.
    fn short_loop_passthrough(&self, rate: f32, channels: usize) -> bool {
        let p = self.amp.parameters;
        channels == 2
            && self.dm_sampler
            && self.dm_coefficients
            && rate == 22050.
            && self.region.sample_rate == 22050
            && self.bend_caller_frames == 256
            && self.region.looping
            && !self.region.loop_release
            && self.loop_start < self.loop_end
            && (2..=5).contains(&(self.loop_end - self.loop_start + 1))
            && self.key == self.region.root
            && self.region.tune == 0
            && self.region.keytrack == 100
            && self.bend_actual == 8192
            && self.controls.pitch == 8192
            && p.delay == 0.
            && p.attack == 0.
            && p.hold == 0.
            && p.decay == 0.
            // Reduced-sustain voices normalize runtime sustain; authored scope stays fixed.
            && self.region.amp.sustain == 1.
            && p.sustain == 1.
            && p.dm_release == 0.001
            && self.region.mod_lfo_pitch == 0
            && self.region.vib_lfo_pitch == 0
            && self.region.mod_env_pitch == 0
            && self.region.mod_lfo_volume == 0
            && self.region.mod_lfo_cc1_volume == 0
            && !self.region.filter_enabled
    }
    fn render(
        &mut self,
        output: &mut [f32],
        channels: usize,
        rate: f32,
        actual_controls: Controls,
    ) -> bool {
        // Coefficient setup happens at consumption, after all same-frame dispatch.
        // Voice creation and empty renders cannot install output coefficients.
        if !output.is_empty()
            && channels == 2
            && !self.eg2_attack_owned
            && self.clock == self.lfo_on
            && self.bend_caller_frames == 256
            && self.bend_end.saturating_sub(self.bend_caller_frames) == self.lfo_on
            && self.eg2_attack_profile(rate)
            && Self::eg2_attack_controls(actual_controls)
        {
            self.eg2_attack_owned = true;
            self.dm_coefficients = true;
            self.set_controls(self.controls);
            self.snap_pan();
            self.update_pan_stride();
            // A preceding empty dispatch may have marked startup planned without
            // consuming its positive span. Restore only this voice's
            // existing immediate-EG1 onset, using this actual caller's phase.
            if self.onset.is_none() {
                self.onset = Some(OnsetRamp {
                    at: self.lfo_on,
                    duration: rate as u32 / 1000,
                    bias: self.pan_bias + 1,
                });
            }
            if let Some((onset, mut release)) = self.eg2_startup_release() {
                // No positive sample has consumed the old full-caller forecast.
                // Carry the logical minimum-attack level, retaining its direct
                // startup through actual off. The existing first-caller release
                // rule supplies the first future endpoint, without consuming off.
                release.initial_units = AttackTrajectory {
                    at: onset.at,
                    duration: u64::from(onset.duration),
                }
                .units(release.at);
                // The first endpoint also defines the release subspan clock.
                // Reuse minimum-startup continuation; actual off sets its step.
                release.minimum_startup = true;
                if release.first_boundary != 0 {
                    release.first_boundary = release.first_boundary.saturating_add(1);
                }
                self.first_caller_off = Some(release.at);
                self.minimum_release = Some(MinimumReleaseContinuation {
                    startup_end: onset.at + u64::from(onset.duration),
                    caller_end: self.scope_end,
                    step: 0,
                });
                self.release = Some(release);
                self.release_span_end = onset.at + u64::from(onset.duration);
                self.release_span_cause = ReleaseBoundaryCause::Scope;
                self.release_target_db = release.attenuation(release.at + 1);
                self.pan_position = 0;
                self.pan_duration = onset.duration;
                self.pan_continuation = 0;
                self.set_controls_inner(self.controls);
                self.snap_pan();
                self.update_pan_stride();
            } else if let Some(onset) = self.onset
                && let Some(mut release) = self.release
                && self.region.modulation.release == 0.
                && release.at >= onset.at.saturating_add(u64::from(onset.duration))
                && release.at < self.scope_end
            {
                // A following release does not take the completed startup's
                // full-sustain endpoint. Its first-caller origin still governs
                // subsequent subspans; only actual off fills their step.
                release.minimum_startup = true;
                if release.first_boundary != 0 {
                    release.first_boundary = release.first_boundary.saturating_add(1);
                }
                self.first_caller_off = Some(release.at);
                self.minimum_release = Some(MinimumReleaseContinuation {
                    startup_end: onset.at + u64::from(onset.duration),
                    caller_end: self.scope_end,
                    step: 0,
                });
                self.release = Some(release);
                self.release_span_end = onset.at + u64::from(onset.duration);
                self.release_span_cause = ReleaseBoundaryCause::Scope;
                self.release_target_db = 0.;
                self.pan_position = 0;
                self.pan_duration = onset.duration;
                self.pan_continuation = 0;
                self.set_controls_inner(self.controls);
                self.snap_pan();
                self.update_pan_stride();
            }
        }
        if !output.is_empty() {
            self.finite_filter_output_stage &= channels == 2
                && matches!(rate as u32, 22050 | 44100 | 48000)
                && self.dm_sampler
                && self.dm_filter
                && self.dm_lfo_windows32
                && self.dm_coefficients
                && self.finite_filter.is_some();
        }
        self.pitch_lfo_cc1_actual = (actual_controls.modulation * 127.).round() as u8;
        if !output.is_empty() && self.pitch_lfo_cc1_from.is_none() {
            // Include same-frame actual dispatch before positive consumption.
            self.pitch_lfo_cc1_from = Some(self.pitch_lfo_cc1_actual);
        }
        // Same-frame actual dispatch can follow voice creation/planning.
        // Freeze the actual channel byte at the first positive render only;
        // previews and zero renders cannot establish it. Leading silent source
        // frames still count as rendered frames once this clock starts.
        if !output.is_empty() && !self.pitch_lfo_cc1_started {
            self.pitch_lfo_cc1_initial = self.pitch_lfo_cc1_actual;
            self.pitch_lfo_cc1_started = true;
        }

        // A consumed source cannot restart when a later caller or control leaves
        // the supported profile. Keep only its musical identity until actual off.
        if self.short_loop_consumed || self.eg2_attack_consumed {
            if output.is_empty() {
                return true;
            }
            self.clock = self.clock.saturating_add((output.len() / channels) as u64);
            return self.amp.segment < RELEASE;
        }
        self.refresh_attack_controls(actual_controls);
        // At a completed boundary retain the old target until snap/carry below.
        if self.segmented_lfo() && self.lfo_segment_end > self.clock {
            let controls = self.forecast_controls(actual_controls, self.lfo_segment_end);
            self.set_controls_inner(controls);
        }
        let bend_plan = if channels == 2 {
            self.bend_plan()
        } else {
            None
        };
        if let Some((_, increment, stride)) = bend_plan
            && increment != 0.
            && !output.is_empty()
        {
            self.pan_stride = self.pan_stride.min(stride as u32);
        }
        if self
            .onset
            .is_some_and(|r| self.clock >= r.at + u64::from(r.duration))
        {
            self.onset = None;
        }
        let frames = output.len() / channels;
        let mut frame = 0;
        while frame < frames {
            if self.decay_carry.is_some_and(|d| self.clock >= d.end()) {
                self.finish_decay_carry();
            }
            if self.decay.is_some() && self.release.is_none() && self.clock == self.decay_span_end {
                self.snap_pan();
                if self.decay.is_some_and(|d| self.clock >= d.end()) {
                    self.decay = None;
                    self.decay_target_db = 0.;
                    self.set_controls_inner(self.controls);
                    self.snap_pan();
                } else {
                    self.plan_decay_span();
                }
            }
            if self.release_actual_slices
                && self.clock == self.release_dm_end
                && self.clock < self.release_outer_end
            {
                if self.release.is_some()
                    || (self.attack.is_some() && self.clock == self.attack_span_end)
                {
                    self.snap_pan();
                }
                self.release_dm_start = self.clock;
                self.release_dm_end = self
                    .clock
                    .saturating_add(self.release_step_frames)
                    .min(self.release_outer_end);
                if let Some(at) = self.deferred_off {
                    if at <= self.release_dm_end.saturating_add(1) {
                        self.deferred_off = None;
                        self.plan_note_off(at, rate);
                    }
                } else if self.release.is_some() {
                    self.plan_release_span();
                }
                self.refresh_attack_controls(actual_controls);
            }
            if self.release.is_none()
                && self.attack.is_some_and(|a| self.clock >= a.at + a.duration)
            {
                let minimum_startup = self.attack_actual_slices && self.amp.parameters.attack == 0.;
                self.attack = None;
                self.attack_target_db = 0.;
                self.amp.segment = 5;
                self.amp.level = 1.;
                self.amp.slope = 0.;
                self.amp.remaining = i32::MAX;
                if let Some(duration) = self.dm_decay_duration {
                    let units = self.sustain_units();
                    self.decay = Some(DecayTrajectory {
                        at: self.clock,
                        units,
                        remaining: (duration * units / 1000).max(1),
                    });
                    if self.decay_scope_left {
                        self.snap_pan();
                        self.activate_decay_carry();
                    }
                }
                // Sustain no longer belongs to the preceding attack slice.
                self.pan_continuation = 0;
                self.set_controls(self.controls);
                self.snap_pan();
                if minimum_startup && self.clock < self.attack_plan_end {
                    // Startup and the remaining controller ramp have distinct
                    // target horizons. Keep the actual caller endpoint.
                    self.pan_position = 0;
                    self.pan_duration = (self.attack_plan_end - self.clock) as u32;
                    let controls = self.forecast_controls(actual_controls, self.attack_plan_end);
                    self.set_controls_inner(controls);
                }
                self.plan_decay_span();
            }
            if self.attack_actual_slices
                && self.attack.is_some()
                && self.release.is_none()
                && self.clock == self.attack_span_end
                && self.clock < self.attack_plan_end
            {
                self.snap_pan();
                self.pan_from = [self.pan_left, self.pan_right, self.pan_mono];
                self.ramp_raw_from = self.ramp_raw_current;
                self.pan_continuation = 0;
                self.plan_attack_span();
                self.refresh_attack_controls(actual_controls);
            }
            if self.release.is_some()
                && self.clock == self.release_span_end
                && self.clock
                    < if self.release_actual_slices {
                        self.release_dm_end
                    } else {
                        self.scope_end
                    }
            {
                self.snap_pan();
                if self.release_actual_slices {
                    self.release_dm_start = self.clock;
                    self.release_dm_end = self
                        .clock
                        .saturating_add(self.release_step_frames)
                        .min(self.release_outer_end);
                }
                if self.has_dm_lfo()
                    && self.scope_frames > 256
                    && self.clock == self.lfo_segment_end
                {
                    self.plan_lfo_segment();
                }
                self.plan_release_span();
                self.refresh_attack_controls(actual_controls);
            }
            if self.has_dm_lfo()
                && self.scope_frames > 256
                && self.clock == self.lfo_segment_end
                && self.clock < self.scope_end
            {
                self.snap_pan();
                self.pan_from = [self.pan_left, self.pan_right, self.pan_mono];
                self.ramp_raw_from = self.ramp_raw_current;
                self.pan_position = 0;
                self.pan_continuation = 0;
                self.plan_lfo_segment();
                self.set_controls(self.controls);
                self.plan_release_span();
            }
            if self.has_dm_lfo()
                && self.region.dm_lfo_delay.is_some()
                && self.clock == self.lfo_start()
                && self.clock < self.scope_end
            {
                self.pan_from = [self.pan_left, self.pan_right, self.pan_mono];
                self.ramp_raw_from = self.ramp_raw_current;
                self.pan_position = 0;
                self.pan_duration = (self.scope_end - self.clock).max(1) as u32;
                self.pan_continuation = 0;
                self.set_controls(self.controls);
            }
            if self.segmented_lfo() {
                let controls = self.forecast_controls(actual_controls, self.lfo_segment_end);
                self.set_controls_inner(controls);
            }
            let exits_loop = self.release.is_some_and(|r| r.dm_loop_exit)
                && self.pan_lifecycle_target[0].max(self.pan_lifecycle_target[1]) < (1. / 32768.);
            let short_loop = self.short_loop_passthrough(rate, channels);
            let looping = self.loop_start < self.loop_end && !exits_loop && !short_loop;
            let mut block = (frames - frame).min(64);
            let eg2_attack_plan =
                if channels == 2 && Self::eg2_attack_source_controls(actual_controls) {
                    self.eg2_attack_plan()
                } else {
                    None
                };
            if let Some((_, _, _, _, end)) = eg2_attack_plan {
                block = block.min(end.saturating_sub(self.clock) as usize);
            }
            if self.release_actual_slices && self.release_dm_end > self.clock {
                block = block.min((self.release_dm_end - self.clock) as usize);
            }

            if self.has_dm_lfo() && self.scope_frames > 256 && self.lfo_segment_end > self.clock {
                block = block.min((self.lfo_segment_end - self.clock) as usize);
            }
            if self.has_dm_lfo() && self.clock < self.lfo_start() {
                block = block.min((self.lfo_start() - self.clock) as usize);
            }
            if let Some(carry) = self.decay_carry
                && carry.end() > self.clock
            {
                block = block.min((carry.end() - self.clock) as usize);
            }
            if self.decay.is_some() && self.decay_span_end > self.clock {
                block = block.min((self.decay_span_end - self.clock) as usize);
            }
            if self.attack.is_some() && self.attack_span_end > self.clock {
                block = block.min((self.attack_span_end - self.clock) as usize);
            }
            if self.release.is_some() && self.release_span_end > self.clock {
                block = block.min((self.release_span_end - self.clock) as usize);
            }
            if self.has_fixed_pitch_lfo() {
                self.update_pan_stride();
                self.plan_fixed_pitch_lfo_segment();
                let (_, endpoint) = self.fixed_pitch_lfo_bounds();
                if endpoint > self.clock {
                    block = block.min((endpoint - self.clock) as usize);
                }
            }
            let fixed_pitch_lfo = self.fixed_pitch_lfo_plan();
            if let Some((_, _, stride, _)) = fixed_pitch_lfo {
                self.pan_stride = self.pan_stride.min(stride as u32);
            }
            // Only a positive render in the supported actual caller shares
            // its EG2 pitch grain with downstream gain consumption. Preserve
            // the existing pan counter, phase, endpoint and update order.
            let eg2_pitch_plan =
                if channels == 2 && Self::eg2_attack_source_controls(actual_controls) {
                    self.eg2_attack_release_plan(rate)
                } else {
                    None
                }
                .or_else(|| self.eg2_consumption_plan(rate, channels));
            if let Some(plan) = eg2_pitch_plan {
                self.pan_stride = self.pan_stride.min(plan.pitch_stride() as u32);
            }
            self.plan_fixed_pitch_gain(fixed_pitch_lfo.map_or(512, |p| p.2));
            let pitch_mod = self.mod_lfo.level * self.region.mod_lfo_pitch as f32
                + self.vib_lfo.level * self.region.vib_lfo_pitch as f32
                + self.modulation.level * self.region.mod_env_pitch as f32;
            let ratio = if let Some(ratio) = self.dm_eg2_ratio(rate, channels) {
                ratio
            } else if self.dm_sampler && pitch_mod == 0. && self.controls.pitch == 8192 {
                // Windows DirectMusic static tuning separately quantizes semitone and
                // signed-cent factors before pitch and source/output-rate rounding.
                // Truncate octave and semitone decomposition toward zero.
                let cents = (self.pitch_input - f64::from(self.region.root) * 100.).round();
                let octave = (cents / 1200.).trunc();
                let remaining = cents - octave * 1200.;
                let semitones = (remaining / 100.).trunc();
                let fine = remaining - semitones * 100.;
                let quantized = |c: f64| {
                    let o = (c / 1200.).floor();
                    let m = (2f64.powf(c.rem_euclid(1200.) / 1200.) * 4096.).floor();
                    (m * 2f64.powf(o)).floor() / 4096.
                };
                let pitch =
                    (quantized(semitones * 100.) * quantized(fine) * 2f64.powf(octave) * 4096.)
                        .floor()
                        / 4096.;
                (pitch * f64::from(self.region.sample_rate) / f64::from(rate) * 4096.).floor()
                    / 4096.
            } else {
                // Bend and modulation keep the prior path; their Windows DirectMusic
                // rounding is not reproduced.
                2f64.powf((self.pitch_input + f64::from(pitch_mod)) / 1200.) * self.pitch_factor
            };
            let note_gain = gain(
                self.gain_db
                    + if self.pitch_gain_end > self.clock {
                        self.region.attenuation
                    } else {
                        0.
                    }
                    - if self.dm_velocity {
                        0.
                    } else {
                        self.velocity_legacy_db
                    }
                    + if self.has_dm_lfo() {
                        0.
                    } else {
                        self.mod_lfo.level * (self.region.mod_lfo_volume as f32 * 0.1)
                    },
            );
            let amplitude = note_gain
                * if self.release.is_some() || self.attack.is_some() || self.decay.is_some() {
                    1.
                } else {
                    self.amp.level
                };
            self.amp.process(block, rate);
            if self.region.mod_env_pitch != 0 {
                self.modulation.process(block, rate);
            }
            if self.region.mod_lfo_pitch != 0 || self.region.mod_lfo_volume != 0 {
                self.mod_lfo.process(block);
            }
            if self.region.vib_lfo_pitch != 0 {
                self.vib_lfo.process(block);
            }
            for index in frame..frame + block {
                if looping && self.dm_sampler && self.position >= (self.loop_end + 1) as f64 {
                    self.position -= (self.loop_end - self.loop_start + 1) as f64;
                    // Bounded modulo also handles pitches that jump more than
                    // a whole loop in one frame without out-of-range reads.
                    if self.position >= (self.loop_end + 1) as f64 {
                        self.position = self.loop_start as f64
                            + (self.position - self.loop_start as f64)
                                % ((self.loop_end - self.loop_start + 1) as f64);
                    }
                }
                // Retain the terminal guard frame after the decoded wave.
                if self.position >= (self.region.samples.len() + 1) as f64
                    && self.finite_filter.is_none()
                {
                    break;
                }
                let pos = self.position as usize;
                let next = if looping && pos >= self.loop_end && !self.dm_sampler {
                    self.loop_start
                } else {
                    pos + 1
                };
                let alpha = (self.position - pos as f64) as f32;
                // Windows DirectMusic interpolation reads the next source sample before
                // wrapping. At wave EOF its loop guard contains the loop-start
                // sample; a nonlooping source has a zero guard.
                let sample = |index: usize| {
                    self.region.samples.get(index).copied().unwrap_or_else(|| {
                        if (exits_loop || (self.dm_sampler && (looping || short_loop)))
                            && self.region.looping
                            && index == self.region.samples.len()
                        {
                            self.region
                                .samples
                                .get(self.loop_start)
                                .copied()
                                .unwrap_or(0.)
                        } else {
                            0.
                        }
                    })
                };
                let value = sample(pos) * (1. - alpha) + sample(next) * alpha;
                // Windows DirectMusic stereo downloads leave absent/unlimited filters bypassed.
                // Mono output uses the C library's DSP behavior.
                // Preserve source/filter state before EOF; after decoded EOF
                // emit zero without synthesizing a zero-input filter tail.
                // Position, clock, pending off and voice identity still advance.
                let common_stage = self.finite_filter_output_stage;
                let value = if common_stage && self.position >= self.region.samples.len() as f64 {
                    0.
                } else if channels == 2 && self.finite_filter.is_some() {
                    self.finite_filter.as_mut().unwrap().process(value)
                } else if channels == 2 && self.dm_filter && !self.region.filter_enabled {
                    value
                } else {
                    self.filter.process(value)
                };
                if !common_stage {
                    self.advance_pan();
                }
                let amplitude = amplitude
                    * self.carried_decay_gain(self.clock + (index - frame) as u64)
                    * self
                        .onset
                        .map_or(1., |r| r.level(self.clock + (index - frame) as u64));
                if channels == 1 {
                    output[index] += value * (amplitude * self.pan_mono);
                } else {
                    let gain_frame = self.clock + (index - frame) as u64;
                    let fallback_coefficients = [self.pan_left, self.pan_right];
                    let coefficients = self
                        .fixed_pitch_gain_at(gain_frame)
                        .unwrap_or(fallback_coefficients);
                    output[index * 2] += value * (amplitude * coefficients[0]);
                    output[index * 2 + 1] += value * (amplitude * coefficients[1]);
                }
                if common_stage {
                    self.advance_pan();
                }
                let step = if let Some((start, increment, stride, begin, _)) = eg2_attack_plan {
                    let elapsed = self
                        .clock
                        .saturating_add((index - frame) as u64)
                        .saturating_sub(begin);
                    ((start + increment * ((elapsed + 1) / stride) as f64) * 4096.).floor() / 4096.
                } else if let Some(step) = eg2_pitch_plan
                    .and_then(|plan| self.eg2_step(plan, self.clock + (index - frame) as u64))
                {
                    step
                } else if let Some((start, increment, stride, begin)) = fixed_pitch_lfo {
                    let elapsed = self
                        .clock
                        .saturating_add((index - frame) as u64)
                        .saturating_sub(begin);
                    let groups = (elapsed + 1) / stride;
                    ((start + increment * groups as f64) * 4096.).floor() / 4096.
                } else {
                    bend_plan.map_or(ratio, |(start, increment, stride)| {
                        let elapsed = self
                            .clock
                            .saturating_add((index - frame) as u64)
                            .saturating_sub(self.bend_begin);
                        let groups = (elapsed + 1) / stride;
                        ((start + increment * groups as f64) * 4096.).floor() / 4096.
                    })
                };
                self.position += step;
                if looping && !self.dm_sampler && self.position >= (self.loop_end + 1) as f64 {
                    self.position -= (self.loop_end - self.loop_start + 1) as f64;
                    // Bounded modulo also handles pitches that jump more than
                    // a whole loop in one frame without out-of-range reads.
                    if self.position >= (self.loop_end + 1) as f64 {
                        self.position = self.loop_start as f64
                            + (self.position - self.loop_start as f64)
                                % ((self.loop_end - self.loop_start + 1) as f64);
                    }
                }
            }
            if ((!looping || !self.dm_sampler)
                && self.finite_filter.is_none()
                && self.position >= (self.region.samples.len() + 1) as f64)
                || (self.amp.done() && !exits_loop)
                || (exits_loop && self.clock.saturating_add(block as u64) >= self.release_span_end)
            {
                if short_loop && self.position >= (self.region.samples.len() + 1) as f64 {
                    self.short_loop_consumed = true;
                }
                if self.eg2_attack_owned && self.position >= (self.region.samples.len() + 1) as f64
                {
                    self.eg2_attack_consumed = true;
                }
                if (exits_loop || short_loop || self.eg2_attack_consumed)
                    && self.amp.segment < RELEASE
                {
                    // Forecast or short-loop audio can end before the musical off.
                    // Retain its identity silently until actual dispatch, so
                    // that off cannot consume a later overlapping same key.
                    self.clock = self.clock.saturating_add((frames - frame) as u64);
                    return true;
                }
                return false;
            }
            frame += block;
            self.clock = self.clock.saturating_add(block as u64);
        }
        true
    }
}
