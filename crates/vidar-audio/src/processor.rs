//! Capture-side processing: interleaved packets in, processed mono frames out.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::Arc;

use vidar_config::EngineSettings;
use vidar_dsp::{
    levels, process_mono_frame, AdaptiveGate, AutoTone, Denoiser, DryWetMixer, Frame, HighPass,
    Limiter, OutputStage, SpeechLeveler, Studio, TransientSuppressor, VoiceBands, VoiceEq, BANDS,
    FRAME_SIZE,
};

use crate::shared::{Controls, Meters};

/// A model swap: `Some(model)` to switch, `None` to run without one.
pub type ModelSwap = Option<Box<dyn Denoiser>>;

pub struct Processor {
    controls: Arc<Controls>,
    meters: Arc<Meters>,
    hpf: HighPass,
    gate: AdaptiveGate,
    leveler: SpeechLeveler,
    transient: TransientSuppressor,
    eq: VoiceEq,
    studio: Studio,
    auto_tone: AutoTone,
    output: OutputStage,
    mixer: DryWetMixer,
    /// Safety limiter after the mix; only used when the mix is not fully wet.
    mix_limiter: Limiter,
    /// The gate's look-ahead delays audio one frame: part of the dry path's delay.
    gate_lookahead: bool,
    /// Frames left before the emergency bypass may release.
    bypass_hold: u32,
    /// Frames the load has been over the engage threshold.
    bypass_over: u32,
    /// The model is set aside while the chain is fully bypassed.
    bypass_active: bool,
    /// Frames left flushing the model with silence before it is heard again.
    bypass_flush: usize,
    bands: VoiceBands,
    model: Option<Box<dyn Denoiser>>,
    model_rx: Receiver<ModelSwap>,
    retire_tx: SyncSender<Box<dyn Denoiser>>,
    frame: Frame,
    filled: usize,
    was_muted: bool,
    /// Muted frames left in which the model still runs on silence (see `process_frame`).
    mute_flush: usize,
}

/// Longer than the slowest model's delay (DPDFNet, 50 ms = 5 frames), with margin.
const MUTE_FLUSH_FRAMES: usize = 8;

/// Longest dry path: DPDFNet's 2400 samples plus one frame of gate look-ahead.
const MAX_DRY_DELAY: usize = 2880;
/// Above this share of the 10 ms budget frames no longer fit in their time: go fully dry.
const BYPASS_ENGAGE_LOAD: f64 = 1.0;
/// Frames the load must stay over [`BYPASS_ENGAGE_LOAD`] before the bypass engages (5 s), so
/// the CPU guard's model ladder (three one-second checks) is given time to act first.
const BYPASS_ENGAGE_FRAMES: u32 = 500;
/// Stay bypassed until the load has been below this for a while.
const BYPASS_RELEASE_LOAD: f64 = 0.6;
/// Frames the bypass stays engaged after the load drops (5 s), so it does not flap.
const BYPASS_HOLD_FRAMES: u32 = 500;

impl Processor {
    pub fn new(
        settings: &EngineSettings,
        model: Option<Box<dyn Denoiser>>,
        controls: Arc<Controls>,
        meters: Arc<Meters>,
        model_rx: Receiver<ModelSwap>,
        retire_tx: SyncSender<Box<dyn Denoiser>>,
    ) -> Self {
        let mut gate = AdaptiveGate::new(settings.gate);
        gate.recalibrate();
        Self {
            controls,
            meters,
            hpf: HighPass::new(settings.hpf_cutoff_hz, 48_000.0).with_enabled(settings.high_pass),
            gate,
            leveler: {
                let mut l = SpeechLeveler::default();
                l.set_enabled(settings.auto_level);
                l
            },
            transient: TransientSuppressor::default(),
            eq: {
                let mut eq = VoiceEq::new(48_000.0);
                eq.set_gains(settings.eq_db);
                eq
            },
            auto_tone: {
                let mut a = AutoTone::new();
                a.set_enabled(settings.auto_tone);
                a
            },
            studio: {
                let mut s = Studio::new();
                s.set_enabled(settings.studio);
                s
            },
            output: OutputStage::new(),
            mixer: DryWetMixer::new(MAX_DRY_DELAY),
            mix_limiter: Limiter::new(),
            gate_lookahead: settings.gate.lookahead,
            bypass_hold: 0,
            bypass_over: 0,
            bypass_active: false,
            bypass_flush: 0,
            bands: VoiceBands::default(),
            model,
            model_rx,
            retire_tx,
            frame: [0.0; FRAME_SIZE],
            filled: 0,
            was_muted: false,
            mute_flush: 0,
        }
    }

    /// Take interleaved `channels`-channel samples; call `emit` with each finished 480-sample
    /// mono frame. Stereo is averaged; more channels use the first two.
    pub fn push_interleaved(
        &mut self,
        data: &[f32],
        channels: usize,
        emit: &mut dyn FnMut(&Frame),
    ) {
        let ch = channels.max(1);
        for chunk in data.chunks_exact(ch) {
            let s = if ch >= 2 {
                (chunk[0] + chunk[1]) * 0.5
            } else {
                chunk[0]
            };
            self.frame[self.filled] = s;
            self.filled += 1;
            if self.filled == FRAME_SIZE {
                self.filled = 0;
                self.process_frame();
                emit(&self.frame);
            }
        }
    }

    /// Feed `n` frames of silence (Windows flagged the packet silent).
    pub fn push_silence(&mut self, n: usize, emit: &mut dyn FnMut(&Frame)) {
        for _ in 0..n {
            self.frame[self.filled] = 0.0;
            self.filled += 1;
            if self.filled == FRAME_SIZE {
                self.filled = 0;
                self.process_frame();
                emit(&self.frame);
            }
        }
    }

    fn apply_pending_swaps(&mut self) {
        while let Ok(next) = self.model_rx.try_recv() {
            // Swapped-in models are freshly created, so no reset (RNNoise's would allocate).
            let old = std::mem::replace(&mut self.model, next);
            if let Some(old) = old {
                // Free the old model off the audio thread; if nobody collects, drop here.
                if let Err(TrySendError::Full(old) | TrySendError::Disconnected(old)) =
                    self.retire_tx.try_send(old)
                {
                    drop(old);
                }
            }
        }
    }

    fn process_frame(&mut self) {
        self.apply_pending_swaps();
        let c = &self.controls;

        // Muted, or no app is listening: silence, and after a short flush no model work.
        let muted = c.muted.load(Relaxed);
        if muted || c.idle.load(Relaxed) {
            if !self.was_muted {
                self.gate.reset();
                self.hpf.reset();
                self.eq.reset();
                self.studio.reset();
                self.output.reset();
                self.bands.reset();
                self.mixer.reset();
                self.mix_limiter.reset();
                self.bypass_active = false;
                self.bypass_hold = 0;
                self.bypass_over = 0;
                self.bypass_flush = 0;
                self.was_muted = true;
                self.mute_flush = MUTE_FLUSH_FRAMES;
            }
            // Paused (not muted): apps get silence, but the window still shows the raw
            // microphone, so the button moves with your voice and clipping is still caught.
            // The band analysis is cheap next to the model.
            let (in_peak, in_rms, bands) = if muted {
                (-100.0, -100.0, [-100.0; BANDS])
            } else {
                let l = levels(&self.frame);
                (l.peak_db, l.rms_db, self.bands.analyze(&self.frame))
            };
            self.frame.fill(0.0);
            // Run the model on silence for a few frames so its delay line holds no speech from
            // before the mute; otherwise unmuting would replay it. (No reset: RNNoise's allocates.)
            if self.mute_flush > 0 {
                self.mute_flush -= 1;
                if let Some(m) = self.model.as_mut() {
                    m.process_frame(&mut self.frame);
                }
                self.frame.fill(0.0);
            }
            self.meters.publish(0.0, -100.0, -100.0, in_peak, 0.0);
            self.meters.publish_input_rms(in_rms);
            self.meters.publish_bands(&bands);
            return;
        }
        self.was_muted = false;
        // Reading the clock is a few tens of nanoseconds and allocates nothing.
        let started = std::time::Instant::now();
        // The dry path is the microphone signal before anything else touches it.
        let dry = self.frame;

        // Emergency bypass: sustained overload first, with a hold before releasing so the
        // state does not flap. The CPU guard's model ladder runs before this engages.
        let load = self.meters.current_load();
        let external = c.emergency_bypass.load(Relaxed);
        let auto = c.overload_bypass.load(Relaxed);
        if external || (auto && load > BYPASS_ENGAGE_LOAD) {
            self.bypass_over = self.bypass_over.saturating_add(1);
        } else {
            self.bypass_over = 0;
        }
        if external
            || (auto && load > BYPASS_ENGAGE_LOAD && self.bypass_over >= BYPASS_ENGAGE_FRAMES)
        {
            self.bypass_active = true;
            self.bypass_hold = BYPASS_HOLD_FRAMES;
            self.bypass_flush = 0;
        } else if self.bypass_active {
            if load < BYPASS_RELEASE_LOAD {
                self.bypass_hold = self.bypass_hold.saturating_sub(1);
            } else {
                self.bypass_hold = BYPASS_HOLD_FRAMES;
            }
            if self.bypass_hold == 0 {
                self.bypass_active = false;
                // Flush the model's delay line with silence before it is heard again, so the
                // audio from before the bypass is not replayed.
                self.bypass_flush = self.model.as_ref().map_or(MUTE_FLUSH_FRAMES, |m| {
                    (m.delay_samples() / FRAME_SIZE).max(MUTE_FLUSH_FRAMES)
                });
            }
        }
        // While flushing (or ramping down) the output stays dry until the model is clean.
        let bypass_audible = self.bypass_active || self.bypass_flush > 0;
        if self.bypass_flush > 0 {
            self.bypass_flush -= 1;
            let mut silence = [0.0f32; FRAME_SIZE];
            if let Some(m) = self.model.as_mut() {
                m.process_frame(&mut silence);
                m.align_level(-100.0);
            }
        }
        // The model is skipped only once the mix is fully dry; during the 15 ms ramp its
        // output is still heard.
        let dry_only = bypass_audible && self.mixer.wet() == 0.0;

        self.gate.threshold = c.vad_threshold.get();
        self.gate.close_threshold = c.vad_close_threshold.get();

        // The dry path must match the configured processing path, not the bypassed one, so
        // the tap does not move every time the bypass engages.
        let model_delay = if c.denoise.load(Relaxed) {
            self.model.as_ref().map_or(0, |m| m.delay_samples())
        } else {
            0
        };
        let dry_delay = model_delay + if self.gate_lookahead { FRAME_SIZE } else { 0 };
        self.mixer.set_delay(dry_delay);

        let model: Option<&mut dyn Denoiser> = if c.denoise.load(Relaxed) && !dry_only {
            match self.model.as_mut() {
                Some(m) => Some(m.as_mut()),
                None => None,
            }
        } else {
            None
        };
        // Switching the rumble filter or Auto-level crossfades or glides inside them, so
        // they always get the audio; Auto-level is skipped once it is off and back at unity.
        self.hpf.set_enabled(c.high_pass.load(Relaxed));
        let hpf = Some(&mut self.hpf);
        // Auto tone adds its learned correction to the voice tone, and listens to the result.
        let tone = c.eq();
        self.auto_tone.set_enabled(c.auto_tone.load(Relaxed));
        let auto = self.auto_tone.gains_db();
        self.eq
            .set_gains(std::array::from_fn(|i| tone[i] + auto[i]));
        let eq = if self.eq.is_flat() {
            None
        } else {
            Some(&mut self.eq)
        };
        self.studio.set_enabled(c.studio.load(Relaxed));
        let studio = if self.studio.is_active() {
            Some(&mut self.studio)
        } else {
            None
        };
        self.leveler.set_enabled(c.auto_level.load(Relaxed));
        let leveler = if self.leveler.is_bypassed() {
            None
        } else {
            Some(&mut self.leveler)
        };

        let stats = process_mono_frame(
            &mut self.frame,
            model,
            hpf,
            &mut self.gate,
            c.total_gain.get(),
            leveler,
            Some(&mut self.transient),
            c.mic_boost_db.get(),
            eq,
            studio,
            &mut self.output,
        );
        for x in self.frame.iter_mut() {
            *x = x.clamp(-1.0, 1.0);
        }
        if self.auto_tone.enabled() {
            self.auto_tone.analyze(&self.frame, &tone);
        }
        // Mix the delayed dry signal back in. Fully wet and settled leaves the frame bit for
        // bit untouched, so the default behaviour is unchanged.
        let wet_target = if bypass_audible {
            0.0
        } else {
            c.wet_mix.get() as f32
        };
        self.mixer.process(&dry, &mut self.frame, wet_target);
        if !self.mixer.is_unity() {
            self.mix_limiter.process(&mut self.frame);
        }
        let out = levels(&self.frame);
        self.meters.publish(
            stats.speech_prob,
            out.peak_db,
            out.rms_db,
            stats.input_peak_db,
            stats.gate_gain,
        );
        self.meters.publish_input_rms(stats.input_rms_db);
        // What apps hear, split into bands, for the live logo.
        self.meters.publish_bands(&self.bands.analyze(&self.frame));
        // Share of the frame's 10 ms (480 samples at 48 kHz) the processing took, and the
        // same measurement in the telemetry ring for percentiles and the real-time factor.
        let elapsed = started.elapsed();
        self.meters.publish_load(elapsed.as_secs_f64() / 0.010);
        self.meters.publish_timing(
            elapsed.as_micros().min(u128::from(u32::MAX)) as u32,
            stats.model_us,
        );
        self.meters
            .publish_mix(self.mixer.wet(), bypass_audible, dry_delay);
    }

    pub fn active_model(&self) -> Option<&'static str> {
        self.model.as_ref().map(|m| m.name())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{channel, sync_channel};

    use super::*;
    use vidar_config::Config;

    struct Halve {
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Denoiser for Halve {
        fn process_frame(&mut self, f: &mut Frame) -> f64 {
            f.iter_mut().for_each(|x| *x *= 0.5);
            0.99
        }
        fn delay_samples(&self) -> usize {
            0
        }
        fn reset(&mut self) {}
        fn name(&self) -> &'static str {
            "halve"
        }
    }
    impl Drop for Halve {
        fn drop(&mut self) {
            self.dropped.store(true, Relaxed);
        }
    }

    type Harness = (
        Processor,
        Arc<Controls>,
        Arc<Meters>,
        std::sync::mpsc::Sender<ModelSwap>,
        Receiver<Box<dyn Denoiser>>,
    );

    fn setup(model: Option<Box<dyn Denoiser>>) -> Harness {
        let settings = EngineSettings::from_config(&Config::default(), false);
        let controls = Arc::new(Controls::from_settings(&settings));
        let meters = Arc::new(Meters::new());
        let (tx, rx) = channel();
        let (rtx, rrx) = sync_channel(4);
        (
            Processor::new(&settings, model, controls.clone(), meters.clone(), rx, rtx),
            controls,
            meters,
            tx,
            rrx,
        )
    }

    #[test]
    fn odd_packet_sizes_produce_whole_frames() {
        let (mut p, _, meters, _, _) = setup(None);
        let mut frames = 0;
        let data = vec![0.1f32; 2 * 1000];
        for chunk in data.chunks(2 * 333) {
            p.push_interleaved(chunk, 2, &mut |_| frames += 1);
        }
        assert_eq!(frames, 1000 / FRAME_SIZE);
        assert_eq!(meters.snapshot().frames, 2);
    }

    #[test]
    fn stereo_is_averaged() {
        let (mut p, controls, _, _, _) = setup(None);
        controls.high_pass.store(false, Relaxed);
        let mut seen = Vec::new();
        // Run long enough for the gate to open on a loud signal, then check the level.
        for _ in 0..100 {
            let data: Vec<f32> = (0..FRAME_SIZE).flat_map(|_| [0.6f32, 0.0]).collect();
            p.push_interleaved(&data, 2, &mut |f| seen.push(f[100]));
        }
        let last = *seen.last().unwrap();
        assert!(
            (last - 0.3 * 1.08).abs() < 0.01,
            "expected (0.6+0)/2 x 1.08 gain, got {last}"
        );
    }

    #[test]
    fn mute_outputs_silence() {
        let (mut p, controls, _, _, _) = setup(None);
        controls.muted.store(true, Relaxed);
        let mut out = Vec::new();
        p.push_interleaved(&vec![0.5f32; FRAME_SIZE], 1, &mut |f| {
            out.extend_from_slice(f)
        });
        assert!(out.iter().all(|&x| x == 0.0));
    }

    /// Counts the frames it sees and whether any of them held sound.
    struct Spy {
        frames: Arc<std::sync::atomic::AtomicUsize>,
        heard_sound: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Denoiser for Spy {
        fn process_frame(&mut self, f: &mut Frame) -> f64 {
            self.frames.fetch_add(1, Relaxed);
            if f.iter().any(|&x| x != 0.0) {
                self.heard_sound.store(true, Relaxed);
            }
            0.0
        }
        fn delay_samples(&self) -> usize {
            0
        }
        fn reset(&mut self) {}
        fn name(&self) -> &'static str {
            "spy"
        }
    }

    #[test]
    fn mute_flushes_the_model_with_silence_then_stops_running_it() {
        let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let heard_sound = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut p, controls, _, _, _) = setup(Some(Box::new(Spy {
            frames: frames.clone(),
            heard_sound: heard_sound.clone(),
        })));
        controls.muted.store(true, Relaxed);
        for _ in 0..20 {
            p.push_interleaved(&vec![0.5f32; FRAME_SIZE], 1, &mut |_| {});
        }
        assert_eq!(frames.load(Relaxed), MUTE_FLUSH_FRAMES);
        assert!(
            !heard_sound.load(Relaxed),
            "muted input must not reach the model"
        );
        // Muted shows nothing at all, unlike a pause.
        let m = p.meters.snapshot();
        assert_eq!(m.in_peak_db, -100.0);
        assert!(m.bands.iter().all(|&b| b == -100.0));
    }

    /// Nobody listening works like mute: silence out, the model stops after its flush, and
    /// it runs again (on the new sound) as soon as someone listens.
    #[test]
    fn idle_stops_the_model_and_resumes_it() {
        let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let heard_sound = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut p, controls, meters, _, _) = setup(Some(Box::new(Spy {
            frames: frames.clone(),
            heard_sound: heard_sound.clone(),
        })));
        controls.idle.store(true, Relaxed);
        let mut out = Vec::new();
        // A 300 Hz tone, so the voice bands have something to show.
        let tone: Vec<f32> = (0..FRAME_SIZE * 20)
            .map(|i| 0.3 * (i as f32 * 2.0 * std::f32::consts::PI * 300.0 / 48_000.0).sin())
            .collect();
        for chunk in tone.chunks(FRAME_SIZE) {
            p.push_interleaved(chunk, 1, &mut |f| out.extend_from_slice(f));
        }
        assert_eq!(frames.load(Relaxed), MUTE_FLUSH_FRAMES);
        assert!(out.iter().all(|&x| x == 0.0), "idle sends silence");
        assert!(
            !controls.muted.load(Relaxed),
            "the user's mute is untouched"
        );
        // The window still sees the microphone: the button moves, clipping is caught.
        let m = meters.snapshot();
        assert!(m.in_peak_db > -20.0, "input peak {}", m.in_peak_db);
        assert!(m.bands.iter().any(|&b| b > -60.0), "bands {:?}", m.bands);
        assert_eq!(m.out_rms_db, -100.0, "apps hear nothing");

        controls.idle.store(false, Relaxed);
        p.push_interleaved(&vec![0.5f32; FRAME_SIZE], 1, &mut |_| {});
        assert_eq!(frames.load(Relaxed), MUTE_FLUSH_FRAMES + 1);
        assert!(heard_sound.load(Relaxed));
    }

    /// Every processed frame reports its share of the 10 ms budget.
    #[test]
    fn processing_time_is_measured() {
        let (mut p, _, meters, _, _) = setup(None);
        for _ in 0..10 {
            p.push_interleaved(&vec![0.1f32; FRAME_SIZE], 1, &mut |_| {});
        }
        let load = meters.snapshot().load;
        assert!(load > 0.0 && load < 1.0, "load {load}");
    }

    #[test]
    fn model_swap_applies_and_old_model_is_retired() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut p, _, _, tx, retired) = setup(Some(Box::new(Halve {
            dropped: dropped.clone(),
        })));
        assert_eq!(p.active_model(), Some("halve"));
        tx.send(None).unwrap();
        p.push_interleaved(&vec![0.0f32; FRAME_SIZE], 1, &mut |_| {});
        assert_eq!(p.active_model(), None);
        let old = retired.try_recv().expect("old model handed back");
        assert!(!dropped.load(Relaxed), "not dropped on the audio thread");
        drop(old);
        assert!(dropped.load(Relaxed));
    }

    #[test]
    fn eq_changes_reach_the_chain() {
        let (mut p, controls, _, _, _) = setup(None);
        assert!(p.eq.is_flat());
        controls.set_eq([0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0]);
        p.push_interleaved(&vec![0.0f32; FRAME_SIZE], 1, &mut |_| {});
        assert_eq!(p.eq.gains_db(), [0.0, 0.0, 0.0, 6.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn studio_switch_reaches_the_chain() {
        let (mut p, controls, _, _, _) = setup(None);
        assert!(!p.studio.is_active());
        controls.studio.store(true, Relaxed);
        p.push_interleaved(&vec![0.0f32; FRAME_SIZE], 1, &mut |_| {});
        assert!(p.studio.enabled());
        controls.studio.store(false, Relaxed);
        for _ in 0..2 {
            p.push_interleaved(&vec![0.0f32; FRAME_SIZE], 1, &mut |_| {});
        }
        assert!(!p.studio.is_active(), "faded out and bypassed");
    }

    #[test]
    fn threshold_changes_reach_the_gate() {
        let (mut p, controls, _, _, _) = setup(None);
        controls.set_vad_threshold(0.9);
        p.push_interleaved(&vec![0.0f32; FRAME_SIZE], 1, &mut |_| {});
        assert_eq!(p.gate.threshold, 0.9);
        assert_eq!(p.gate.close_threshold, 0.67);
    }

    /// At 0% wet the output is the microphone signal, delayed by the gate's look-ahead once
    /// the delay crossfade and the wet ramp have settled.
    #[test]
    fn wet_mix_zero_is_the_delayed_dry_input() {
        let (mut p, controls, _, _, _) = setup(None);
        controls.wet_mix.set(0.0);
        let x: Vec<f32> = (0..FRAME_SIZE * 6).map(|i| i as f32 * 1e-5).collect();
        let mut out = Vec::new();
        for chunk in x.chunks(FRAME_SIZE) {
            p.push_interleaved(chunk, 1, &mut |f| out.extend_from_slice(f));
        }
        // 480 samples of delay crossfade and 720 of wet ramp: settled within two frames.
        for i in FRAME_SIZE * 2..out.len() {
            assert_eq!(out[i], x[i - FRAME_SIZE], "sample {i}");
        }
    }

    /// Sustained overload (or an outside request) goes fully dry and stops running the
    /// model; when it clears, the bypass is held, the model is flushed with silence and the
    /// wet path comes back.
    #[test]
    fn emergency_bypass_stops_the_model_and_recovers() {
        let frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let heard_sound = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (mut p, controls, meters, _, _) = setup(Some(Box::new(Spy {
            frames: frames.clone(),
            heard_sound: heard_sound.clone(),
        })));
        controls.emergency_bypass.store(true, Relaxed);
        for _ in 0..3 {
            p.push_interleaved(&vec![0.1f32; FRAME_SIZE], 1, &mut |_| {});
        }
        assert_eq!(meters.snapshot().mix_wet, 0.0, "ramped fully dry");
        assert!(meters.snapshot().bypassed);
        let during = frames.load(Relaxed);
        for _ in 0..10 {
            p.push_interleaved(&vec![0.1f32; FRAME_SIZE], 1, &mut |_| {});
        }
        assert_eq!(frames.load(Relaxed), during, "the model is skipped");

        controls.emergency_bypass.store(false, Relaxed);
        for _ in 0..BYPASS_HOLD_FRAMES as usize - 1 {
            p.push_interleaved(&vec![0.1f32; FRAME_SIZE], 1, &mut |_| {});
        }
        assert_eq!(frames.load(Relaxed), during, "held while bypassed");
        assert!(meters.snapshot().bypassed);
        for _ in 0..MUTE_FLUSH_FRAMES + 2 {
            p.push_interleaved(&vec![0.1f32; FRAME_SIZE], 1, &mut |_| {});
        }
        assert!(
            frames.load(Relaxed) >= during + MUTE_FLUSH_FRAMES,
            "the model is flushed before it is heard again"
        );
        assert!(!meters.snapshot().bypassed);
        assert!(meters.snapshot().mix_wet > 0.0, "the wet path returns");
    }
}
