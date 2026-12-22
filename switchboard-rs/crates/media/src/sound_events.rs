use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail};

const BANDS: usize = 64;
const FRAMES: usize = 96;
const FFT: usize = 512;
const WINDOW: usize = 400;
const HOP: usize = 160;
const PATCH_HOP: usize = 48;
const CLASSES: usize = 521;
const STRIDES: [usize; 13] = [1, 2, 1, 2, 1, 2, 1, 1, 1, 1, 1, 2, 1];

pub const STEP_SAMPLES: usize = HOP * PATCH_HOP;
pub const SPAN_SAMPLES: usize = HOP * (FRAMES - 1) + WINDOW;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Heard {
    pub level: f32,
    pub speech: f32,
    pub laugh: f32,
    pub shout: f32,
    pub cheer: f32,
}

struct Depthwise {
    weights: Vec<f32>,
    bias: Vec<f32>,
    stride: usize,
}

struct Pointwise {
    weights: Vec<f32>,
    bias: Vec<f32>,
}

pub struct SoundEvents {
    first: Pointwise,
    layers: Vec<(Depthwise, Pointwise)>,
    last: Pointwise,
    mel: Vec<(usize, Vec<f32>)>,
    window: Vec<f32>,
    turns: Vec<(f32, f32)>,
}

struct Wire<'a>(&'a [u8]);

impl<'a> Wire<'a> {
    fn varint(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for i in 0..10 {
            let (b, rest) = self.0.split_first()?;
            self.0 = rest;
            v |= ((b & 0x7f) as u64) << (7 * i);
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }

    fn field(&mut self) -> Option<(u64, &'a [u8], u64)> {
        let tag = self.varint()?;
        Some(match tag & 7 {
            0 => (tag >> 3, &[], self.varint()?),
            1 => (tag >> 3, self.take(8)?, 0),
            2 => {
                let n = self.varint()? as usize;
                (tag >> 3, self.take(n)?, 0)
            }
            5 => (tag >> 3, self.take(4)?, 0),
            _ => return None,
        })
    }
}

fn half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let (exp, frac) = ((bits >> 10) & 0x1f, (bits & 0x3ff) as f32);
    sign * match exp {
        0 => frac * 2f32.powi(-24),
        31 => f32::INFINITY,
        e => (1.0 + frac / 1024.0) * 2f32.powi(e as i32 - 15),
    }
}

fn tensors(model: &[u8]) -> Result<HashMap<String, Vec<f32>>> {
    let mut found = HashMap::new();
    let mut top = Wire(model);
    while let Some((field, graph, _)) = top.field() {
        if field != 7 {
            continue;
        }
        let mut graph = Wire(graph);
        while let Some((field, tensor, _)) = graph.field() {
            if field != 5 {
                continue;
            }
            let (mut name, mut kind, mut raw) = (String::new(), 0, &[][..]);
            let mut tensor = Wire(tensor);
            while let Some((field, bytes, value)) = tensor.field() {
                match field {
                    2 => kind = value,
                    8 => name = String::from_utf8_lossy(bytes).into_owned(),
                    9 => raw = bytes,
                    _ => {}
                }
            }
            let values = match kind {
                1 => raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect(),
                10 => raw.as_chunks::<2>().0.iter().map(|b| half(u16::from_le_bytes(*b))).collect(),
                _ => continue,
            };
            found.insert(name, values);
        }
    }
    Ok(found)
}

fn transpose(weights: &[f32], outputs: usize) -> Vec<f32> {
    let inputs = weights.len() / outputs;
    (0..inputs).flat_map(|i| (0..outputs).map(move |o| weights[o * inputs + i])).collect()
}

#[inline(always)]
fn mix_body(input: &[f32], weights: &[f32], bias: &[f32], out: &mut [f32]) {
    let outputs = bias.len();
    out.copy_from_slice(bias);
    for (values, rows) in input.chunks(4).zip(weights.chunks(outputs * 4)) {
        if values.iter().all(|v| *v == 0.0) {
            continue;
        }
        if let (&[a, b, c, d], true) = (values, rows.len() == outputs * 4) {
            let (r0, rest) = rows.split_at(outputs);
            let (r1, rest) = rest.split_at(outputs);
            let (r2, r3) = rest.split_at(outputs);
            for ((((o, x), y), z), w) in out.iter_mut().zip(r0).zip(r1).zip(r2).zip(r3) {
                *o += a * x + b * y + c * z + d * w;
            }
        } else {
            for (v, row) in values.iter().zip(rows.chunks_exact(outputs)) {
                for (o, x) in out.iter_mut().zip(row) {
                    *o += v * x;
                }
            }
        }
    }
}

#[target_feature(enable = "avx2,fma")]
fn mix_wide(input: &[f32], weights: &[f32], bias: &[f32], out: &mut [f32]) {
    mix_body(input, weights, bias, out);
}

fn mix(wide: bool, input: &[f32], weights: &[f32], bias: &[f32], out: &mut [f32]) {
    if wide {
        unsafe { mix_wide(input, weights, bias, out) }
    } else {
        mix_body(input, weights, bias, out)
    }
}

fn relu(values: &mut [f32]) {
    for v in values {
        *v = v.max(0.0);
    }
}

struct Map {
    rows: usize,
    cols: usize,
    data: Vec<f32>,
}

impl Depthwise {
    fn run(&self, input: &Map) -> Map {
        let channels = self.bias.len();
        let (rows, cols) = (input.rows.div_ceil(self.stride), input.cols.div_ceil(self.stride));
        let lead = if self.stride == 1 { 1 } else { 0 };
        let mut data = vec![0.0; rows * cols * channels];
        for (i, out) in data.chunks_exact_mut(channels).enumerate() {
            let (r, c) = (i / cols * self.stride, i % cols * self.stride);
            out.copy_from_slice(&self.bias);
            for tap in 0..9 {
                let (y, x) = ((r + tap / 3).wrapping_sub(lead), (c + tap % 3).wrapping_sub(lead));
                if y >= input.rows || x >= input.cols {
                    continue;
                }
                let from = &input.data[(y * input.cols + x) * channels..][..channels];
                let weights = &self.weights[tap * channels..][..channels];
                for ((o, v), w) in out.iter_mut().zip(from).zip(weights) {
                    *o += v * w;
                }
            }
            relu(out);
        }
        Map { rows, cols, data }
    }
}

impl SoundEvents {
    pub fn load(model: &[u8]) -> Result<SoundEvents> {
        let mut all = tensors(model)?;
        let mut get = |name: &str, len: usize| -> Result<Vec<f32>> {
            let values = all.remove(name).or_else(|| all.remove(&format!("{name}_h"))).with_context(|| format!("the sound model has no {name}"))?;
            if values.len() != len {
                bail!("the sound model's {name} has an unexpected size");
            }
            Ok(values)
        };
        let first = Pointwise { weights: transpose(&get("layer1_conv_w", 32 * 9)?, 32), bias: get("layer1_conv_b", 32)? };
        let widths = [32, 64, 128, 128, 256, 256, 512, 512, 512, 512, 512, 512, 1024, 1024];
        let mut layers = Vec::new();
        for (i, stride) in STRIDES.into_iter().enumerate() {
            let (n, inputs, outputs) = (i + 2, widths[i], widths[i + 1]);
            let deep = Depthwise {
                weights: transpose(&get(&format!("layer{n}_depthwise_conv_w"), inputs * 9)?, inputs),
                bias: get(&format!("layer{n}_depthwise_conv_b"), inputs)?,
                stride,
            };
            let point = Pointwise {
                weights: transpose(&get(&format!("layer{n}_pointwise_conv_w"), inputs * outputs)?, outputs),
                bias: get(&format!("layer{n}_pointwise_conv_b"), outputs)?,
            };
            layers.push((deep, point));
        }
        let last = Pointwise { weights: get("logits_w", 1024 * CLASSES)?, bias: get("logits_b", CLASSES)? };
        let window = (0..WINDOW).map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / WINDOW as f32).cos()).collect();
        let turns = (0..FFT / 2)
            .map(|i| {
                let a = -std::f32::consts::TAU * i as f32 / FFT as f32;
                (a.cos(), a.sin())
            })
            .collect();
        Ok(SoundEvents { first, layers, last, mel: mel_bands(), window, turns })
    }

    fn spectrum(&self, frame: &[f32]) -> [f32; FFT / 2 + 1] {
        let mut v = [(0.0f32, 0.0f32); FFT];
        for (i, (s, w)) in frame.iter().zip(&self.window).enumerate() {
            v[(i as u32).reverse_bits() as usize >> (32 - FFT.trailing_zeros())].0 = s * w;
        }
        let mut size = 2;
        while size <= FFT {
            let skip = FFT / size;
            for block in v.chunks_exact_mut(size) {
                let (low, high) = block.split_at_mut(size / 2);
                for (i, (a, b)) in low.iter_mut().zip(high).enumerate() {
                    let (c, s) = self.turns[i * skip];
                    let t = (b.0 * c - b.1 * s, b.0 * s + b.1 * c);
                    *b = (a.0 - t.0, a.1 - t.1);
                    *a = (a.0 + t.0, a.1 + t.1);
                }
            }
            size *= 2;
        }
        std::array::from_fn(|i| v[i].0.hypot(v[i].1))
    }

    fn log_mel(&self, samples: &[f32]) -> Vec<f32> {
        let frames = if samples.len() < WINDOW { 0 } else { (samples.len() - WINDOW) / HOP + 1 };
        let mut out = Vec::with_capacity(frames * BANDS);
        for f in 0..frames {
            let spectrum = self.spectrum(&samples[f * HOP..f * HOP + WINDOW]);
            out.extend(self.mel.iter().map(|(from, weights)| {
                let sum: f32 = spectrum[*from..].iter().zip(weights).map(|(a, b)| a * b).sum();
                (sum + 0.001).ln()
            }));
        }
        out
    }

    fn scores(&self, patch: &[f32], wide: bool) -> Vec<f32> {
        let (rows, cols) = (FRAMES / 2, BANDS / 2);
        let mut map = Map { rows, cols, data: vec![0.0; rows * cols * 32] };
        for (i, out) in map.data.chunks_exact_mut(32).enumerate() {
            let (r, c) = (i / cols * 2, i % cols * 2);
            let taps: [f32; 9] = std::array::from_fn(|t| {
                let (y, x) = (r + t / 3, c + t % 3);
                if y < FRAMES && x < BANDS { patch[y * BANDS + x] } else { 0.0 }
            });
            mix(wide, &taps, &self.first.weights, &self.first.bias, out);
            relu(out);
        }
        for (deep, point) in &self.layers {
            let filtered = deep.run(&map);
            let (inputs, outputs) = (deep.bias.len(), point.bias.len());
            let mut data = vec![0.0; filtered.rows * filtered.cols * outputs];
            for (from, to) in filtered.data.chunks_exact(inputs).zip(data.chunks_exact_mut(outputs)) {
                mix(wide, from, &point.weights, &point.bias, to);
                relu(to);
            }
            map = Map { rows: filtered.rows, cols: filtered.cols, data };
        }
        let cells = (map.rows * map.cols) as f32;
        let mut pooled = vec![0.0f32; 1024];
        for cell in map.data.chunks_exact(1024) {
            for (p, v) in pooled.iter_mut().zip(cell) {
                *p += v / cells;
            }
        }
        let mut logits = vec![0.0; CLASSES];
        mix(wide, &pooled, &self.last.weights, &self.last.bias, &mut logits);
        logits.iter().map(|v| 1.0 / (1.0 + (-v).exp())).collect()
    }

    pub fn listen(&self, samples: &[f32], quiet: f32) -> Vec<Heard> {
        let wide = is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma");
        let steps = if samples.len() < SPAN_SAMPLES { 0 } else { (samples.len() - SPAN_SAMPLES) / STEP_SAMPLES + 1 };
        (0..steps)
            .map(|i| {
                let span = &samples[i * STEP_SAMPLES..][..SPAN_SAMPLES];
                let level = (span.iter().map(|s| s * s).sum::<f32>() / span.len() as f32).sqrt();
                if level < quiet {
                    return Heard { level, ..Default::default() };
                }
                let s = self.scores(&self.log_mel(span), wide);
                let top = |r: std::ops::RangeInclusive<usize>| s[r].iter().copied().fold(0.0, f32::max);
                Heard { level, speech: top(0..=2), laugh: top(13..=18), shout: top(6..=11), cheer: top(61..=64) }
            })
            .collect()
    }
}

fn mel_bands() -> Vec<(usize, Vec<f32>)> {
    let mel = |hz: f64| 1127.0 * (1.0 + hz / 700.0).ln();
    let (low, high) = (mel(125.0), mel(7500.0));
    let edge = |i: usize| low + (high - low) * i as f64 / (BANDS + 1) as f64;
    (0..BANDS)
        .map(|b| {
            let (left, center, right) = (edge(b), edge(b + 1), edge(b + 2));
            let weights: Vec<f64> = (0..=FFT / 2)
                .map(|i| {
                    let m = mel(i as f64 * 16_000.0 / FFT as f64);
                    if i == 0 { 0.0 } else { ((m - left) / (center - left)).min((right - m) / (right - center)).max(0.0) }
                })
                .collect();
            let from = weights.iter().position(|w| *w > 0.0).unwrap_or(0);
            let to = weights.iter().rposition(|w| *w > 0.0).map_or(from, |i| i + 1);
            (from, weights[from..to].iter().map(|w| *w as f32).collect())
        })
        .collect()
}

pub fn load_file(path: &std::path::Path) -> Result<SoundEvents> {
    SoundEvents::load(&std::fs::read(path).map_err(|e| anyhow!("couldn't read the sound model: {e}"))?)
}
