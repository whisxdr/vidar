# How Vidar works

## The big picture

```mermaid
flowchart LR
    mic([Your microphone]) --> cap[Capture thread<br/>runs the chain]
    cap --> ring[(lock-free buffer)]
    ring --> ren[Render thread<br/>drift correction]
    ren --> out([Vidar Internal<br/>cable playback side])
    out -. VB-Audio Virtual Cable .-> cable([Vidar AI Microphone<br/>cable recording side])
    cable --> apps[Discord · Teams · OBS · games]
```

Vidar reads your microphone, cleans each 10 ms of audio, and plays the result into a virtual
audio cable. Apps record from the other end of that cable, which Windows lists as a normal
microphone.

## The virtual cable

### Why a cable, and not Vidar's own microphone driver

An app can only appear in Windows' microphone list through a **kernel-mode audio driver**. On
64-bit Windows 10 (1607 and later) and Windows 11 with Secure Boot on, Windows loads such a
driver only if Microsoft has signed it. Getting a driver signed means:

- an **Extended Validation (EV) code-signing certificate**, issued only to a registered
  company after identity checks, at several hundred dollars a year;
- a **Microsoft Partner Center hardware account**, tied to that certificate;
- submitting **every build** of the driver to Microsoft for attestation signing (or full WHQL
  testing for Windows Update distribution).

Commercial noise-cancellation apps ship their own signed driver and show up as a single
microphone. For a free, open-source project the certificate and the per-release signing are a
real barrier. Contributors also could not build a working driver themselves, because a
self-built driver will not load without test-signing mode.

Vidar therefore uses **[VB-Audio Virtual Cable](https://vb-audio.com/Cable/)**, a driver that is
already Microsoft-signed, widely used and free for personal use (donationware). It is bundled
unmodified in [drivers/vbcable](../drivers/vbcable).

### Why there are two devices

VB-Cable is a cable with two ends, and Windows shows both:

| Stock name | Vidar's name | Windows list | Who uses it |
|---|---|---|---|
| CABLE Input | **Vidar Internal** | Output (playback) | Only Vidar, which plays the clean voice into it |
| CABLE Output | **Vidar AI Microphone** | Input (recording) | Your apps |

Whatever is played into one end comes out of the other unchanged. The name *Vidar Internal*
says that this device is part of Vidar's plumbing, not a speaker:

- **Choosing it as speakers** gives silence, and puts that sound into the microphone the other
  side hears.
- **Disabling it** cuts Vidar AI Microphone off: the microphone stays listed but receives no
  audio.
- **Vidar never makes it the default output.** VB-Cable's own installer sometimes does; the
  install step immediately switches playback back to the best physical device
  (`ensure_physical_default` in [crates/vidar-win/src/router.rs](../crates/vidar-win/src/router.rs)).

### Installing and renaming

Installation runs `vidar-cli endpoints install-driver` once, elevated, behind a single UAC
prompt ([crates/vidar-win/src/driver.rs](../crates/vidar-win/src/driver.rs)). It:

1. saves the current default playback and recording devices;
2. runs `VBCABLE_Setup_x64.exe` silently;
3. restores both defaults, or picks the best physical device if they are gone;
4. renames the two ends and gives them Vidar's icon.

The renaming is there to make the two devices easier to understand. VB-Cable's stock names are
confusing: *CABLE Input* is a playback device and *CABLE Output* is a microphone, and neither
says what it is for. After renaming, the microphone list shows **Vidar AI Microphone**, the
one device to choose, and the playback list shows **Vidar Internal**, which says it is not for
you to use.

Renaming ([crates/vidar-win/src/branding.rs](../crates/vidar-win/src/branding.rs)) changes
only the endpoint description and icon. The interface name *VB-Audio Virtual Cable* comes from
the driver and stays as it is; that is also how Vidar recognises the cable after renaming.
The original names and icons are saved first to `%ProgramData%\Vidar\endpoint-branding.tsv`,
and **Uninstall** puts them back before removing the driver. Vidar also remembers both endpoint
IDs in the settings file, so it finds the cable even if someone renames it again.

## The signal chain

Every 10 ms (480 samples at 48 kHz, mono) one frame goes through `process_mono_frame` in
[crates/vidar-dsp/src/chain.rs](../crates/vidar-dsp/src/chain.rs). The live engine, the Sound
tab and `vidar-cli` all use this same function, so a file you clean or a test you listen to
sounds exactly like the live microphone.

| # | Step | What it does | Default |
|---|---|---|---|
| 1 | Rumble filter | 2nd-order high-pass that removes desk thumps, low rumble and handling noise below the voice. It only softens mains hum (about 9 dB at 50 Hz, 6 dB at 60 Hz) and leaves its overtones, which sit in the voice range. Behind it, a pop filter softens P and B sounds blown into the microphone (see below) | on, 80 Hz |
| 2 | Pre-clip | Measures the input level, then gently rounds peaks above 75% so the model never sees hard clipping | always |
| 3 | AI model | Removes noise from under the voice and estimates the probability that you are speaking | Voice HD: DPDFNet (falls back to RNNoise; Voice HD+ falls back to Voice HD first) |
| 4 | De-clicker | Dips sharp keyboard clicks and thumps by 6-8 dB with a 1 ms envelope, so the dip itself does not click | always |
| 5 | Auto-level | Slowly raises quiet voices toward -24 dBFS, by up to +9 dB, at most 5 dB per second; backs off within a frame when you get louder | off |
| 6 | Gain | Output gain × mic boost (× 1.2 for built-in laptop mics) | 1.08 |
| 7 | Gate | Turns the microphone down between phrases, so pauses stay quiet | always |
| 8 | Voice tone | Seven-band equaliser (100 Hz shelf, 200 Hz, 500 Hz, 1 kHz, 2.5 kHz, 5 kHz, 8 kHz shelf, ±12 dB): the equalizer choice (a preset, or the Auto tone correction, see below), plus the Broadcast curve when Podcast voice is on, plus your fine-tune curve, all added up (see below). After the model, so the model hears the natural voice | when not Off |
| 9 | Podcast voice | Compressor, de-esser and saturation (see below) | off |
| 10 | Limiter | Turns peaks above 85% of full scale down (1 ms attack, 80 ms release), with a soft clip behind it for the first moment of a peak, so Vidar AI Microphone never clips. Adds no delay; audio below 85% passes untouched | always |

Gain changes never step between two samples: Auto-level, the output gain and mic boost
sliders glide across each 10 ms frame, and switching the rumble filter, Auto-level, the voice
tone, Auto tone or Podcast voice crossfades or glides over 10 ms.

### Pop filter

A P or B blown into the microphone arrives as a burst, a few tens of milliseconds long, of
energy below about 150 Hz that is far stronger than the voice above it. The pop filter
compares the band below 150 Hz (a 2nd-order low-pass) with the voice above 300 Hz (a
2nd-order high-pass) and with its own average over the last 300 ms. While the low band is
more than 10 dB above the voice *and* 8 dB above its recent average, a low shelf at 150 Hz
turns it down by up to 15 dB (1 ms attack, 60 ms release). The second condition keeps it off
steady rumble such as a fan, which is the noise model's job, and for the first 300 ms after a
start it only listens. With no pop the audio passes bit for bit. With no look-ahead it adds
no delay, so the first 2-3 ms of a pop get through (about 1 dB of cut over the first 10 ms,
13 dB after that).

### Auto tone

Auto tone (Sound → Voice tone → Equalizer → Automatic) makes any microphone sound like a good studio one. It listens to
the finished voice, after the model, the voice tone and Podcast voice, and keeps the average
spectrum of speech in the seven equaliser bands (10 ms frames within 15 dB of your tracked
speaking level). Every 3 s of speech it compares that shape with a reference and moves an extra
equaliser curve, added on top of the voice tone, half the remaining way there. Because it
measures the result, the loop settles on the target whatever the microphone, the model or
Podcast voice do, usually within half a minute of talking.

The reference is the long-term speech spectrum of the studio recordings in VoiceBank (one male
and one female speaker, 824 clips), measured with the same band filters. The target is that
shape plus the response of the Podcast voice and fine-tune curves, so a sound you choose is kept rather than corrected
away. Limits: it never adds bass at 100 Hz (that band depends mostly on the speaker's pitch),
only takes boom away; it cuts at most 6 dB, boosts at most 4 dB in the middle bands and 3 dB
in the top two, so a microphone with no treble (a Bluetooth headset) does not get hiss turned
up instead. The correction is kept level-neutral across 500 Hz to 5 kHz. It starts over from
flat when switched on.

Measured (see [benchmarks](benchmarks.md#auto-tone-and-podcast-voice)): on 600 real recordings
it rates slightly better on NISQA (+0.03, colouring +0.02) and the same on DNSMOS; on studio
microphones, which need no correction, it moves the voice's spectrum by about 0.7 dB without
changing PESQ, ESTOI or DNSMOS.

### Podcast voice

Podcast voice (called Studio sound in earlier versions, `studio_sound` in the settings file)
turns a cleaned voice into a produced one, with fixed settings behind one switch. It is a
style, not a quality fix: on VoiceBank+DEMAND it scores slightly below Voice HD alone (DNSMOS
overall 3.07 vs 3.11, NISQA 4.61 vs 4.74), with the same word error rate. The parts:

- **Compressor**, 4:1 with a 6 dB soft knee, 5 ms attack, 70 ms release (smoothed in dB, so a
  soft syllable after a loud one recovers in the same time whatever the difference). Its
  threshold sits 10 dB below your speaking level, which it learns from the 10 ms frames within
  18 dB of that level (pauses after the gate are far below, so they do not count), so words
  are turned down by about 7 dB, loud syllables by more. A make-up gain, moving at most 3 dB
  per second up and 6 dB down, brings the compressed speech to about -20 dBFS, by at most
  +15 dB or -6 dB. It is set from the measured power of speech after compression, not
  predicted from the threshold, so the level lands on target however much the loud syllables
  are squeezed.
- **Pause expander**: sound more than 16 dB below your speaking level is turned down too,
  reaching at 26 dB below the average compression your speech gets. Without it the make-up
  gain would lift the noise left between words by that much (about 8 dB) relative to the
  voice.
- **De-esser**: the band above 5.5 kHz (the input minus a 2nd-order low-pass, so the two add
  back exactly) is turned down by up to 8 dB while the top of the spectrum carries more than
  about a third of the level, which is what S and T sounds do and vowels do not. That share is
  measured through a separate 2nd-order high-pass, which falls 12 dB per octave: the cut band
  itself falls only 6 dB per octave, so a bright vowel's 2-4 kHz formants would read as an S
  and lose their air.
- **Saturation**: asymmetric `tanh` soft clipping, mixed in at 25%, normalised so quiet sound
  passes unchanged; the asymmetry adds the even harmonics heard as warmth. A 10 Hz high-pass
  removes the DC it leaves.

It runs after the voice tone, as a compressor follows the EQ on a mixing desk, and adds no
delay. Switching it on or off crossfades over 10 ms. It comes with the Broadcast curve,
which it is tuned with.

### What changes between modes

Only step 3 changes. Everything else is identical.

| | Voice | Voice HD | Voice HD+ |
|---|---|---|---|
| Noise removal | RNNoise | DPDFNet, 2 DPRNN blocks (ONNX Runtime) | DPDFNet, 8 DPRNN blocks |
| Speech probability for the gate | RNNoise | RNNoise run alongside DPDFNet (default), or spectral | as Voice HD |
| Model delay | 20 ms | 50 ms | 50 ms |
| Processor work per 10 ms frame (Ryzen 7 9800X3D) | 0.26 ms | 1.2 ms | 2.9 ms |
| Gate hold / release | 320 / 80 ms | 320 / 80 ms | 320 / 80 ms |

DPDFNet has no output that says whether you are speaking. Voice HD therefore either runs
RNNoise next to it purely for that probability (RNNoise's audio is discarded), or uses the
**spectral** detector, which measures how much speech-band energy DPDFNet kept. The probability
and level are delayed to match DPDFNet's longer delay, so the same gate tuning works for both
models.

Voice HD runs `dpdfnet2_48khz_hr` and Voice HD+ the larger `dpdfnet8_48khz_hr`, from the same
DPDFNet family: eight dual-path RNN blocks instead of two, about 2.2 times the processor work.
Both ship with Vidar. If a model or ONNX Runtime cannot load, Vidar falls back one mode at a
time: Voice HD+ to Voice HD, Voice HD to Voice.

RNNoise is compiled in from C. On x86-64 it picks SSE4.1 or AVX2 network layers at run time,
whichever the processor supports, and falls back to plain code otherwise.

## The gate

The model leaves some residue in pauses: breaths, faint keyboard, distant voices. The gate
turns that down. It is in [crates/vidar-dsp/src/gate.rs](../crates/vidar-dsp/src/gate.rs).

- **Opens** when the speech probability passes the threshold (the strength). It also opens
  early on a weaker probability (0.35) together with a clear rise of 10 dB over the noise
  floor, so the first syllable is not cut.
- **Stays open** through word endings: a 320 ms hold after speech drops, plus an energy check
  that keeps it open while the level stays well above the floor.
- **Closes** below a lower threshold (hysteresis), so it does not flutter around one value.
  It turns down to 6% (about -24 dB), not to silence, so the room never sounds dead.
- **Learns the room**: it tracks the noise floor while you are silent, and calibrates on the
  first half second after start.
- **Never clicks**: every gain change is spread across the frame with a smooth curve.

### Strength

Strength is the gate's open threshold: how sure Vidar must be that you are talking before it
turns the microphone back up. The close threshold follows it at the same ratio (0.70 / 0.52 by
default). Earlier versions offered Gentle (0.55), Balanced (0.70) and Strong (0.82) in the app;
with the noise models doing most of the work they sounded almost the same, so the app now always
uses Balanced. A different value can still be set in the settings file (`vad_threshold`).

## Routing

```mermaid
sequenceDiagram
    actor You
    participant V as Vidar
    participant W as Windows
    participant A as Your apps
    You->>V: Turn on
    V->>W: Save the current default microphone
    V->>W: Make Vidar AI Microphone the default (all roles)
    A->>W: Record from the default microphone
    W-->>A: Clean voice from Vidar AI Microphone
    You->>V: Turn off, quit or shut down
    V->>W: Restore your own microphone
```

While Vidar AI Microphone is the default, the settings file records `is_swapped` and the
original microphone. The flag is written *before* Windows is changed, so if Vidar crashes or
the PC loses power, the next start sees it and restores your microphone before doing anything
else. Playback devices are never changed by routing.

If the microphone or the cable disappears, Vidar tries to reconnect, and asks you to press
Start if that fails. It finds the device by ID, or by name if Windows assigned a new ID.

## Two threads and clock drift

Capture (your microphone) and render (Vidar Internal) are two devices with two clocks that
never run at exactly the same speed. Over minutes, the buffer between them would slowly fill
up or run dry.

- The **capture thread** reads the microphone, runs the chain and pushes frames into a
  lock-free ring buffer.
- The **render thread** pulls from it into the cable. Once per callback it asks
  [drift control](../crates/vidar-audio/src/drift.rs) whether to drop or repeat a single
  sample to keep the buffer near its target. Real drift is under about 100 ppm, and one
  sample is inaudible.

Neither thread takes a lock or waits for the other. Apart from inference inside the DPDFNet
model, neither allocates memory on the audio path. That is what keeps the audio free of clicks
and dropouts.

## Where the delay comes from

| Source | Voice | Voice HD, Voice HD+ |
|---|---|---|
| Model | 20 ms | 50 ms |
| Audio buffers (capture + ring + render) | ~10 ms | ~10 ms |
| **Total** | **~30 ms** | **~60 ms** |

Vidar always asks Windows for the smallest buffer the devices allow, and falls back to the
regular shared-mode stream when a device cannot provide it (a format other than 48 kHz float,
a driver without the newer Windows audio interface, or a Bluetooth headset). *Raw microphone
signal* (off by default) asks Windows to skip the microphone driver's own effects, such as
built-in noise suppression or automatic volume, which can work against Vidar's processing.

## Mixing the original back in

Sound → Noise removal (`wet_mix` in the settings file) sets how much of the cleaned voice is
in the output. At 100% (the default) you hear only the cleaned signal; lower values blend the
microphone back in, which keeps a little room noise but can sound more natural.

The two paths are delay-compensated. The model and the gate's look-ahead delay the cleaned
signal by up to 60 ms, so the microphone signal is kept in a preallocated ring and read out
with exactly the same delay before the two are mixed. Without that, the same voice arriving
twice a few milliseconds apart would comb-filter: hollow, phasey, doubled. When the delay
changes (a mode switch), the dry tap crossfades over 10 ms, and the wet share moves in a
straight line over 15 ms, so neither steps or clicks. A short limiter follows the mix, so
turning noise removal down cannot make the output clip.

### Overload bypass

The CPU guard (see [Saving work](#saving-work)) steps the mode down first. If the processor
is still overloaded after that, Vidar goes fully dry instead of letting the audio crackle or
drop out: the chain and the model are skipped and you hear the delayed raw microphone until
there is room again. It engages after 5 s of sustained overload and stays for 5 s after the
load falls below 60%, so it does not flap; on release the model is flushed with silence, so
speech from before the bypass is not replayed. The *Bypass on overload* switch in the
Performance card (`overload_bypass`, on by default) turns it off. While it is active, the
card says "Bypassed: you hear the raw microphone".

## Performance and diagnostics

Every frame's processing time is measured on the audio thread and published through a
bounded lock-free ring ([shared.rs](../crates/vidar-audio/src/shared.rs)): the audio thread
never waits for the window. The Performance card on the Home tab reads it and shows:

- **P99 frame time** as a share of the 10 ms budget, with the mean share (the real-time
  factor) underneath; amber above 50%, red above 75%.
- **Mean, P95, P99 and worst frame**, and the model's own mean and P99.
- **Missed deadlines**: frames that took longer than their 10 ms.
- **Latency (estimated)**: capture buffer + mix + queue + output buffer, listed separately,
  so you can see where the delay comes from.
- **Glitches, underruns, overruns**, and device errors, restarts and fallbacks since start.
- **Model / backend** in use, the *Bypass on overload* switch, and **Reset statistics**,
  which drops the counters without stopping the audio.

## Comparing modes

The Sound tab records a short clip (up to 20 seconds, played on your speakers and not saved
unless you export) and runs it through every mode, so you compare on your own voice and
room. Each version is:

- **Loudness-matched** to your recording, so you do not prefer a mode just because it is
  louder: the gain is measured over the frames that carry sound, clamped to ±12 dB.
- **Latency-aligned** against your recording by normalized cross-correlation over the first
  half second, searched within ±10 ms; a tile is marked aligned when it lands within 2 ms.
- **Crossfaded** when you switch versions: a gain-complementary Hann fade, so the sum stays
  smooth and the loudness does not bump.

Each tile shows the noise removed in pauses, the change in voice level, delay, processor use
and the loudness match; the star marks the best trade-off (the most noise removed without
noticeably lowering the voice). **Blind test** hides the mode names (they become A, B, C...)
and the star, so you judge by ear. **Export WAVs** writes your recording, every version at
its matched loudness, and `metrics.json` with the measured numbers to
`%USERPROFILE%\Music\Vidar Comparisons\comparison`.

## Saving work

- **Nobody listening.** Four times a second Vidar asks Windows whether any app is recording
  from Vidar AI Microphone (an active audio session on its endpoint). While none is, the
  capture thread sends silence and skips the model, after running it on silence for 80 ms so
  that resuming cannot replay old speech: the same path as Mute. Unlike Mute, the window keeps
  showing the raw microphone (a cheap band analysis, no model), so the button still moves with
  your voice and clipping is still reported. It resumes on the next check
  after an app opens the microphone, so at most about a quarter of a second is silent.
  *Pause when no app is listening* in Settings → Performance turns this off.
- **Processor too busy.** Every frame's processing time is measured against its 10 ms. When the
  smoothed time stays above 80% of that, or more than one frame in ten is slow, for three
  seconds, Vidar switches to the next lighter mode (Voice HD+, then Voice HD, then Voice,
  then the filter and gate alone) and says so on the Home tab. After two minutes it tries the better mode again; if
  that is too much within ten minutes, the next wait doubles, up to half an hour. Choosing a
  mode yourself starts over. Settings → Performance → *When the processor is busy* limits how far it goes:
  *Keep my mode* (never), *Down to Voice* (noise removal always stays on) or *As far as
  needed* (the default).

## Settings for each microphone

Mode, Boost and Auto level (and `vad_threshold`) belong to the microphone: a laptop microphone, a USB
microphone and a Bluetooth headset need different values. Vidar keeps them per device
(`mic_profiles` in the settings file, by endpoint ID). Picking another microphone, or Windows
switching its default while Vidar is off, loads that microphone's values; a microphone used
for the first time starts from the current ones. Voice tone, the theme and the other settings
stay the same for every microphone.
