use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use switchboard_media::TrackRole;
use switchboard_media::sound_events::{Heard, STEP_SAMPLES, SPAN_SAMPLES, SoundEvents, load_file};
use switchboard_media::speech::{SPEECH_RATE, SpeechAudio};

use crate::ui::task::Job;

const CHUNK_STEPS: usize = 125;
const QUIET: f32 = 0.0018;
const MOST_THREADS: usize = 6;
const STEP_MS: f64 = STEP_SAMPLES as f64 * 1000.0 / SPEECH_RATE as f64;
const SPAN_MS: f64 = SPAN_SAMPLES as f64 * 1000.0 / SPEECH_RATE as f64;
const APART_MS: f64 = 25_000.0;
const MOST_FOUND: usize = 30;
const LOWEST_SCORE: f32 = 0.35;
const FAINTEST_SCORE: f32 = 0.22;
const QUIET_STRETCH_MS: f64 = 180_000.0;
const DEVIATIONS: f32 = 1.5;
const LAUGH: f32 = 2.0;
const SHOUT: f32 = 1.2;
const CHEER: f32 = 0.8;
const TOGETHER: f32 = 0.8;
const LOUD: f32 = 0.4;
const SMOOTHING: [f32; 5] = [0.12, 0.24, 0.28, 0.24, 0.12];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Found {
    pub at_ms: i64,
    pub label: &'static str,
}

pub fn below_normal_thread() {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

pub fn find(path: &Path, roles: &[Option<TrackRole>], job: &Job) -> Result<Vec<Found>> {
    job.stage("Getting ready\u{2026}", None);
    let model = crate::packs::sound_model(job.cancel(), &|f| job.stage("Downloading the listening model (8 MB)", Some(f)))?;
    let events = load_file(&model)?;
    let audio = SpeechAudio::open(path)?;
    let tracks: Vec<Vec<Heard>> = hear(&events, &audio, roles.len(), job)?;
    Ok(rank(&tracks, roles))
}

fn hear(events: &SoundEvents, audio: &SpeechAudio, tracks: usize, job: &Job) -> Result<Vec<Vec<Heard>>> {
    let steps = ((audio.duration_ms() - SPAN_MS) / STEP_MS).floor().max(0.0) as usize + 1;
    let chunks = steps.div_ceil(CHUNK_STEPS);
    let jobs = chunks * tracks;
    let next = AtomicUsize::new(0);
    let finished = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Vec<Heard>>>> = Mutex::new(vec![None; jobs]);
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get() / 2).clamp(1, MOST_THREADS).min(jobs.max(1));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                below_normal_thread();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= jobs || job.check().is_err() || failure.lock().unwrap().is_some() {
                        return;
                    }
                    let (track, first) = (i % tracks, i / tracks * CHUNK_STEPS);
                    let count = CHUNK_STEPS.min(steps - first);
                    let from = first as f64 * STEP_MS;
                    let to = from + (count - 1) as f64 * STEP_MS + SPAN_MS + 1.0;
                    match audio.read(track, from, to, job.cancel()) {
                        Ok(samples) => {
                            let mut heard = events.listen(&samples, QUIET);
                            heard.resize(count, Heard::default());
                            results.lock().unwrap()[i] = Some(heard);
                        }
                        Err(e) => {
                            failure.lock().unwrap().get_or_insert(e);
                            return;
                        }
                    }
                    let done = finished.fetch_add(1, Ordering::Relaxed) + 1;
                    job.stage("Listening for good moments", Some(done as f32 / jobs as f32));
                }
            });
        }
    });
    job.check()?;
    if let Some(e) = failure.into_inner().unwrap() {
        return Err(e);
    }
    let mut by_track = vec![Vec::with_capacity(steps); tracks];
    for (i, heard) in results.into_inner().unwrap().into_iter().enumerate() {
        by_track[i % tracks].extend(heard.unwrap_or_default());
    }
    Ok(by_track)
}

fn rank(tracks: &[Vec<Heard>], roles: &[Option<TrackRole>]) -> Vec<Found> {
    let voice = |r: &Option<TrackRole>| matches!(r, Some(TrackRole::Microphone | TrackRole::Chat));
    let any_voice = roles.iter().any(voice);
    let is_voice: Vec<bool> = roles.iter().map(|r| !any_voice || voice(r)).collect();
    let steps = tracks.iter().map(Vec::len).max().unwrap_or(0);
    let at = |t: usize, i: usize| tracks[t].get(i).copied().unwrap_or_default();
    let decibels = |level: f32| 20.0 * level.max(QUIET).log10();
    let voice_level = |i: usize| (0..tracks.len()).filter(|t| is_voice[*t]).map(|t| decibels(at(t, i).level)).fold(decibels(QUIET), f32::max);
    let spoken: Vec<f32> = (0..steps).map(voice_level).filter(|l| *l > decibels(QUIET)).collect();
    let (usual, spread) = mean_and_deviation(&spoken);

    let parts: Vec<[f32; 4]> = (0..steps)
        .map(|i| {
            let strongest = |pick: fn(&Heard) -> f32, aside: f32| {
                (0..tracks.len()).map(|t| pick(&at(t, i)) * if is_voice[t] { 1.0 } else { aside }).fold(0.0, f32::max)
            };
            let mut talking: Vec<f32> = (0..tracks.len()).filter(|t| any_voice && is_voice[*t]).map(|t| at(t, i).speech).collect();
            talking.sort_by(|a, b| b.total_cmp(a));
            let together = if talking.len() > 1 { (talking[0] * talking[1]).sqrt() } else { 0.0 };
            let loud = ((voice_level(i) - usual) / (spread.max(3.0) * 2.5)).clamp(0.0, 1.0);
            [
                LAUGH * strongest(|h| h.laugh, 0.8),
                SHOUT * strongest(|h| h.shout, 0.5) + CHEER * strongest(|h| h.cheer, 0.5),
                TOGETHER * together,
                LOUD * loud,
            ]
        })
        .collect();
    let smooth: Vec<[f32; 4]> = (0..steps)
        .map(|i| {
            let mut sum = [0.0; 4];
            for (k, weight) in SMOOTHING.iter().enumerate() {
                if let Some(p) = (i + k).checked_sub(SMOOTHING.len() / 2).and_then(|n| parts.get(n)) {
                    sum.iter_mut().zip(p).for_each(|(s, v)| *s += v * weight);
                }
            }
            sum
        })
        .collect();
    let scores: Vec<f32> = smooth.iter().map(|p| p.iter().sum()).collect();
    let (mean, deviation) = mean_and_deviation(&scores);
    let threshold = (mean + DEVIATIONS * deviation).max(LOWEST_SCORE);
    let worth_a_look = (steps as f64 * STEP_MS / QUIET_STRETCH_MS) as usize;
    let mut order: Vec<usize> = (0..steps).filter(|&i| scores[i] >= FAINTEST_SCORE).collect();
    order.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]));
    let time = |i: usize| i as f64 * STEP_MS + SPAN_MS / 2.0;
    let mut chosen: Vec<usize> = Vec::new();
    for i in order {
        if scores[i] < threshold && chosen.len() >= worth_a_look {
            break;
        }
        if chosen.iter().all(|c| (time(*c) - time(i)).abs() >= APART_MS) {
            chosen.push(i);
            if chosen.len() == MOST_FOUND {
                break;
            }
        }
    }
    chosen.sort_unstable();
    chosen
        .into_iter()
        .map(|i| {
            const LABELS: [&str; 4] = ["Laughing", "Shouting", "Everyone talking", "Loud moment"];
            let strongest = (0..4).max_by(|a, b| smooth[i][*a].total_cmp(&smooth[i][*b])).unwrap_or(3);
            Found { at_ms: time(i) as i64, label: LABELS[strongest] }
        })
        .collect()
}

fn mean_and_deviation(values: &[f32]) -> (f32, f32) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    let mean = values.iter().sum::<f32>() / values.len() as f32;
    (mean, (values.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / values.len() as f32).sqrt())
}
