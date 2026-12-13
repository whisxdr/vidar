//! Dry/wet mixing with delay compensation.
//!
//! The wet path (the neural model and the gate's look-ahead) delays audio; the dry path is
//! delayed by the same amount so the two line up sample for sample and do not comb filter
//! when mixed. A change of delay is crossfaded, and the wet share moves in a straight
//! line, so neither steps and clicks.

use std::f32::consts::PI;

use crate::FRAME_SIZE;

/// Samples over which the dry tap moves to a new delay (10 ms): long enough to hide the
/// crossfade, short enough that a model swap is not heard as an echo.
pub const DELAY_FADE_SAMPLES: usize = FRAME_SIZE;
/// Samples over which the wet share moves to a new value (15 ms).
pub const WET_RAMP_SAMPLES: usize = 720;

/// Mixes a delayed dry signal with the wet one.
///
/// The dry input is kept in a preallocated ring; nothing allocates after construction, so
/// [`DryWetMixer::process`] is safe on a real-time audio thread.
#[derive(Debug, Clone)]
pub struct DryWetMixer {
    ring: Box<[f32]>,
    mask: usize,
    write: usize,
    /// Delay of the old dry tap, in samples.
    delay: usize,
    /// Delay the dry tap is crossfading to.
    target: usize,
    /// Samples into the crossfade; [`DELAY_FADE_SAMPLES`] once settled.
    fade: usize,
    /// Wet share of the last sample, 0..=1 (1 = fully wet).
    wet: f32,
    /// Wet share being approached.
    wet_to: f32,
    /// Samples left of the wet ramp.
    wet_left: usize,
}

impl DryWetMixer {
    /// A mixer for delays up to `max_delay` samples.
    pub fn new(max_delay: usize) -> Self {
        let cap = (max_delay + 1).next_power_of_two().max(2);
        Self {
            ring: vec![0.0; cap].into_boxed_slice(),
            mask: cap - 1,
            write: 0,
            delay: 0,
            target: 0,
            fade: DELAY_FADE_SAMPLES,
            wet: 1.0,
            wet_to: 1.0,
            wet_left: 0,
        }
    }

    /// The longest delay this mixer can hold.
    pub fn max_delay(&self) -> usize {
        self.mask
    }

    /// Clear the history. The wet share stays where it is.
    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.write = 0;
        self.delay = self.target;
        self.fade = DELAY_FADE_SAMPLES;
        self.wet = self.wet_to;
        self.wet_left = 0;
    }

    /// Line the dry path up with the wet one. A change is crossfaded over
    /// [`DELAY_FADE_SAMPLES`]; longer delays than the mixer holds are clamped.
    pub fn set_delay(&mut self, delay: usize) {
        let delay = delay.min(self.mask);
        if delay == self.target {
            return;
        }
        self.target = delay;
        if self.fade == DELAY_FADE_SAMPLES {
            self.fade = 0;
        }
    }

    /// Wet share of the last processed sample (1 = fully wet).
    pub fn wet(&self) -> f32 {
        self.wet
    }

    /// Whether the last frame passed the wet signal through untouched (fully wet and
    /// settled). When this is true no other processing is needed on the output.
    pub fn is_unity(&self) -> bool {
        self.wet == 1.0 && self.wet_left == 0
    }

    /// Mix `dry` into `wet_frame`, moving the wet share towards `wet_target` (0 = fully
    /// dry, 1 = fully wet) over [`WET_RAMP_SAMPLES`]. `dry` is the signal before the wet
    /// path; `wet_frame` is the same frame after it, and is left bit for bit untouched
    /// while fully wet.
    pub fn process(&mut self, dry: &[f32], wet_frame: &mut [f32], wet_target: f32) {
        let target = wet_target.clamp(0.0, 1.0);
        if target != self.wet_to {
            self.wet_to = target;
            self.wet_left = WET_RAMP_SAMPLES;
        }
        let cap = self.mask + 1;
        let n = dry.len().min(wet_frame.len());
        for i in 0..n {
            self.ring[self.write] = dry[i];
            if self.wet_left > 0 {
                self.wet += (self.wet_to - self.wet) / self.wet_left as f32;
                self.wet_left -= 1;
                if self.wet_left == 0 {
                    self.wet = self.wet_to;
                }
            }
            let old = self.ring[(self.write + cap - self.delay) & self.mask];
            let dry_sample = if self.fade < DELAY_FADE_SAMPLES {
                let new = self.ring[(self.write + cap - self.target) & self.mask];
                let t = (self.fade + 1) as f32 / DELAY_FADE_SAMPLES as f32;
                let k = 0.5 - 0.5 * (PI * t).cos();
                self.fade += 1;
                if self.fade == DELAY_FADE_SAMPLES {
                    self.delay = self.target;
                }
                old + (new - old) * k
            } else {
                old
            };
            if self.wet < 1.0 {
                wet_frame[i] = dry_sample + (wet_frame[i] - dry_sample) * self.wet;
            }
            self.write = (self.write + 1) & self.mask;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                (0.6 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48_000.0).sin()) as f32
            })
            .collect()
    }

    /// Fully wet leaves the frame bit for bit alone, even while the delay moves.
    #[test]
    fn fully_wet_is_bit_exact() {
        let x = sine(FRAME_SIZE * 4);
        let mut m = DryWetMixer::new(2880);
        for (i, chunk) in x.chunks(FRAME_SIZE).enumerate() {
            if i == 1 {
                m.set_delay(960);
            }
            if i == 2 {
                m.set_delay(2400);
            }
            let mut out = chunk.to_vec();
            let before = out.clone();
            m.process(chunk, &mut out, 1.0);
            assert_eq!(before, out, "frame {i}");
            assert!(m.is_unity());
        }
    }

    /// Fully dry is the input delayed by exactly `delay` samples, once the tap settled.
    #[test]
    fn fully_dry_is_the_delayed_input() {
        let d = 480;
        let x = sine(FRAME_SIZE * 6);
        let mut m = DryWetMixer::new(2880);
        m.set_delay(d);
        // Settle the delay crossfade and the wet ramp on silence first.
        m.process(&[0.0; FRAME_SIZE], &mut [0.0; FRAME_SIZE], 0.0);
        m.process(&[0.0; FRAME_SIZE], &mut [0.0; FRAME_SIZE], 0.0);
        assert_eq!(m.wet(), 0.0, "wet ramps to 0 over 15 ms");
        let mut out = Vec::new();
        for chunk in x.chunks(FRAME_SIZE) {
            let mut buf = chunk.to_vec();
            m.process(chunk, &mut buf, 0.0);
            out.extend(buf);
        }
        for i in d..out.len() {
            assert_eq!(out[i], x[i - d], "sample {i}");
        }
    }

    /// An impulse comes out at the new delay after the crossfade, not at the old one.
    #[test]
    fn delay_change_moves_the_dry_tap() {
        let mut m = DryWetMixer::new(2880);
        m.set_delay(480);
        m.process(&[0.0; FRAME_SIZE], &mut [0.0; FRAME_SIZE], 0.0);
        let mut x = vec![0.0f32; FRAME_SIZE * 4];
        x[FRAME_SIZE] = 1.0;
        m.set_delay(960);
        let mut out = Vec::new();
        for chunk in x.chunks(FRAME_SIZE) {
            let mut buf = chunk.to_vec();
            m.process(chunk, &mut buf, 0.0);
            out.extend(buf);
        }
        let peak = out
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
            .unwrap();
        assert_eq!(peak.0, FRAME_SIZE + 960, "impulse at the new delay");
    }

    /// The wet share moves in a straight line and lands exactly on the target.
    #[test]
    fn wet_ramp_is_linear_and_exact() {
        let mut m = DryWetMixer::new(2880);
        let dry = [0.0f32; FRAME_SIZE];
        let mut buf = [0.0f32; FRAME_SIZE];
        m.process(&dry, &mut buf, 0.0);
        let after_one = m.wet();
        assert!((after_one - (1.0 - FRAME_SIZE as f32 / WET_RAMP_SAMPLES as f32)).abs() < 1e-4);
        m.process(&dry, &mut buf, 0.0);
        assert_eq!(m.wet(), 0.0, "720 samples of ramp, then exact");
        m.process(&dry, &mut buf, 1.0);
        assert!((m.wet() - FRAME_SIZE as f32 / WET_RAMP_SAMPLES as f32).abs() < 1e-4);
        m.process(&dry, &mut buf, 1.0);
        assert_eq!(m.wet(), 1.0);
    }

    #[test]
    fn ring_wraps_around() {
        let mut m = DryWetMixer::new(64);
        m.set_delay(64);
        m.process(&[0.0; FRAME_SIZE], &mut [0.0; FRAME_SIZE], 0.0);
        m.process(&[0.0; FRAME_SIZE], &mut [0.0; FRAME_SIZE], 0.0);
        assert_eq!(m.wet(), 0.0);
        let x: Vec<f32> = (0..1000).map(|i| i as f32).collect();
        let mut out = Vec::new();
        for chunk in x.chunks(64) {
            let mut buf = chunk.to_vec();
            m.process(chunk, &mut buf, 0.0);
            out.extend(buf);
        }
        for i in 64..out.len() {
            assert_eq!(out[i], x[i - 64], "sample {i}");
        }
    }

    /// Two identical but delayed paths mixed 50/50 leave the signal alone: no combing, so the
    /// residual is far below -100 dB.
    #[test]
    fn half_mix_of_aligned_paths_is_exact() {
        let d = FRAME_SIZE;
        let x = sine(FRAME_SIZE * 8);
        let mut m = DryWetMixer::new(2880);
        m.set_delay(d);
        // Settle the delay crossfade on silence, then ramp the wet share to 50%.
        m.process(&[0.0; FRAME_SIZE], &mut [0.0; FRAME_SIZE], 0.5);
        m.process(&[0.0; FRAME_SIZE], &mut [0.0; FRAME_SIZE], 0.5);
        let mut prev = vec![0.0f32; FRAME_SIZE];
        let (mut err, mut energy) = (0.0f64, 0.0f64);
        for (k, chunk) in x.chunks(FRAME_SIZE).enumerate() {
            // The wet path is the dry signal delayed by exactly `d`: here, the frame before.
            let mut wet = prev.clone();
            m.process(chunk, &mut wet, 0.5);
            if k >= 2 {
                for i in 0..FRAME_SIZE {
                    // Mixing two aligned copies must give the delayed input back.
                    let e = f64::from(wet[i]) - f64::from(prev[i]);
                    err += e * e;
                    energy += f64::from(prev[i]) * f64::from(prev[i]);
                }
            }
            prev = chunk.to_vec();
        }
        let residual_db = 10.0 * (err / energy).log10();
        assert!(residual_db < -100.0, "residual {residual_db:.1} dB");
    }
}
