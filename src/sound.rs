use std::sync::OnceLock;

use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};

const SAMPLE_RATE: u32 = 44_100;

/// Plays a crisp, pleasant ascending two-note chime when a clip or recording is saved.
pub fn play_clip_saved() {
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = WAV.get_or_init(|| build_tones_wav(&[(880.0, 75, 0.28), (1318.5, 115, 0.26)]));
    play_wav_async(wav);
}

/// Plays a soft descending double-tone when clipping fails (e.g. Instant Replay is off).
pub fn play_clip_error() {
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = WAV.get_or_init(|| build_tones_wav(&[(330.0, 75, 0.22), (220.0, 105, 0.22)]));
    play_wav_async(wav);
}

/// Plays a subtle short pip when toggling Instant Replay or Recording.
pub fn play_subtle_click() {
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    let wav = WAV.get_or_init(|| build_tones_wav(&[(660.0, 50, 0.16)]));
    play_wav_async(wav);
}

fn play_wav_async(wav: &'static [u8]) {
    if wav.is_empty() {
        return;
    }
    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav.as_ptr() as *const u16),
            None,
            SND_ASYNC | SND_MEMORY | SND_NODEFAULT,
        );
    }
}

/// Synthesizes a 16-bit mono PCM WAV buffer in memory from `(freq_hz, duration_ms, volume)` tones.
fn build_tones_wav(tones: &[(f32, u32, f32)]) -> Vec<u8> {
    let gap_samples = (SAMPLE_RATE / 60) as usize; // ~16ms gap between notes
    let mut pcm: Vec<i16> = Vec::new();

    for (idx, &(freq, ms, vol)) in tones.iter().enumerate() {
        if idx > 0 {
            pcm.resize(pcm.len() + gap_samples, 0);
        }
        let n_samples = ((SAMPLE_RATE as u64 * ms as u64) / 1000) as usize;
        let fade_samples = (n_samples / 5).max(1);

        for i in 0..n_samples {
            let t = i as f32 / SAMPLE_RATE as f32;
            let raw = (2.0 * std::f32::consts::PI * freq * t).sin();
            // Smooth cosine fade-in / fade-out avoids clicks or pops.
            let env = if i < fade_samples {
                0.5 * (1.0 - (std::f32::consts::PI * i as f32 / fade_samples as f32).cos())
            } else if i >= n_samples - fade_samples {
                let rem = (n_samples - 1 - i) as f32;
                0.5 * (1.0 - (std::f32::consts::PI * rem / fade_samples as f32).cos())
            } else {
                1.0
            };
            let sample = (raw * env * vol).clamp(-1.0, 1.0);
            pcm.push((sample * 32767.0) as i16);
        }
    }

    let data_len = (pcm.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);

    // RIFF header
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    // fmt subchunk
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // Subchunk1Size (PCM)
    wav.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat (PCM)
    wav.extend_from_slice(&1u16.to_le_bytes()); // NumChannels (mono)
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // ByteRate
    wav.extend_from_slice(&2u16.to_le_bytes()); // BlockAlign
    wav.extend_from_slice(&16u16.to_le_bytes()); // BitsPerSample
    // data subchunk
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        wav.extend_from_slice(&s.to_le_bytes());
    }

    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_valid() {
        let wav = build_tones_wav(&[(880.0, 50, 0.25)]);
        assert!(wav.len() > 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
    }
}
