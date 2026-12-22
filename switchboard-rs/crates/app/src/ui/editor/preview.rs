//! Preview: the current frame on the output canvas with framing, picture
//! adjustments, flip, title and overlays applied the same way export does.
//!
//! The media host presents the picture on the GPU, on a surface this module
//! only places (see preview_surface.rs), and draws effects, overlays and
//! captions there too (see scene.rs). That surface sits above everything the
//! window paints, so while a menu, dialog or message has to be drawn over
//! the picture, frames are drawn here instead.
//!
//! Sharp and cheap at any scale: frames are decoded at the physical pixel
//! size the picture is drawn at and drawn 1:1, which the software renderer turns into a row copy. Its direct copy
//! needs a pixel-snapped quad followed by another triangle in the same mesh
//! and a texture that extends past the drawn area, so the texture carries
//! one spare column and row. Flip and picture adjustments are applied while
//! filling the texture. Animated framing (keyframes) falls back to scaled
//! drawing.

use egui::{Align2, Color32, CornerRadius, Pos2, Rect, Stroke, StrokeKind, Ui, pos2, vec2};
use switchboard_media::Frame;
use switchboard_media::scene::{Area, CaptionLook, CaptionText};
use switchboard_project::{OverlayKind, VideoEdits, canvas_dimensions, overlay_text_size};

use super::Editor;
use crate::media_host::frames;
use crate::scene;
use crate::ui::theme::*;

#[derive(Default)]
pub struct PreviewCache {
    tex: Option<egui::TextureHandle>,
    /// What the texture currently holds: (frame sequence, adjustment key).
    shown: Option<(u64, [i32; 4])>,
    /// Picture size inside the texture (one column and row smaller).
    picture: [usize; 2],
}

impl PreviewCache {
    pub fn pixels(&self) -> [usize; 2] {
        self.picture
    }
}

/// Brightness/contrast/saturation/flip as integers, so a change re-uploads.
fn adjust_key(e: Option<&VideoEdits>) -> [i32; 4] {
    let e = e.cloned().unwrap_or_default();
    [
        (e.brightness.unwrap_or(0.0) * 1000.0) as i32,
        (e.contrast.unwrap_or(1.0) * 1000.0) as i32,
        (e.saturation.unwrap_or(1.0) * 1000.0) as i32,
        e.flip_horizontal.unwrap_or(false) as i32,
    ]
}

/// The frame as a texture one pixel wider and taller than the picture (the
/// spare column and row repeat the edge), with flip and the picture
/// adjustments applied on the CPU.
fn texture_image(frame: &Frame, e: Option<&VideoEdits>) -> egui::ColorImage {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let (tw, th) = (w + 1, h + 1);
    if w == 0 || h == 0 || frame.rgba.len() < w * h * 4 {
        return egui::ColorImage::new([tw, th], vec![Color32::BLACK; tw * th]);
    }
    let flip = e.and_then(|e| e.flip_horizontal).unwrap_or(false);
    let b = e.and_then(|e| e.brightness).unwrap_or(0.0) as f32;
    let c = e.and_then(|e| e.contrast).unwrap_or(1.0) as f32;
    let s = e.and_then(|e| e.saturation).unwrap_or(1.0) as f32;
    let adjust = b != 0.0 || c != 1.0 || s != 1.0;
    let mut px = Vec::with_capacity(tw * th);
    for row in frame.rgba.chunks_exact(w * 4).take(h) {
        if !adjust && !flip {
            px.extend(row.chunks_exact(4).map(|p| Color32::from_rgb(p[0], p[1], p[2])));
        } else if !adjust {
            px.extend(row.chunks_exact(4).rev().map(|p| Color32::from_rgb(p[0], p[1], p[2])));
        } else {
            let map = |p: &[u8]| {
                let level = |v: u8| ((v as f32 / 255.0 * (1.0 + b)).clamp(0.0, 1.0) - 0.5).mul_add(c, 0.5).clamp(0.0, 1.0);
                let (r, g, bl) = (level(p[0]), level(p[1]), level(p[2]));
                let l = 0.213 * r + 0.715 * g + 0.072 * bl;
                let f = |v: f32| ((l + (v - l) * s).clamp(0.0, 1.0) * 255.0) as u8;
                Color32::from_rgb(f(r), f(g), f(bl))
            };
            if flip {
                px.extend(row.chunks_exact(4).rev().map(map));
            } else {
                px.extend(row.chunks_exact(4).map(map));
            }
        }
        px.push(*px.last().unwrap());
    }
    let last_row = (h - 1) * tw;
    px.extend_from_within(last_row..last_row + tw);
    egui::ColorImage::new([tw, th], px)
}

const SHADOW_REACH: f32 = 24.0;

fn covered(ctx: &egui::Context, picture: Rect) -> bool {
    let buttons = egui::Id::new(crate::ui::chrome::BUTTONS_ID);
    ctx.memory(|m| {
        m.top_modal_layer().is_some()
            || m.areas()
                .visible_layer_ids()
                .iter()
                .filter(|l| l.order > egui::Order::Background)
                .filter_map(|l| {
                    let reach = if l.id == buttons { 0.0 } else { SHADOW_REACH };
                    m.area_rect(l.id).map(|r| r.expand(reach))
                })
                .any(|r| r.intersects(picture))
    })
}

fn physical(r: Rect, ppp: f32) -> [f32; 4] {
    [r.min.x, r.min.y, r.width(), r.height()].map(|v| (v * ppp).round())
}

/// Average colour of a region of the frame (normalized coordinates).
fn average(frame: &Frame, x0: f32, y0: f32, x1: f32, y1: f32) -> Color32 {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let (ax, bx) = (((x0 * w as f32) as usize).min(w - 1), ((x1 * w as f32) as usize).clamp(1, w));
    let (ay, by) = (((y0 * h as f32) as usize).min(h - 1), ((y1 * h as f32) as usize).clamp(1, h));
    let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
    let step = ((bx - ax).max(by - ay) / 6).max(1);
    let mut y = ay;
    while y < by.max(ay + 1) {
        let mut x = ax;
        while x < bx.max(ax + 1) {
            let i = (y * w + x) * 4;
            if i + 2 < frame.rgba.len() {
                r += frame.rgba[i] as u32;
                g += frame.rgba[i + 1] as u32;
                b += frame.rgba[i + 2] as u32;
                n += 1;
            }
            x += step;
        }
        y += step;
    }
    let n = n.max(1);
    Color32::from_rgb((r / n) as u8, (g / n) as u8, (b / n) as u8)
}

pub fn draw_caption(p: &egui::Painter, c: &CaptionText, at: impl Fn(f32, f32) -> Pos2, ppp: f32) {
    let font = egui::FontId::new(c.em / ppp, strong());
    let ink = Color32::from_rgb(12, 13, 16);
    let top = c.center[1] - c.rows.len() as f32 * c.row / 2.0;
    for (i, row) in c.rows.iter().enumerate() {
        let text = |outline: bool| {
            let mut job = egui::text::LayoutJob::default();
            for (n, (word, lit)) in row.iter().enumerate() {
                let color = match (outline, lit) {
                    (true, _) => ink,
                    (false, true) => Color32::from_rgb(c.accent[0], c.accent[1], c.accent[2]),
                    (false, false) => Color32::WHITE,
                };
                let gap = if n == 0 { "" } else { " " };
                job.append(&format!("{gap}{word}"), 0.0, egui::TextFormat { font_id: font.clone(), color, ..Default::default() });
            }
            p.layout_job(job)
        };
        let face = text(false);
        let middle = at(c.center[0], top + (i as f32 + 0.5) * c.row);
        let origin = middle - face.size() / 2.0;
        if c.look == CaptionLook::Box {
            p.rect_filled(Rect::from_center_size(middle, vec2(face.size().x + c.em * 0.66 / ppp, c.row / ppp)), CornerRadius::ZERO, ink);
        } else {
            let edge = text(true);
            let reach = c.em * 0.08 / ppp;
            for step in 0..8 {
                let turn = step as f32 * std::f32::consts::FRAC_PI_4;
                p.galley(origin + vec2(turn.cos(), turn.sin()) * reach, edge.clone(), ink);
            }
        }
        p.galley(origin, face, Color32::WHITE);
    }
}

pub struct ShownPicture {
    pub texture: egui::TextureId,
    pub uv: Rect,
    pixels: [f32; 2],
}

fn shown_picture(tex: &egui::TextureHandle, [w, h]: [usize; 2]) -> ShownPicture {
    let uv = Rect::from_min_max(Pos2::ZERO, pos2(w as f32 / (w + 1) as f32, h as f32 / (h + 1) as f32));
    ShownPicture { texture: tex.id(), uv, pixels: [w as f32, h as f32] }
}

pub fn paint_picture(p: &egui::Painter, framed: &scene::Picture, picture: &ShownPicture, flip: bool, on_screen: &dyn Fn(Area) -> Rect) {
    let uv = picture.uv;
    if let Some(b) = &framed.backdrop {
        p.image(picture.texture, on_screen(b.to), uv, Color32::from_gray(90));
    }
    for l in &framed.layers {
        let to = on_screen(l.to);
        let p = p.with_clip_rect(on_screen(l.clip).intersect(p.clip_rect()));
        if l.crop == [0.0, 0.0, 1.0, 1.0] && picture.pixels == [l.to[2], l.to[3]] {
            // 1:1. The trailing empty triangle lets the renderer treat the
            // quad as a rectangle (it looks for a following triangle).
            let mut mesh = egui::Mesh::with_texture(picture.texture);
            mesh.add_rect_with_uv(to, uv, Color32::WHITE);
            let v = mesh.vertices.len() as u32;
            mesh.colored_vertex(to.min, Color32::TRANSPARENT);
            mesh.add_triangle(v, v, v);
            p.add(egui::Shape::mesh(mesh));
        } else {
            let [x, y, w, h] = l.crop;
            let x = if flip { 1.0 - x - w } else { x };
            let part = Rect::from_min_size(pos2(x * uv.max.x, y * uv.max.y), vec2(w * uv.max.x, h * uv.max.y));
            p.image(picture.texture, to, part, Color32::WHITE);
        }
    }
}

impl Editor {
    pub fn preview_picture(&self) -> Option<ShownPicture> {
        self.preview.tex.as_ref().map(|t| shown_picture(t, self.preview.picture))
    }

    pub fn preview_ui(&mut self, ui: &mut Ui, area: Rect) {
        let p = ui.painter_at(area);
        p.rect_filled(area, CornerRadius::same(R_OVERLAY), Color32::from_rgb(7, 9, 12));
        let project = &self.state.project;
        let seg_i = self.playback.segment.min(project.segments.len().saturating_sub(1));
        let Some(seg) = project.segments.get(seg_i) else { return };
        let edits = seg.edits().cloned();
        let edits = edits.as_ref();
        let Some(info) = self.infos.get(&seg.clip_id).cloned() else {
            let msg = self.playback.error.clone().unwrap_or_else(|| "This clip is missing from the clips folder.".into());
            p.text(area.center(), Align2::CENTER_CENTER, msg, font(13.0), TEXT_DESCRIPTION);
            return;
        };
        let (cw, ch) = canvas_dimensions(info.width.max(2), info.height.max(2), project.canvas_size);
        let (cw, ch) = (cw as f32, ch as f32);
        let scale = ((area.width() - 24.0) / cw).min((area.height() - 24.0) / ch);
        let canvas = Rect::from_center_size(area.center(), vec2(cw * scale, ch * scale));
        p.rect_filled(canvas, CornerRadius::ZERO, Color32::BLACK);

        let flip = edits.and_then(|e| e.flip_horizontal).unwrap_or(false);
        let src_ms = self.playback.source_ms;
        let ppp = ui.ctx().pixels_per_point();
        let place = physical(canvas, ppp);
        let size = (place[2].max(2.0) as u32, place[3].max(2.0) as u32);
        let framed = scene::picture(project.canvas_size, edits, (info.width, info.height), size, src_ms);
        let want = frames::clamp(framed.decode.0, framed.decode.1);
        self.playback.request_size(&seg.clip_id, want.0, want.1);

        let on_screen = |a: Area| Rect::from_min_size(pos2(place[0] + a[0], place[1] + a[1]) / ppp, vec2(a[2], a[3]) / ppp);
        let overlays = scene::overlays(edits, (cw as f64, ch as f64));
        let main = framed.layers[0].to;
        let composed = scene::needed(project).then_some(self.selected_overlay.as_deref());
        let clear = self.playback.error.is_none() && !covered(ui.ctx(), canvas);
        let fast_status = (composed.is_none() && edits.and_then(|e| e.framing.as_ref()).is_some_and(|f| f.keyframes.len() > 1)) || self.zoom > 1.5;
        if self.playback.present(clear, fast_status, place, [place[0] + main[0], place[1] + main[1], main[2], main[3]], composed) {
            return;
        }

        // Upload the frame when it or the picture adjustments changed.
        let frame = self.playback.frame();
        if let Some(frame) = &frame {
            let key = adjust_key(edits);
            let seq = self.playback.frame_seq();
            if self.preview.shown != Some((seq, key)) {
                let img = texture_image(frame, edits);
                match &mut self.preview.tex {
                    Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                    None => self.preview.tex = Some(ui.ctx().load_texture("editor-preview", img, egui::TextureOptions::LINEAR)),
                }
                self.preview.shown = Some((seq, key));
                self.preview.picture = [frame.width as usize, frame.height as usize];
            }
        }
        let Some(tex) = &self.preview.tex else {
            p.text(canvas.center(), Align2::CENTER_CENTER, "Loading\u{2026}", font(13.0), TEXT_MUTED);
            return;
        };
        let picture = shown_picture(tex, self.preview.picture);
        let pc = ui.painter_at(canvas);
        paint_picture(&pc, &framed, &picture, flip, &on_screen);
        let img = on_screen(main);

        for o in overlays.iter().filter(|o| src_ms >= o.start_ms as f64 && src_ms < o.end_ms as f64) {
            let r = Rect::from_min_size(
                canvas.min + vec2(o.x as f32 * canvas.width(), o.y as f32 * canvas.height()),
                vec2(o.width as f32 * canvas.width(), o.height as f32 * canvas.height()),
            );
            match o.kind {
                OverlayKind::Text => {
                    let size = overlay_text_size(o, canvas.width() as f64, canvas.height() as f64) as f32;
                    let galley = pc.layout_no_wrap(o.content.clone().unwrap_or_default(), egui::FontId::new(size, strong()), Color32::WHITE);
                    let at = pos2(r.center().x - galley.size().x / 2.0, r.min.y);
                    let bx = Rect::from_min_size(at, galley.size()).expand(canvas.height() / 180.0);
                    pc.rect_filled(bx, CornerRadius::ZERO, Color32::from_black_alpha(140));
                    pc.galley(at, galley, Color32::WHITE);
                }
                OverlayKind::Blur | OverlayKind::Pixelate => {
                    // Cells averaged from the real frame: coarse for pixelate,
                    // fine and soft for blur.
                    let Some(f) = &frame else { continue };
                    let cells = if o.kind == OverlayKind::Pixelate { 10.0 } else { 18.0 };
                    let cell = (r.width().max(r.height()) / cells).max(3.0);
                    let (nx, ny) = ((r.width() / cell).ceil() as usize, (r.height() / cell).ceil() as usize);
                    for yi in 0..ny {
                        for xi in 0..nx {
                            let c = Rect::from_min_size(r.min + vec2(xi as f32 * cell, yi as f32 * cell), vec2(cell, cell)).intersect(r);
                            // Screen -> source-normalized coordinates through the framing.
                            let to_src = |q: Pos2| {
                                let x = ((q.x - img.min.x) / img.width()).clamp(0.0, 1.0);
                                let y = ((q.y - img.min.y) / img.height()).clamp(0.0, 1.0);
                                (if flip { 1.0 - x } else { x }, y)
                            };
                            let (x0, y0) = to_src(c.min);
                            let (x1, y1) = to_src(c.max);
                            pc.rect_filled(c, CornerRadius::ZERO, average(f, x0.min(x1), y0, x0.max(x1), y1));
                        }
                    }
                }
            }
            if self.selected_overlay.as_deref() == Some(o.id.as_str()) {
                pc.rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.5, ACCENT_HOVER), StrokeKind::Outside);
            }
        }
        for c in scene::captions(edits, size, src_ms) {
            draw_caption(&pc, &c, |x, y| pos2(place[0] + x, place[1] + y) / ppp, ppp);
        }
        if self.playback.frozen {
            p.text(canvas.right_top() + vec2(-10.0, 10.0), Align2::RIGHT_TOP, "Freeze frame", font(11.5), TEXT_SECONDARY);
        }
        if let Some(e) = &self.playback.error {
            let galley = p.layout(e.clone(), font(12.5), TEXT, (canvas.width() - 48.0).max(80.0));
            let bx = Rect::from_center_size(canvas.center(), galley.size() + vec2(24.0, 16.0));
            p.rect_filled(bx, CornerRadius::same(R_OVERLAY), Color32::from_black_alpha(200));
            p.galley(bx.center() - galley.size() / 2.0, galley, TEXT);
        }
    }
}
