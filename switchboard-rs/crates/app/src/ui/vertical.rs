use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result};
use egui::{Align, Color32, CornerRadius, Frame, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use switchboard_export::{Encoders, ExportJob, Progress, SizeTarget};
use switchboard_project::{
    Canvas, CaptionLine, CaptionStyle, CaptionWord, Captions, Facecam, Framing, FramingBackground, FramingKeyframe, FramingMode, Interpolation,
    Project, Segment, Speaker, VideoEdits, canvas_dimensions, now_ms,
};

use super::App;
use super::editor::captions::heard_tracks;
use super::editor::{Editor, preview};
use super::library::duration_label;
use super::task::{Job, Task};
use super::theme::*;
use super::widgets::{self, Kind, button, segmented};
use crate::protocol::Request;
use crate::scene;
use crate::settings::{VerticalClips, VerticalLayout};
use crate::transcribe::{self, Part};

const PREVIEW_H: f32 = 464.0;
const PHONE_SIZE: (u32, u32) = (1080, 1920);
const MEGABYTES_PER_SECOND: u64 = 3;
const SIDE_W: f32 = 380.0;
const HANDLE: f32 = 14.0;
const SMALLEST_CAMERA: f64 = 0.06;
const CAPTION_HEIGHT: f64 = 0.7;

pub(super) struct Vertical {
    look: VerticalClips,
    ranges: Vec<(i64, i64, i64)>,
    grab: Option<(Grab, egui::Vec2)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Grab {
    Game,
    Camera,
    CameraSize,
}

#[derive(Clone)]
pub(crate) struct Finished {
    pub file: String,
    pub title: String,
}

pub(super) struct VerticalWork {
    task: Task<()>,
    finished: Arc<Mutex<Vec<Finished>>>,
    saved: usize,
    pub source: String,
}

pub(crate) struct Order {
    pub source: Segment,
    pub path: PathBuf,
    pub dir: PathBuf,
    pub game: String,
    pub ranges: Vec<(i64, i64, i64)>,
    pub look: VerticalClips,
    pub tracks: Vec<(usize, Option<Speaker>)>,
    pub language: String,
}

fn framing(look: &VerticalClips) -> Framing {
    let key = FramingKeyframe { time_ms: 0, x: look.side, y: 0.5, zoom: 1.0, transition: Interpolation::default() };
    match look.layout {
        VerticalLayout::Gameplay => Framing { mode: FramingMode::Fill, keyframes: vec![key], ..Default::default() },
        VerticalLayout::WholeScreen => Framing { mode: FramingMode::Fit, background: FramingBackground::Blur, ..Default::default() },
        VerticalLayout::Facecam => Framing { mode: FramingMode::Fill, keyframes: vec![key], facecam: Some(look.facecam), ..Default::default() },
    }
}

fn edits(source: &Segment, look: &VerticalClips) -> VideoEdits {
    VideoEdits { framing: Some(framing(look)), captions: None, ..source.edits().cloned().unwrap_or_default() }
}

fn captions(style: CaptionStyle) -> Captions {
    Captions { style, y: CAPTION_HEIGHT, ..Default::default() }
}

pub(crate) fn camera_shape(camera: &mut Facecam, source: (f64, f64), canvas: (f64, f64)) {
    let ratio = canvas.0 / (canvas.1 * camera.share) * source.1 / source.0;
    let widest = ratio.min(1.0);
    camera.width = camera.width.clamp(SMALLEST_CAMERA.min(widest), widest);
    camera.height = camera.width / ratio;
    camera.x = camera.x.clamp(0.0, 1.0 - camera.width);
    camera.y = camera.y.clamp(0.0, 1.0 - camera.height);
}

fn game_width(look: &VerticalClips, source: (f64, f64), canvas: (f64, f64)) -> f64 {
    let room = canvas.1 * if look.layout == VerticalLayout::Facecam { 1.0 - look.facecam.share } else { 1.0 };
    (canvas.0 / room * source.1 / source.0).min(1.0)
}

impl App {
    pub(in crate::ui) fn ask_vertical(&mut self, ed: &mut Editor, ranges: Vec<(i64, i64, i64)>) {
        let Some(first) = ranges.first() else { return };
        ed.playback.pause();
        ed.seek_source(first.2);
        let look = self.draft.as_ref().map(|s| s.vertical_clips).unwrap_or_default();
        self.vertical = Some(Vertical { look, ranges, grab: None });
    }

    pub(super) fn sample_vertical(&mut self, ed: &mut Editor, layout: VerticalLayout) {
        self.ask_vertical(ed, vec![(4_000, 29_000, 24_000), (31_000, 52_000, 47_000)]);
        if let Some(v) = &mut self.vertical {
            v.look.layout = layout;
            v.look.captions = Some(CaptionStyle::Highlight);
        }
    }

    pub(super) fn vertical_dialog(&mut self, ctx: &egui::Context, ed: &mut Editor) {
        let Some(mut v) = self.vertical.take() else { return };
        let Some((segment, info)) = ed.project().segments.first().and_then(|s| Some((s.clone(), ed.infos.get(&s.clip_id)?.clone()))) else { return };
        let source = (info.width.max(2), info.height.max(2));
        let canvas = canvas_dimensions(source.0, source.1, Canvas::Vertical);
        let real = ((source.0 as f64, source.1 as f64), (canvas.0 as f64, canvas.1 as f64));
        camera_shape(&mut v.look.facecam, real.0, real.1);
        let ffmpeg = switchboard_export::locate_ffmpeg().is_some();
        let (mut close, mut go) = (false, false);
        let modal = egui::Modal::new(egui::Id::new("vertical-clips"))
            .frame(
                Frame::new()
                    .fill(SURFACE_1)
                    .corner_radius(CornerRadius::same(R_OVERLAY))
                    .inner_margin(Margin::same(20))
                    .shadow(ctx.global_style().visuals.popup_shadow),
            )
            .show(ctx, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 20.0;
                    let (area, _) = ui.allocate_exact_size(vec2((PREVIEW_H * 9.0 / 16.0).round(), PREVIEW_H), Sense::hover());
                    result_preview(ui, area, ed, &segment, &v.look, source);
                    ui.vertical(|ui| {
                        ui.set_width(SIDE_W);
                        ui.set_height(PREVIEW_H);
                        ui.label(RichText::new("Vertical clips").font(font_strong(15.0)).color(TEXT));
                        ui.add_space(10.0);
                        let layouts =
                            [(VerticalLayout::Gameplay, "Gameplay"), (VerticalLayout::WholeScreen, "Whole screen"), (VerticalLayout::Facecam, "Camera on top")];
                        widgets::segmented_wide(ui, &mut v.look.layout, &layouts, "Layout", SIDE_W);
                        ui.add_space(12.0);
                        if v.look.layout != VerticalLayout::WholeScreen {
                            source_picker(ui, ed, &mut v, real);
                            ui.add_space(6.0);
                        }
                        if v.look.layout == VerticalLayout::Facecam {
                            let mut share = v.look.facecam.share as f32;
                            if widgets::fader_row(ui, "Camera", &format!("{:.0}%", share * 100.0), &mut share, 0.2..=0.6, ACCENT).changed() {
                                v.look.facecam.share = share as f64;
                                camera_shape(&mut v.look.facecam, real.0, real.1);
                            }
                        }
                        widgets::labeled_row(ui, "Captions", |ui| {
                            let styles = [
                                (None, "Off"),
                                (Some(CaptionStyle::Highlight), "Highlight"),
                                (Some(CaptionStyle::Outline), "Plain"),
                                (Some(CaptionStyle::Box), "Box"),
                            ];
                            segmented(ui, &mut v.look.captions, &styles, "Captions");
                        });
                        let note = if !ffmpeg {
                            let downloading = self.state.as_ref().is_some_and(|s| !matches!(s.ffmpeg, crate::protocol::FfmpegState::Failed { .. }));
                            Some(if downloading {
                                "FFmpeg is still being downloaded. This works as soon as it's ready.".to_string()
                            } else {
                                "FFmpeg isn't on this PC yet. Share any clip to download it, then come back.".to_string()
                            })
                        } else {
                            v.look.captions.and(crate::packs::caption_download_mb()).map(|mb| format!("The first captions download {mb} MB."))
                        };
                        if let Some(note) = note {
                            ui.label(RichText::new(note).font(font(12.0)).color(TEXT_DESCRIPTION));
                        }
                        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                            ui.horizontal(|ui| {
                                let label = if v.ranges.len() == 1 { "Make 1 clip".into() } else { format!("Make {} clips", v.ranges.len()) };
                                go = button(ui, Kind::Primary, None, &label, ffmpeg).clicked();
                                close = button(ui, Kind::Secondary, None, "Cancel", true).clicked();
                                let total: i64 = v.ranges.iter().map(|r| r.1 - r.0).sum();
                                ui.label(RichText::new(duration_label(total as f64 / 1000.0)).font(font(12.5)).color(TEXT_DESCRIPTION));
                            });
                        });
                    });
                });
            });
        if go && self.review_state.is_none() {
            self.start_vertical(ed, segment, v);
        } else if !close && !modal.should_close() {
            self.vertical = Some(v);
        }
    }

    fn start_vertical(&mut self, ed: &Editor, source: Segment, v: Vertical) {
        let Some(path) = ed.paths.get(&source.clip_id).cloned() else { return };
        let Some(dir) = path.parent().map(Path::to_path_buf) else { return };
        let mut language = "auto".to_string();
        if let Some(mut s) = self.draft.clone() {
            language = s.caption_language.clone();
            if s.vertical_clips != v.look {
                s.vertical_clips = v.look;
                self.apply(s);
            }
        }
        let tracks = ed.infos.get(&source.clip_id).map(|i| heard_tracks(&source, i)).unwrap_or_default();
        let order = Order { path, dir, game: ed.moments.game.clone(), ranges: v.ranges, look: v.look, tracks, language, source: source.clone() };
        let finished = Arc::new(Mutex::new(Vec::new()));
        let sink = finished.clone();
        let task = Task::start(&self.ctx, "vertical-clips", move |job| make(order, &sink, job));
        self.vertical_work = Some(VerticalWork { task, finished, saved: 0, source: source.clip_id });
    }

    pub(super) fn poll_vertical(&mut self) {
        let Some(work) = &mut self.vertical_work else { return };
        let done = work.task.poll();
        let fresh = std::mem::take(&mut *work.finished.lock().unwrap());
        work.saved += fresh.len();
        let saved = work.saved;
        if !fresh.is_empty() {
            for f in fresh {
                self.link.send(Request::UpdateClip { file: f.file, favorite: None, title: Some(Some(f.title)) });
            }
            self.lib.refresh();
        }
        let Some(result) = done else { return };
        self.vertical_work = None;
        let count = if saved == 1 { "1 vertical clip".to_string() } else { format!("{saved} vertical clips") };
        match result {
            Ok(()) => self.tell(true, format!("{count} saved")),
            Err(e) if saved == 0 => self.tell(false, format!("The vertical clips couldn't be made: {e:#}")),
            Err(e) => self.tell(false, format!("{count} saved, then it stopped: {e:#}")),
        }
    }

    pub(super) fn vertical_progress(&mut self, ui: &mut Ui) {
        let Some(work) = &self.vertical_work else { return };
        let (stage, fraction) = work.task.stage();
        ui.add_space(10.0);
        Frame::new().fill(SURFACE_1).corner_radius(CornerRadius::same(R_OVERLAY)).inner_margin(Margin::symmetric(14, 8)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(stage).font(font(13.0)).color(TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if button(ui, Kind::Ghost, None, "Cancel", true).clicked() {
                        self.vertical_work = None;
                    }
                    let (bar, _) = ui.allocate_exact_size(vec2(160.0, 6.0), Sense::hover());
                    widgets::level_bar(ui, bar, fraction.unwrap_or(0.0).powi(2), ACCENT);
                });
            });
        });
    }

    pub(super) fn working(&self) -> bool {
        self.vertical_work.is_some() || self.condense.as_ref().is_some_and(|c| c.working) || self.editor.as_ref().is_some_and(Editor::working)
    }

    pub(in crate::ui) fn vertical_busy(&self, file: &str) -> Option<(String, Option<f32>)> {
        self.vertical_work.as_ref().filter(|w| w.source == file).map(|w| w.task.stage())
    }

    pub(in crate::ui) fn cancel_vertical(&mut self) {
        self.vertical_work = None;
    }
}

fn result_preview(ui: &Ui, area: Rect, ed: &Editor, segment: &Segment, look: &VerticalClips, source: (u32, u32)) {
    let p = ui.painter_at(area);
    p.rect_filled(area, CornerRadius::ZERO, Color32::BLACK);
    let Some(picture) = ed.preview_picture() else { return };
    let ppp = ui.ctx().pixels_per_point();
    let mut edits = edits(segment, look);
    let size = ((area.width() * ppp) as u32, (area.height() * ppp) as u32);
    let framed = scene::picture(Canvas::Vertical, Some(&edits), source, size, 0.0);
    let on_screen = |a: [f32; 4]| Rect::from_min_size(area.min + vec2(a[0], a[1]) / ppp, vec2(a[2], a[3]) / ppp);
    preview::paint_picture(&p, &framed, &picture, edits.flip_horizontal.unwrap_or(false), &on_screen);
    if let Some(style) = look.captions {
        let word = |i: i64, text: &str| CaptionWord { start_ms: i, end_ms: i + 1, text: text.into() };
        let words = vec![word(0, "What"), word(1, "you"), word(2, "say"), word(3, "goes"), word(4, "here")];
        edits.captions = Some(Captions { lines: vec![CaptionLine { id: String::new(), speaker: None, words }], ..captions(style) });
        for c in scene::captions(Some(&edits), size, 2.0) {
            preview::draw_caption(&p, &c, |x, y| area.min + vec2(x, y) / ppp, ppp);
        }
    }
}

fn source_picker(ui: &mut Ui, ed: &Editor, v: &mut Vertical, (source, canvas): ((f64, f64), (f64, f64))) {
    let width = SIDE_W;
    let (area, response) = ui.allocate_exact_size(vec2(width, (width * (source.1 / source.0) as f32).round().min(214.0)), Sense::click_and_drag());
    let p = ui.painter_at(area.expand(2.0));
    p.rect_filled(area, CornerRadius::ZERO, Color32::BLACK);
    if let Some(picture) = ed.preview_picture() {
        p.image(picture.texture, area, picture.uv, Color32::WHITE);
    }
    let flipped = ed.project().segments.first().and_then(|s| s.edits()?.flip_horizontal).unwrap_or(false);
    let place = |x: f64, y: f64, w: f64, h: f64| {
        let x = if flipped { 1.0 - x - w } else { x };
        Rect::from_min_size(area.min + vec2(x as f32 * area.width(), y as f32 * area.height()), vec2(w as f32 * area.width(), h as f32 * area.height()))
    };
    let game_w = game_width(&v.look, source, canvas);
    let game = place(v.look.side * (1.0 - game_w), 0.0, game_w, 1.0);
    let with_camera = v.look.layout == VerticalLayout::Facecam;
    let f = v.look.facecam;
    let camera = place(f.x, f.y, f.width, f.height);
    let corner = Rect::from_center_size(if flipped { camera.left_bottom() } else { camera.right_bottom() }, vec2(HANDLE, HANDLE));

    let hit = |at: egui::Pos2| {
        if with_camera && corner.expand(4.0).contains(at) {
            Some(Grab::CameraSize)
        } else if with_camera && camera.contains(at) {
            Some(Grab::Camera)
        } else {
            area.contains(at).then_some(Grab::Game)
        }
    };
    if response.drag_started()
        && let Some(at) = ui.input(|i| i.pointer.press_origin())
    {
        v.grab = hit(at).map(|g| {
            let anchor = match g {
                Grab::Game => game.min,
                Grab::Camera => camera.min,
                Grab::CameraSize => corner.center(),
            };
            (g, at - anchor)
        });
    }
    let hovering = v.grab.map(|g| g.0).or_else(|| response.hover_pos().and_then(hit));
    match hovering {
        Some(Grab::CameraSize) => ui.ctx().set_cursor_icon(if flipped { egui::CursorIcon::ResizeNeSw } else { egui::CursorIcon::ResizeNwSe }),
        Some(Grab::Camera) => ui.ctx().set_cursor_icon(egui::CursorIcon::Move),
        Some(Grab::Game) if game_w < 1.0 => ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal),
        _ => {}
    }
    if let (Some((grab, offset)), Some(at)) = (v.grab, response.interact_pointer_pos()) {
        let at = at - offset;
        let across = |x: f32, w: f64| {
            let x = ((x - area.left()) / area.width()) as f64;
            if flipped { 1.0 - x - w } else { x }
        };
        match grab {
            Grab::Game if game_w < 1.0 => v.look.side = (across(at.x, game_w) / (1.0 - game_w)).clamp(0.0, 1.0),
            Grab::Game => {}
            Grab::Camera => {
                v.look.facecam.x = across(at.x, f.width);
                v.look.facecam.y = ((at.y - area.top()) / area.height()) as f64;
            }
            Grab::CameraSize => {
                let reach = across(at.x, 0.0) - f.x;
                let ratio = f.width / f.height;
                let room = (1.0 - f.x).min((1.0 - f.y) * ratio);
                v.look.facecam.width = reach.clamp(SMALLEST_CAMERA, room.max(SMALLEST_CAMERA));
            }
        }
        camera_shape(&mut v.look.facecam, source, canvas);
    }
    if !response.dragged() && !response.is_pointer_button_down_on() {
        v.grab = None;
    }

    let shade = Color32::from_black_alpha(130);
    p.rect_filled(Rect::from_min_max(area.min, pos2(game.left(), area.bottom())), CornerRadius::ZERO, shade);
    p.rect_filled(Rect::from_min_max(pos2(game.right(), area.top()), area.max), CornerRadius::ZERO, shade);
    let edge = |hot: bool| Stroke::new(if hot { 2.5 } else { 1.5 }, Color32::WHITE);
    p.rect_stroke(game, CornerRadius::ZERO, edge(hovering == Some(Grab::Game)), StrokeKind::Inside);
    if with_camera {
        if let Some(picture) = ed.preview_picture() {
            let at = |q: egui::Pos2| picture.uv.min + vec2((q.x - area.left()) / area.width() * picture.uv.width(), (q.y - area.top()) / area.height() * picture.uv.height());
            p.image(picture.texture, camera, Rect::from_min_max(at(camera.min), at(camera.max)), Color32::WHITE);
        }
        let hot = matches!(hovering, Some(Grab::Camera | Grab::CameraSize));
        p.rect_stroke(camera, CornerRadius::ZERO, Stroke::new(if hot { 2.5 } else { 1.5 }, ACCENT_HOVER), StrokeKind::Inside);
        p.rect_filled(Rect::from_center_size(corner.center(), vec2(8.0, 8.0)).intersect(area.expand(2.0)), CornerRadius::ZERO, ACCENT_HOVER);
    }
    let hint = if with_camera { "Drag the purple box over the camera and the white one over the action." } else { "Drag the box over the action." };
    ui.label(RichText::new(hint).font(font(12.0)).color(TEXT_DESCRIPTION));
}

pub(crate) fn make(order: Order, finished: &Mutex<Vec<Finished>>, job: &Job) -> Result<()> {
    let total = order.ranges.len();
    let _held = super::library::hold(&order.path);
    let (ffmpeg, ffprobe) = switchboard_export::locate_ffmpeg().context("FFmpeg isn't ready yet")?;
    let mut written = Vec::new();
    if order.look.captions.is_some() && !order.tracks.is_empty() {
        let parts: Vec<Part> = order
            .ranges
            .iter()
            .enumerate()
            .map(|(i, r)| Part { id: i.to_string(), path: order.path.clone(), from_ms: r.0, to_ms: r.1, tracks: order.tracks.clone() })
            .collect();
        written = transcribe::run(&parts, &order.language, job)?;
    }
    job.stage(format!("Making vertical clip 1 of {total}"), Some(0.0));
    let source = switchboard_export::probe_clip(&ffprobe, &order.source.clip_id, &order.path)?.source;
    let encoders = switchboard_export::detect_encoders(&ffmpeg);
    for (i, (from, to, at)) in order.ranges.iter().copied().enumerate() {
        job.check()?;
        let mut edits = edits(&order.source, &order.look);
        if let Some(style) = order.look.captions
            && let Some(t) = written.get_mut(i).filter(|t| !t.lines.is_empty())
        {
            edits.captions = Some(Captions { lines: std::mem::take(&mut t.lines), ..captions(style) });
        }
        let title = format!("{} \u{b7} {} \u{b7} vertical", order.game, duration_label(at as f64 / 1000.0));
        let mut project = Project::for_clip(&order.source.clip_id, &title, order.source.source_duration_ms, None, now_ms());
        project.canvas_size = Canvas::Vertical;
        project.segments = vec![Segment { trim_start_ms: from, trim_end_ms: to, video_edits: Some(edits), ..order.source.clone() }];
        project.refresh();
        let output = unused_name(&order.dir, &order.source.clip_id, "vertical");
        let target = SizeTarget::Megabytes(project.duration_ms.max(1000) as u64 * MEGABYTES_PER_SECOND / 1000);
        let export = ExportJob { project, sources: vec![source.clone()], music_path: None, target, fit_within: Some(PHONE_SIZE), output };
        let stage = format!("Making vertical clip {} of {total}", i + 1);
        let path = render(export, encoders.clone(), &ffmpeg, job, &|fraction| job.stage(stage.as_str(), Some((i as f32 + fraction) / total as f32)))?;
        let file = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        finished.lock().unwrap().push(Finished { file, title });
    }
    Ok(())
}

pub(crate) fn render(export: ExportJob, encoders: Encoders, ffmpeg: &Path, job: &Job, progress: &dyn Fn(f32)) -> Result<PathBuf> {
    let (tx, rx) = mpsc::channel();
    let handle = switchboard_export::start(export, encoders, ffmpeg.to_path_buf(), Box::new(move |p| drop(tx.send(p))));
    let outcome = loop {
        if job.check().is_err() {
            handle.cancel();
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Progress::Rendering { fraction }) => progress(fraction),
            Ok(Progress::Done { path, .. }) => break Ok(path),
            Ok(Progress::Failed { message }) => break Err(message),
            Ok(Progress::Cancelled) | Err(mpsc::RecvTimeoutError::Disconnected) => break Err("cancelled".into()),
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    handle.join();
    outcome.map_err(anyhow::Error::msg)
}

pub(crate) fn unused_name(dir: &Path, source: &str, tag: &str) -> PathBuf {
    let stem = source.rsplit_once('.').map_or(source, |s| s.0);
    let game = stem.strip_prefix("SB_").and_then(|s| s.rsplitn(3, '_').nth(2)).unwrap_or("Desktop");
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let stamp = format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}-{tag}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    (1..)
        .map(|n| dir.join(if n == 1 { format!("SB_{game}_{stamp}.mp4") } else { format!("SB_{game}_{stamp}-{n}.mp4") }))
        .find(|p| !p.exists())
        .unwrap()
}
