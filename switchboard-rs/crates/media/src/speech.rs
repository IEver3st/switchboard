use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{Result, anyhow};

use crate::{aac, mp4};

pub const SPEECH_RATE: u32 = 16_000;
const TAPS_PER_SIDE: f64 = 12.0;

pub struct SpeechAudio {
    path: PathBuf,
    tracks: Vec<mp4::AacTrack>,
    duration_ms: f64,
}

impl SpeechAudio {
    pub fn open(path: &Path) -> Result<SpeechAudio> {
        let (movie, tracks) = mp4::aac_tracks(path)?;
        Ok(SpeechAudio { path: path.to_path_buf(), tracks, duration_ms: movie.duration_ms() as f64 })
    }

    pub fn duration_ms(&self) -> f64 {
        self.duration_ms
    }

    pub fn read(&self, track: usize, from_ms: f64, to_ms: f64, cancel: &AtomicBool) -> Result<Vec<f32>> {
        let t = self.tracks.get(track).ok_or_else(|| anyhow!("the clip has no such sound track"))?;
        let rate = t.rate as f64;
        let step = rate / SPEECH_RATE as f64;
        let from = (from_ms * rate / 1000.0).floor() as i64;
        let count = ((to_ms - from_ms).max(0.0) * SPEECH_RATE as f64 / 1000.0) as usize;
        let margin = (TAPS_PER_SIDE * step.max(1.0)).ceil() as i64 + 1;
        let length = (count as f64 * step).ceil() as i64 + margin * 2;
        let first = from - margin;
        let native = |frame: i64| frame - t.start_frames;
        let begin = t.packets.partition_point(|p| p.time < native(first)).saturating_sub(1);
        let end = t.packets.partition_point(|p| p.time < native(first + length));
        let mut mono = vec![0.0f32; length as usize];
        if begin < end {
            mono = aac::decode(&self.path, t, begin..end, cancel, mono, |mono, at, pcm, channels| {
                let gain = 1.0 / channels as f32;
                for (i, f) in pcm.chunks_exact(channels).enumerate() {
                    if let Ok(slot) = usize::try_from(at + i as i64 - first)
                        && let Some(slot) = mono.get_mut(slot)
                    {
                        *slot = f.iter().sum::<f32>() * gain;
                    }
                }
            })?;
        }
        Ok(resample(&mono, margin as f64, step, count))
    }
}

fn resample(input: &[f32], start: f64, step: f64, count: usize) -> Vec<f32> {
    const PHASES: usize = 64;
    let cutoff = (1.0 / step).min(1.0) * 0.94;
    let side = (TAPS_PER_SIDE * step.max(1.0)).ceil() as i64;
    let width = (side * 2) as usize;
    let kernels: Vec<f32> = (0..=PHASES)
        .flat_map(|phase| {
            let shift = phase as f64 / PHASES as f64;
            let row: Vec<f64> = (0..width as i64)
                .map(|n| {
                    let x = (n - side + 1) as f64 - shift;
                    let window = 0.5 + 0.5 * (std::f64::consts::PI * (x / side as f64).clamp(-1.0, 1.0)).cos();
                    let turn = std::f64::consts::PI * x * cutoff;
                    window * if turn.abs() < 1e-9 { cutoff } else { turn.sin() / turn * cutoff }
                })
                .collect();
            let sum: f64 = row.iter().sum();
            row.into_iter().map(move |v| (v / sum) as f32)
        })
        .collect();
    (0..count)
        .map(|i| {
            let at = start + i as f64 * step;
            let whole = at.floor() as i64;
            let phase = ((at - whole as f64) * PHASES as f64).round() as usize;
            let kernel = &kernels[phase * width..(phase + 1) * width];
            let first = (whole - side + 1).max(0) as usize;
            input.get(first..first + width).map_or(0.0, |s| s.iter().zip(kernel).map(|(a, b)| a * b).sum())
        })
        .collect()
}

pub struct WavWriter {
    file: File,
    samples: u32,
}

impl WavWriter {
    pub fn create(path: &Path) -> Result<WavWriter> {
        let mut file = File::create(path)?;
        file.write_all(&wav_header(0))?;
        Ok(WavWriter { file, samples: 0 })
    }

    pub fn write(&mut self, samples: &[f32]) -> Result<()> {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()).collect();
        self.file.write_all(&bytes)?;
        self.samples += samples.len() as u32;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&wav_header(self.samples * 2))?;
        Ok(())
    }
}

fn wav_header(bytes: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&SPEECH_RATE.to_le_bytes());
    out.extend_from_slice(&(SPEECH_RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&bytes.to_le_bytes());
    out
}
