use std::time::{Duration, Instant};

use super::App;

const WARMUP: Duration = Duration::from_millis(1500);
const START_MS: f64 = 5_000.0;

pub struct PlayBench {
    clip: String,
    length: Duration,
    opened_at: Option<Instant>,
    playing_at: Option<Instant>,
    shown: Vec<(Instant, f64)>,
    passes: u32,
    pass_ms: Vec<f64>,
}

impl PlayBench {
    pub fn from_env() -> Option<PlayBench> {
        let raw = std::env::var("SWITCHBOARD_REVIEW_PLAY").ok()?;
        let (clip, seconds) = raw.rsplit_once(',')?;
        Some(PlayBench {
            clip: clip.to_string(),
            length: Duration::from_secs_f64(seconds.trim().parse().ok()?),
            opened_at: None,
            playing_at: None,
            shown: Vec::new(),
            passes: 0,
            pass_ms: Vec::new(),
        })
    }

    pub fn frame_shown(&mut self, source_ms: f64) {
        if self.playing_at.is_some_and(|t| t.elapsed() >= WARMUP) {
            self.shown.push((Instant::now(), source_ms));
        }
    }

    pub fn pass(&mut self, took: Duration) {
        if self.playing_at.is_some_and(|t| t.elapsed() >= WARMUP) {
            self.passes += 1;
            self.pass_ms.push(took.as_secs_f64() * 1e3);
        }
    }

    fn report(&self, scale: f32, preview: Option<[usize; 2]>, on_surface: bool) {
        let mut pass = self.pass_ms.clone();
        let seconds = self.playing_at.map_or(0.0, |t| (t.elapsed().as_secs_f64() - WARMUP.as_secs_f64()).max(0.001));
        pass.sort_by(f64::total_cmp);
        let at = |q: f64| pass.get(((pass.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0);
        eprintln!(
            "play bench: surface {on_surface}, scale {scale}, ui passes {:.0}/s, ui build ms p50 {:.1} p95 {:.1}",
            self.passes as f64 / seconds,
            at(0.5),
            at(0.95)
        );
        if on_surface {
            return;
        }
        let Some((first, last)) = self.shown.first().zip(self.shown.last()) else {
            eprintln!("play bench: no frames were shown");
            return;
        };
        let wall = (last.0 - first.0).as_secs_f64() * 1e3;
        let quantile = |v: &mut Vec<f64>, q: f64| {
            v.sort_by(f64::total_cmp);
            v.get(((v.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0)
        };
        let mut gaps: Vec<f64> = self.shown.windows(2).map(|w| (w[1].0 - w[0].0).as_secs_f64() * 1e3).collect();
        let mut judder: Vec<f64> =
            self.shown.windows(2).map(|w| ((w[1].0 - w[0].0).as_secs_f64() * 1e3 - (w[1].1 - w[0].1)).abs()).collect();
        let long = gaps.iter().filter(|g| **g > 25.0).count();
        eprintln!(
            "play bench: {:.1} fps shown over {:.1} s (media advanced {:.1} s), preview {:?} at scale {scale}",
            (self.shown.len() - 1) as f64 / wall * 1e3,
            wall / 1e3,
            (last.1 - first.1) / 1e3,
            preview.unwrap_or_default(),
        );
        eprintln!(
            "  gap ms p50 {:.1} p95 {:.1} p99 {:.1} max {:.1}, over 25 ms: {long}",
            quantile(&mut gaps, 0.5),
            quantile(&mut gaps, 0.95),
            quantile(&mut gaps, 0.99),
            quantile(&mut gaps, 1.0),
        );
        eprintln!("  judder ms p50 {:.1} p95 {:.1} p99 {:.1}", quantile(&mut judder, 0.5), quantile(&mut judder, 0.95), quantile(&mut judder, 0.99));
    }
}

impl App {
    pub(super) fn bench_step(&mut self, ctx: &egui::Context) {
        let Some(mut bench) = self.bench.take() else { return };
        ctx.request_repaint_after(Duration::from_millis(200));
        match (bench.opened_at, bench.playing_at) {
            (None, _) => {
                if let Some(path) = self.lib.find(&bench.clip).map(|c| c.path.clone()) {
                    self.open_editor(&path);
                    if let Some(ed) = &mut self.editor {
                        ed.playback.set_volume(0.0, true);
                        ed.seek(START_MS, true);
                    }
                    bench.opened_at = Some(Instant::now());
                }
            }
            (Some(at), None) if at.elapsed() >= WARMUP => {
                if let Some(ed) = &mut self.editor {
                    ed.toggle_play();
                }
                bench.playing_at = Some(Instant::now());
            }
            (_, Some(at)) if at.elapsed() >= WARMUP + bench.length => {
                bench.report(ctx.pixels_per_point(), self.editor.as_ref().map(|e| e.preview_pixels()), self.editor.as_ref().is_some_and(|e| e.playback.on_surface()));
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
            _ => {}
        }
        self.bench = Some(bench);
    }
}
