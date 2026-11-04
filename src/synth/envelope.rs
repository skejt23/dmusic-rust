//! Envelope, filter and LFO formulas translated from the dmusic synthesizer.
use super::prepare::EnvelopeParameters;

pub(super) const RELEASE: u8 = 6;
const DONE: u8 = 7;
#[derive(Clone, Debug)]
pub(super) struct Envelope {
    pub level: f32,
    pub slope: f32,
    pub remaining: i32,
    pub segment: u8,
    pub parameters: EnvelopeParameters,
    exponential: bool,
    amplitude: bool,
    velocity: u8,
}
impl Envelope {
    pub fn new(parameters: EnvelopeParameters, amplitude: bool, velocity: u8, rate: f32) -> Self {
        let mut out = Self {
            level: 0.,
            slope: 0.,
            remaining: 0,
            segment: 0,
            parameters,
            exponential: false,
            amplitude,
            velocity,
        };
        out.next(0, rate);
        out
    }
    pub fn release_samples(&self, rate: f32) -> i32 {
        ((if self.parameters.release <= 0. {
            0.01
        } else {
            self.parameters.release
        }) * rate) as i32
    }
    pub fn end(&mut self, rate: f32, quick: bool) {
        if quick {
            self.parameters.release = 0.;
        }
        self.next(5, rate);
    }
    pub fn done(&self) -> bool {
        self.segment == DONE
    }
    fn next(&mut self, mut from: u8, rate: f32) {
        loop {
            match from {
                0 => {
                    self.remaining = (self.parameters.delay * rate) as i32;
                    if self.remaining > 0 {
                        self.segment = 1;
                        self.exponential = false;
                        self.level = 0.;
                        self.slope = 0.;
                        return;
                    }
                }
                1 => {
                    self.remaining = (self.parameters.attack * rate) as i32;
                    if self.remaining > 0 {
                        if !self.amplitude {
                            self.remaining = (self.parameters.attack
                                * ((145 - i32::from(self.velocity)) as f32 / 144.)
                                * rate) as i32;
                        }
                        self.remaining = self.remaining.max(1);
                        self.segment = 2;
                        self.exponential = false;
                        self.level = 0.;
                        self.slope = 1. / self.remaining as f32;
                        return;
                    }
                }
                2 => {
                    self.remaining = (self.parameters.hold * rate) as i32;
                    if self.remaining > 0 {
                        self.segment = 3;
                        self.exponential = false;
                        self.level = 1.;
                        self.slope = 0.;
                        return;
                    }
                }
                3 => {
                    self.remaining = (self.parameters.decay * rate) as i32;
                    if self.remaining > 0 {
                        self.segment = 4;
                        self.level = 1.;
                        if self.amplitude {
                            let mystery = -9.226 / self.remaining as f32;
                            self.slope = mystery.exp();
                            self.exponential = true;
                            if self.parameters.sustain > 0. {
                                self.remaining = (f64::from(self.parameters.sustain).ln()
                                    / f64::from(mystery))
                                    as i32;
                            }
                        } else {
                            self.slope = -1. / self.remaining as f32;
                            self.remaining = (self.parameters.decay
                                * (1. - self.parameters.sustain)
                                * rate) as i32;
                            self.exponential = false;
                        }
                        return;
                    }
                }
                4 => {
                    self.segment = 5;
                    self.level = self.parameters.sustain;
                    self.slope = 0.;
                    self.remaining = i32::MAX;
                    self.exponential = false;
                    return;
                }
                5 => {
                    self.segment = RELEASE;
                    self.remaining = self.release_samples(rate).max(1);
                    if self.amplitude {
                        self.slope = (-9.226 / self.remaining as f32).exp();
                        self.exponential = true;
                    } else {
                        self.slope = -self.level / self.remaining as f32;
                        self.exponential = false;
                    }
                    return;
                }
                _ => {
                    self.segment = DONE;
                    self.exponential = false;
                    self.level = 0.;
                    self.slope = 0.;
                    self.remaining = 0x7ffffff;
                    return;
                }
            }
            from += 1;
        }
    }
    pub fn process(&mut self, n: usize, rate: f32) {
        if self.slope != 0. {
            if self.exponential {
                self.level *= self.slope.powf(n as f32);
            } else {
                self.level += self.slope * n as f32;
            }
        }
        self.remaining = self.remaining.saturating_sub(n as i32);
        if self.remaining <= 0 {
            self.next(self.segment, rate);
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Lowpass {
    q_inv: f64,
    a0: f64,
    a1: f64,
    b1: f64,
    b2: f64,
    z1: f64,
    z2: f64,
    pub active: bool,
}
impl Lowpass {
    pub fn new(cutoff: f32, q: i32) -> Self {
        let mut out = Self {
            q_inv: 1. / 10f64.powf(f64::from(q as f32 / 10. / 20.)),
            ..Self::default()
        };
        out.setup(cutoff);
        out
    }
    pub fn setup(&mut self, cutoff: f32) {
        self.active = cutoff < 0.499;
        if !self.active {
            return;
        }
        let k = (std::f64::consts::PI * f64::from(cutoff)).tan();
        let kk = k * k;
        let norm = 1. / (1. + k * self.q_inv + kk);
        self.a0 = kk * norm;
        self.a1 = 2. * self.a0;
        self.b1 = 2. * (kk - 1.) * norm;
        self.b2 = (1. - k * self.q_inv + kk) * norm;
    }
    pub fn process(&mut self, input: f32) -> f32 {
        if !self.active {
            return input;
        }
        let input = f64::from(input);
        let out = input * self.a0 + self.z1;
        self.z1 = input * self.a1 + self.z2 - self.b1 * out;
        self.z2 = input * self.a0 - self.b2 * out;
        out as f32
    }
}

pub(super) fn hertz(cents: f32) -> f32 {
    8.176 * 2f32.powf(cents / 1200.)
}
#[derive(Clone, Debug)]
pub(super) struct Lfo {
    remaining: i32,
    pub level: f32,
    delta: f32,
}
impl Lfo {
    pub fn new(delay: f32, cents: i32, rate: f32) -> Self {
        Self {
            remaining: (delay * rate) as i32,
            level: 0.,
            delta: 4. * hertz(cents as f32) / rate,
        }
    }
    pub fn process(&mut self, n: usize) {
        if self.remaining > n as i32 {
            self.remaining -= n as i32;
            return;
        }
        self.level += self.delta * n as f32;
        if self.level > 1. {
            self.delta = -self.delta;
            self.level = 2. - self.level;
        } else if self.level < -1. {
            self.delta = -self.delta;
            self.level = -2. - self.level;
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FiniteFilterCoefficients {
    a: f64,
    b: f64,
    d: f64,
}
impl FiniteFilterCoefficients {
    fn endpoint(hz: f64, q: i32) -> Option<(f64, f64, f64)> {
        let bucket = (q + 7).div_euclid(15);
        let g = 10f64.powf(-15. * f64::from(bucket) / 400.);
        let r = 1. / (g * g);
        let target = (4. * hz / 48000.).powi(2);
        if !target.is_finite() || target >= r {
            return None;
        }
        let ab = |alpha: f64| {
            let w =
                alpha * alpha * (r * r + r * ((r * r - 1.) * (1. - alpha * alpha)).max(0.).sqrt())
                    / (1. + (r * r - 1.) * alpha * alpha);
            (2. * (1. - w) / (1. + alpha), -(1. - alpha) / (1. + alpha))
        };
        let (mut lo, mut hi) = (0., 1. / r);
        for _ in 0..60 {
            let mid = (lo + hi) / 2.;
            let (a, b) = ab(mid);
            let mag = (1. - a - b) / ((1. + b).powi(2) + a * a).sqrt();
            if mag < target {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let (a, b) = ab((lo + hi) / 2.);
        Some((a, b, g))
    }
    pub fn new(cutoff: i32, q: i32, rate: f32) -> Option<Self> {
        let adjustment = (1200. * (f64::from(rate) / 48000.).log2()).floor();
        let c = f64::from(cutoff) - adjustment;
        // 32-bit Windows DirectMusic saturates at these natural endpoints.
        // This contiguous quantized-Q range is supported at 22,050 Hz only.
        // Other rates and Q buckets keep the generic generator behavior.
        let cap = if rate == 22050. && (0..128).contains(&q) {
            const NODES: [u8; 9] = [82, 84, 85, 86, 87, 87, 88, 88, 88];
            Some(4335. + 100. * f64::from(NODES[((q + 7) / 15) as usize]))
        } else {
            None
        };
        let c = cap.map_or(c, |cap| c.min(cap));
        let lower = 4335. + 100. * ((c - 4335.) / 100.).floor();
        let upper = cap.map_or(lower + 100., |cap| (lower + 100.).min(cap));
        let w = (c - lower) / 100.;
        let (a0, b0, g) = Self::endpoint(100. * 2f64.powf((lower - 4335.) / 1200.), q)?;
        let (a1, b1) = if upper == lower {
            (a0, b0)
        } else {
            let (a, b, _) = Self::endpoint(100. * 2f64.powf((upper - 4335.) / 1200.), q)?;
            (a, b)
        };
        let a = (1. - w) * a0 + w * a1;
        let b = (1. - w) * b0 + w * b1;
        let d = (1. - a - b) * g;
        if ![a, b, d].iter().all(|v| v.is_finite())
            || b.abs() >= 1.
            || 1. - a - b <= 0.
            || 1. + a - b <= 0.
        {
            return None;
        }
        Some(Self { a, b, d })
    }
}
#[derive(Clone, Debug)]
pub(super) struct RoundedFiniteFilter {
    a: f64,
    b: f64,
    d: f64,
    s1: i64,
    s2: i64,
}
impl RoundedFiniteFilter {
    pub fn from_coefficients(coefficients: FiniteFilterCoefficients) -> Self {
        let FiniteFilterCoefficients { a, b, d } = coefficients;
        Self {
            a,
            b,
            d,
            s1: 0,
            s2: 0,
        }
    }
    pub fn process(&mut self, input: f32) -> f32 {
        let round = |v: f64| -> Option<i64> {
            let n = (v + 0.5).floor();
            (n.is_finite() && n.abs() < (1u64 << 50) as f64).then_some(n as i64)
        };
        let Some(x) = round(self.d * f64::from(input) * 32768.) else {
            return f32::NAN;
        };
        let Some(y) = round(self.a * self.s1 as f64) else {
            return f32::NAN;
        };
        let Some(z) = round(self.b * self.s2 as f64) else {
            return f32::NAN;
        };
        let Some(s) = x.checked_add(y).and_then(|v| v.checked_add(z)) else {
            return f32::NAN;
        };
        if s.unsigned_abs() > 1u64 << 50 {
            return f32::NAN;
        }
        self.s2 = self.s1;
        self.s1 = s;
        s as f32 / 131072.
    }
}
