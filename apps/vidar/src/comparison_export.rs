//! Export of a voice test: the recording and every version as WAV files (versions
//! loudness-matched), plus a metrics.json with what was measured, for listening elsewhere
//! or keeping a record.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use vidar_audio::wasapi::SAMPLE_RATE;

use crate::worker::VariantView;

/// Write `original.wav`, one `<engine>.wav` per version and `metrics.json` into `dir`
/// (created if missing). Returns the path of the metrics file.
pub fn export(
    dir: &Path,
    original: &[f32],
    variants: &[(String, Vec<f32>)],
    views: &[VariantView],
) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    fs::write(dir.join("original.wav"), wav_bytes(original, SAMPLE_RATE))?;
    for (name, samples) in variants {
        fs::write(
            dir.join(format!("{name}.wav")),
            wav_bytes(samples, SAMPLE_RATE),
        )?;
    }
    let variants: Vec<serde_json::Value> = views
        .iter()
        .map(|v| {
            serde_json::json!({
                "mode": v.option.mode,
                "engine": v.option.engine,
                "delay_ms": v.delay_ms,
                "processing_secs": v.processing_secs,
                "real_time_factor": v.rtf,
                "cpu_percent_of_one_core": v.rtf * 100.0,
                "noise_removed_db": v.noise_removed_db,
                "voice_change_db": v.voice_change_db,
                "speech_level_dbfs": v.speech_db,
                "loudness_match_db": v.loudness_gain_db,
                "aligned": v.alignment_ok,
                "alignment_offset_samples": v.alignment_offset,
                "unavailable": v.unavailable,
            })
        })
        .collect();
    let metrics = serde_json::json!({
        "sample_rate": SAMPLE_RATE,
        "samples": original.len(),
        "seconds": original.len() as f64 / f64::from(SAMPLE_RATE),
        "variants": variants,
    });
    let path = dir.join("metrics.json");
    let json = serde_json::to_vec_pretty(&metrics).map_err(io::Error::other)?;
    fs::write(&path, json)?;
    Ok(path)
}

/// A mono 32-bit float WAV file.
pub fn wav_bytes(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 4) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 4).to_le_bytes()); // byte rate
    out.extend_from_slice(&4u16.to_le_bytes()); // block align
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_describes_the_samples() {
        let x = [0.25f32, -0.5, 0.0];
        let w = wav_bytes(&x, 48_000);
        assert_eq!(w.len(), 44 + 12);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()), 48);
        assert_eq!(&w[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 48_000);
        assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 12);
        assert_eq!(f32::from_le_bytes(w[44..48].try_into().unwrap()), 0.25);
    }
}
