//! State shared between the UI and the audio threads, all lock-free.

use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU32, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};

/// An `f64` in an `AtomicU64`.
#[derive(Debug, Default)]
pub struct AtomicF64(AtomicU64);

impl AtomicF64 {
    pub fn new(v: f64) -> Self {
        Self(AtomicU64::new(v.to_bits()))
    }
    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Relaxed))
    }
    pub fn set(&self, v: f64) {
        self.0.store(v.to_bits(), Relaxed)
    }
}

/// Settings the UI can change while running. Read once per 10 ms frame.
#[derive(Debug)]
pub struct Controls {
    pub muted: AtomicBool,
    /// No app is recording from the virtual microphone: output silence and skip the model,
    /// like `muted`, but without the user having muted anything.
    pub idle: AtomicBool,
    pub denoise: AtomicBool,
    pub high_pass: AtomicBool,
    pub auto_level: AtomicBool,
    pub vad_threshold: AtomicF64,
    pub vad_close_threshold: AtomicF64,
    pub total_gain: AtomicF64,
    pub mic_boost_db: AtomicF64,
    /// Equaliser band gains in dB, low to high.
    pub eq_db: [AtomicF64; vidar_dsp::EQ_BANDS],
    /// Studio sound (compressor, de-esser, saturation) after the equaliser.
    pub studio: AtomicBool,
    /// Auto tone: a learned equaliser correction on top of `eq_db`.
    pub auto_tone: AtomicBool,
    /// Wet share of the mix, 0..=1 (1 = fully processed). The dry part is the microphone
    /// signal, delayed to line up with the processed path.
    pub wet_mix: AtomicF64,
    /// Emergency bypass requested from outside the audio thread (the CPU guard): the
    /// processor goes fully dry while this is set.
    pub emergency_bypass: AtomicBool,
    /// Allow the processor to go fully dry by itself on sustained overload.
    pub overload_bypass: AtomicBool,
}

impl Controls {
    pub fn from_settings(s: &vidar_config::EngineSettings) -> Self {
        Self {
            muted: AtomicBool::new(false),
            idle: AtomicBool::new(false),
            denoise: AtomicBool::new(s.denoise_enabled),
            high_pass: AtomicBool::new(s.high_pass),
            auto_level: AtomicBool::new(s.auto_level),
            vad_threshold: AtomicF64::new(s.gate.threshold),
            vad_close_threshold: AtomicF64::new(s.gate.close_threshold),
            total_gain: AtomicF64::new(s.total_gain),
            mic_boost_db: AtomicF64::new(s.mic_boost_db),
            eq_db: std::array::from_fn(|i| AtomicF64::new(s.eq_db[i])),
            studio: AtomicBool::new(s.studio),
            auto_tone: AtomicBool::new(s.auto_tone),
            wet_mix: AtomicF64::new(s.wet_mix),
            emergency_bypass: AtomicBool::new(false),
            overload_bypass: AtomicBool::new(s.overload_bypass),
        }
    }

    pub fn set_eq(&self, gains_db: [f64; vidar_dsp::EQ_BANDS]) {
        for (a, g) in self.eq_db.iter().zip(gains_db) {
            a.set(g);
        }
    }

    pub fn eq(&self) -> [f64; vidar_dsp::EQ_BANDS] {
        std::array::from_fn(|i| self.eq_db[i].get())
    }

    /// Sensitivity slider: sets the open threshold and the matching close threshold.
    pub fn set_vad_threshold(&self, threshold: f64) {
        self.vad_threshold.set(threshold);
        self.vad_close_threshold
            .set(vidar_config::close_threshold_for(threshold));
    }
}

/// A frame that takes this share of its 10 ms leaves too little room for the rest of the
/// system: counted in [`Meters::slow_frames`].
pub const SLOW_FRAME: f64 = 0.7;

/// One 10 ms hop at 48 kHz, in microseconds.
pub const HOP_US: u32 = 10_000;

/// How many recent frame timings the telemetry ring keeps (a few seconds of audio).
pub const TIMING_RING: usize = 512;

/// A bounded single-producer ring of recent frame processing times, in microseconds.
///
/// The audio thread only stores one value and bumps the index; the consumer copies a window
/// and computes percentiles and the real-time factor. Nothing blocks or allocates on the
/// producer side, and when the ring is full the oldest sample is simply overwritten: the
/// producer never waits. The reader may race with the writer, so the statistics are a close
/// approximation, never a torn value (every slot is atomic).
#[derive(Debug)]
pub struct TimingRing {
    samples_us: [AtomicU32; TIMING_RING],
    written: AtomicU64,
    /// Samples before this index were discarded by [`TimingRing::reset`].
    reset_at: AtomicU64,
}

impl Default for TimingRing {
    fn default() -> Self {
        Self {
            samples_us: std::array::from_fn(|_| AtomicU32::new(0)),
            written: AtomicU64::new(0),
            reset_at: AtomicU64::new(0),
        }
    }
}

/// What the consumer makes of a [`TimingRing`] window.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TimingStats {
    /// Samples in the window (at most [`TIMING_RING`]).
    pub samples: usize,
    pub mean_us: f64,
    pub max_us: u32,
    pub p95_us: u32,
    pub p99_us: u32,
    /// Mean processing time over the 10 ms hop: below 1 keeps up with real time.
    pub rtf: f64,
    /// Samples in the window that took longer than the hop budget.
    pub missed: usize,
}

impl TimingRing {
    /// Audio thread: record one frame's processing time. Never blocks or allocates.
    #[inline]
    pub(crate) fn push(&self, us: u32) {
        let written = self.written.load(Relaxed);
        self.samples_us[(written as usize) & (TIMING_RING - 1)].store(us, Relaxed);
        self.written.store(written.wrapping_add(1), Release);
    }

    /// How many samples have been recorded since start.
    pub fn written(&self) -> u64 {
        self.written.load(Acquire)
    }

    /// Consumer side: throw away what has been recorded so far.
    pub fn reset(&self) {
        let at = self.written.load(Acquire);
        self.reset_at.store(at, Relaxed);
    }

    /// Consumer side: percentiles of the last [`TIMING_RING`] samples after the last reset.
    pub fn stats(&self) -> TimingStats {
        let written = self.written.load(Acquire);
        let first = (written.saturating_sub(TIMING_RING as u64)).max(self.reset_at.load(Acquire));
        let n = (written.saturating_sub(first)) as usize;
        if n == 0 {
            return TimingStats::default();
        }
        let mut buf = [0u32; TIMING_RING];
        for (k, slot) in buf[..n].iter_mut().enumerate() {
            *slot =
                self.samples_us[((first + k as u64) as usize) & (TIMING_RING - 1)].load(Relaxed);
        }
        let window = &mut buf[..n];
        window.sort_unstable();
        let sum: u64 = window.iter().map(|&v| u64::from(v)).sum();
        let pct = |p: usize| window[(n - 1) * p / 100];
        TimingStats {
            samples: n,
            mean_us: sum as f64 / n as f64,
            max_us: window[n - 1],
            p95_us: pct(95),
            p99_us: pct(99),
            rtf: (sum as f64 / n as f64) / f64::from(HOP_US),
            missed: window.iter().filter(|&&v| v > HOP_US).count(),
        }
    }
}

/// Live measurements for meters, the tray icon and the watchdog.
#[derive(Debug, Default)]
pub struct Meters {
    pub speech_prob: AtomicU32,
    pub out_peak_db: AtomicU32,
    pub out_rms_db: AtomicU32,
    pub in_peak_db: AtomicU32,
    /// RMS level of the raw microphone, dBFS: published while paused too, so a level meter
    /// can still follow your voice.
    pub in_rms_db: AtomicU32,
    pub gate_gain: AtomicU32,
    /// Output level per voice band (dBFS, low to high), for the live logo.
    pub bands: [AtomicU32; vidar_dsp::BANDS],
    /// Frames processed since start.
    pub frames: AtomicU64,
    /// Processing time per frame as a share of its 10 ms (f32 bits), smoothed over about
    /// half a second. Above 1 the processor cannot keep up.
    pub load: AtomicU32,
    /// Frames whose processing took more than [`SLOW_FRAME`] of their 10 ms.
    pub slow_frames: AtomicU64,
    /// Capture packets Windows flagged as discontinuous (data lost before we read it).
    pub capture_glitches: AtomicU64,
    /// Render callbacks that found the buffer empty.
    pub underruns: AtomicU64,
    /// Processed frames dropped because the render side did not keep up.
    pub overruns: AtomicU64,
    pub drift_ppm: AtomicI64,
    /// `Instant`-style milliseconds since engine start of the last capture packet.
    pub last_capture_ms: AtomicU64,
    pub errors: AtomicU64,
    /// Wet share of the last processed frame (f32 bits), for the mix meter.
    pub mix_wet: AtomicU32,
    /// Whether the processor is currently bypassing the chain for overload.
    pub bypassed: AtomicBool,
    /// Delay the dry path is lined up with, in samples: the active model's delay plus the
    /// gate's look-ahead.
    pub latency_samples: AtomicU32,
    /// Recent whole-frame processing times, for percentiles and the real-time factor.
    pub timing: TimingRing,
    /// Recent denoiser inference times alone, where the frame ran a model.
    pub timing_model: TimingRing,
    /// Audio queued between capture and render, in samples (written by the render thread).
    pub ring_fill: AtomicU32,
    /// Capture stream buffer size, in samples per channel.
    pub capture_buffer: AtomicU32,
    /// Render stream buffer size, in samples per channel.
    pub render_buffer: AtomicU32,
    /// Set by a stream thread when its device disappeared.
    pub device_lost: AtomicBool,
    /// Set when a stream thread stopped for any reason.
    pub stopped: AtomicBool,
}

fn f32_set(a: &AtomicU32, v: f64) {
    a.store((v as f32).to_bits(), Relaxed)
}
fn f32_get(a: &AtomicU32) -> f64 {
    f64::from(f32::from_bits(a.load(Relaxed)))
}

/// A consistent-enough copy of the meters for display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeterSnapshot {
    pub speech_prob: f64,
    pub out_peak_db: f64,
    pub out_rms_db: f64,
    pub in_peak_db: f64,
    pub in_rms_db: f64,
    pub gate_gain: f64,
    pub bands: [f64; vidar_dsp::BANDS],
    pub frames: u64,
    /// See [`Meters::load`].
    pub load: f64,
    pub slow_frames: u64,
    pub capture_glitches: u64,
    pub underruns: u64,
    pub overruns: u64,
    pub drift_ppm: i64,
    pub errors: u64,
    /// Wet share of the last processed frame, 0..=1.
    pub mix_wet: f64,
    /// True while the processor bypasses the chain for overload.
    pub bypassed: bool,
    /// Dry-path delay in samples (model delay plus gate look-ahead).
    pub latency_samples: u32,
    /// Recent frame timings: mean, max, P95, P99, RTF and deadline misses.
    pub timing: TimingStats,
    /// Recent denoiser inference timings alone.
    pub model_timing: TimingStats,
    /// Audio queued between capture and render, in samples.
    pub ring_fill: u32,
    /// Capture stream buffer size, in samples per channel.
    pub capture_buffer: u32,
    /// Render stream buffer size, in samples per channel.
    pub render_buffer: u32,
}

impl Meters {
    pub fn new() -> Self {
        let m = Self::default();
        for a in [&m.out_peak_db, &m.out_rms_db, &m.in_peak_db, &m.in_rms_db]
            .into_iter()
            .chain(&m.bands)
        {
            f32_set(a, -100.0);
        }
        m
    }

    pub(crate) fn publish(
        &self,
        speech_prob: f64,
        out_peak_db: f64,
        out_rms_db: f64,
        in_peak_db: f64,
        gate_gain: f64,
    ) {
        f32_set(&self.speech_prob, speech_prob);
        f32_set(&self.out_peak_db, out_peak_db);
        f32_set(&self.out_rms_db, out_rms_db);
        f32_set(&self.in_peak_db, in_peak_db);
        f32_set(&self.gate_gain, gate_gain);
        self.frames.fetch_add(1, Relaxed);
    }

    pub(crate) fn publish_input_rms(&self, db: f64) {
        f32_set(&self.in_rms_db, db);
    }

    /// Record how long one frame took, as a share of its 10 ms.
    pub(crate) fn publish_load(&self, share: f64) {
        let smoothed = f32_get(&self.load);
        // About half a second (50 frames) of smoothing.
        f32_set(&self.load, smoothed + (share - smoothed) * 0.02);
        if share > SLOW_FRAME {
            self.slow_frames.fetch_add(1, Relaxed);
        }
    }

    /// The smoothed share of the 10 ms budget one frame currently takes.
    pub fn current_load(&self) -> f64 {
        f32_get(&self.load)
    }

    /// Record the mix state of the last processed frame.
    pub(crate) fn publish_mix(&self, wet: f32, bypassed: bool, latency_samples: usize) {
        self.mix_wet.store(wet.to_bits(), Relaxed);
        self.bypassed.store(bypassed, Relaxed);
        self.latency_samples.store(latency_samples as u32, Relaxed);
    }

    /// Record one frame's processing time, whole frame and model inference alone.
    pub(crate) fn publish_timing(&self, total_us: u32, model_us: u32) {
        self.timing.push(total_us);
        if model_us > 0 {
            self.timing_model.push(model_us);
        }
    }

    /// Throw away the rolling timing window and the deadline-miss count, keeping the
    /// engine running and the cumulative device and error counters.
    pub fn reset_stats(&self) {
        self.timing.reset();
        self.timing_model.reset();
        self.slow_frames.store(0, Relaxed);
    }

    pub(crate) fn publish_bands(&self, bands: &[f64; vidar_dsp::BANDS]) {
        for (a, &db) in self.bands.iter().zip(bands) {
            f32_set(a, db);
        }
    }

    /// Just the band levels, for drawing at the window's frame rate.
    pub fn bands(&self) -> [f64; vidar_dsp::BANDS] {
        std::array::from_fn(|i| f32_get(&self.bands[i]))
    }

    pub fn snapshot(&self) -> MeterSnapshot {
        MeterSnapshot {
            speech_prob: f32_get(&self.speech_prob),
            out_peak_db: f32_get(&self.out_peak_db),
            out_rms_db: f32_get(&self.out_rms_db),
            in_peak_db: f32_get(&self.in_peak_db),
            in_rms_db: f32_get(&self.in_rms_db),
            gate_gain: f32_get(&self.gate_gain),
            bands: self.bands(),
            frames: self.frames.load(Relaxed),
            load: f32_get(&self.load),
            slow_frames: self.slow_frames.load(Relaxed),
            capture_glitches: self.capture_glitches.load(Relaxed),
            underruns: self.underruns.load(Relaxed),
            overruns: self.overruns.load(Relaxed),
            drift_ppm: self.drift_ppm.load(Relaxed),
            errors: self.errors.load(Relaxed),
            mix_wet: f64::from(f32::from_bits(self.mix_wet.load(Relaxed))),
            bypassed: self.bypassed.load(Relaxed),
            latency_samples: self.latency_samples.load(Relaxed),
            timing: self.timing.stats(),
            model_timing: self.timing_model.stats(),
            ring_fill: self.ring_fill.load(Relaxed),
            capture_buffer: self.capture_buffer.load(Relaxed),
            render_buffer: self.render_buffer.load(Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_of_a_known_window() {
        let ring = TimingRing::default();
        for us in 1..=100u32 {
            ring.push(us);
        }
        let s = ring.stats();
        assert_eq!(s.samples, 100);
        assert_eq!(s.max_us, 100);
        assert!(s.p95_us >= 95 && s.p95_us <= 96, "p95 {}", s.p95_us);
        assert!(s.p99_us >= 99, "p99 {}", s.p99_us);
        assert!((s.mean_us - 50.5).abs() < 1e-9);
        assert!((s.rtf - 0.00505).abs() < 1e-9);
        assert_eq!(s.missed, 0);
    }

    #[test]
    fn deadline_misses_are_counted() {
        let ring = TimingRing::default();
        for us in [9_000, 10_001, 10_000, 12_000] {
            ring.push(us);
        }
        let s = ring.stats();
        assert_eq!(s.missed, 2, "strictly over the hop budget");
    }

    #[test]
    fn a_full_ring_keeps_the_most_recent_samples() {
        let ring = TimingRing::default();
        for us in 0..(TIMING_RING as u32 * 2) {
            ring.push(us);
        }
        let s = ring.stats();
        assert_eq!(s.samples, TIMING_RING);
        assert_eq!(s.max_us, TIMING_RING as u32 * 2 - 1);
    }

    #[test]
    fn reset_drops_the_old_window() {
        let ring = TimingRing::default();
        for _ in 0..50 {
            ring.push(1_000);
        }
        ring.reset();
        for _ in 0..10 {
            ring.push(5_000);
        }
        let s = ring.stats();
        assert_eq!(s.samples, 10);
        assert_eq!(s.mean_us, 5_000.0);
    }
}
