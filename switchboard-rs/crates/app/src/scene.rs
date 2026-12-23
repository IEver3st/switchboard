use std::sync::Arc;

use switchboard_media::Painter;
use switchboard_media::scene::{Area, Backdrop, CaptionLook, CaptionText, Item, Layer, Look, Scene};
use switchboard_project::{
    Canvas, CaptionStyle, FramingBackground, FramingMode, Overlay, OverlayKind, Project, Speaker, VideoEdits, canvas_dimensions, caption_rows,
    framing_at, framing_geometry, overlay_text_size, title_overlay,
};

pub const YOU: [u8; 3] = [255, 221, 64];
pub const FRIENDS: [u8; 3] = [94, 214, 255];
const SELECTION: [u8; 3] = [96, 165, 250];
const TEXT_BOX_PAD: f32 = 6.0 / 1080.0;

pub fn needed(project: &Project) -> bool {
    project.segments.iter().filter_map(|s| s.edits()).any(|e| {
        look(Some(e)) != Look::default()
            || e.text.as_ref().is_some_and(|t| !t.content.is_empty())
            || !e.overlays.is_empty()
            || !e.freezes.is_empty()
            || e.captions.as_ref().is_some_and(|c| !c.lines.is_empty())
            || e.framing.as_ref().is_some_and(|f| f.facecam.is_some() || f.background == FramingBackground::Blur || f.keyframes.len() > 1)
    })
}

pub fn look(edits: Option<&VideoEdits>) -> Look {
    let Some(e) = edits else { return Look::default() };
    Look {
        brightness: e.brightness.unwrap_or(0.0) as f32,
        contrast: e.contrast.unwrap_or(1.0) as f32,
        saturation: e.saturation.unwrap_or(1.0) as f32,
        flip: e.flip_horizontal.unwrap_or(false),
    }
}

pub struct Picture {
    pub layers: Vec<Layer>,
    pub backdrop: Option<Backdrop>,
    pub decode: (u32, u32),
}

pub fn overlays(edits: Option<&VideoEdits>, (w, h): (f64, f64)) -> Vec<Overlay> {
    let Some(e) = edits else { return Vec::new() };
    let title = e.text.as_ref().filter(|t| !t.content.is_empty()).map(|t| title_overlay(t, w, h));
    title.into_iter().chain(e.overlays.iter().cloned()).collect()
}

fn area(x: f64, y: f64, w: f64, h: f64) -> Area {
    [x as f32, y as f32, w as f32, h as f32]
}

fn whole([x, y, w, h]: Area) -> Area {
    [x.round(), y.round(), w.round().max(1.0), h.round().max(1.0)]
}

pub fn picture(canvas: Canvas, edits: Option<&VideoEdits>, source: (u32, u32), (w, h): (u32, u32), at_ms: f64) -> Picture {
    let framing = edits.and_then(|e| e.framing.as_ref());
    let facecam = framing.and_then(|f| f.facecam);
    let (sw, sh) = (source.0.max(2) as f64, source.1.max(2) as f64);
    let (w, h) = (w.max(2) as f64, h.max(2) as f64);
    let split = facecam.map_or(0.0, |f| (h * f.share).round());
    let room = h - split;
    let mode = if facecam.is_some() {
        FramingMode::Fill
    } else {
        framing.map(|f| f.mode).unwrap_or(if canvas == Canvas::Original { FramingMode::Fit } else { FramingMode::Fill })
    };
    let still = framing.is_none_or(|f| f.keyframes.len() <= 1);
    let key = framing_at(at_ms, edits);
    let g = framing_geometry(sw, sh, w, room, &key, mode);
    let clip = area(0.0, split, w, room);
    let mut to = area(g.x, split + g.y, g.width, g.height);
    if still {
        to = whole(to);
    }
    let mut layers = vec![Layer { crop: [0.0, 0.0, 1.0, 1.0], to, clip }];
    let mut decode = if still {
        (to[2] as u32, to[3] as u32)
    } else {
        let zoom = framing.iter().flat_map(|f| &f.keyframes).map(|k| k.zoom).fold(1.0, f64::max) / key.zoom.max(0.01);
        switchboard_media::fit(source.0, source.1, (g.width * zoom).ceil() as u32, (g.height * zoom).ceil() as u32)
    };
    if let Some(f) = facecam {
        let (x, y, cw, ch) = f.crop((sw, sh), (w, h));
        layers.push(Layer { crop: area(x / sw, y / sh, cw / sw, ch / sh), to: area(0.0, 0.0, w, split), clip: area(0.0, 0.0, w, split) });
        let scale = (w / cw).max(decode.0 as f64 / sw);
        decode = switchboard_media::fit(source.0, source.1, (sw * scale).ceil() as u32, (sh * scale).ceil() as u32);
    }
    let backdrop = framing.filter(|f| facecam.is_none() && mode == FramingMode::Fit && f.background == FramingBackground::Blur).map(|_| {
        let (pw, ph) = (w * g.zoom, h * g.zoom);
        let (px, py) = (-g.crop_x * g.zoom, -g.crop_y * g.zoom);
        let cover = (pw / sw).max(ph / sh);
        let padded_height = sh.max(sw * h / w);
        let sigma = (padded_height * 0.02).clamp(3.0, 64.0) * ph / padded_height;
        Backdrop { to: area(px + (pw - sw * cover) / 2.0, py + (ph - sh * cover) / 2.0, sw * cover, sh * cover), sigma: sigma as f32 }
    });
    Picture { layers, backdrop, decode }
}

pub fn captions(edits: Option<&VideoEdits>, (w, h): (u32, u32), at_ms: f64) -> Vec<CaptionText> {
    let Some(c) = edits.and_then(|e| e.captions.as_ref()) else { return Vec::new() };
    c.active(at_ms)
        .map(|line| {
            let at = c.layout(line, w as f64, h as f64);
            let words: Vec<String> = line.words.iter().map(|w| c.cased(&w.text)).collect();
            let spoken = line.spoken_word(at_ms);
            let rows = caption_rows(&words, at.max_width / at.em)
                .into_iter()
                .map(|r| r.map(|i| (words[i].clone(), c.style == CaptionStyle::Highlight && i == spoken)).collect())
                .collect();
            CaptionText {
                rows,
                em: at.em as f32,
                row: at.row as f32,
                center: [at.center_x as f32, at.center_y as f32],
                look: if c.style == CaptionStyle::Box { CaptionLook::Box } else { CaptionLook::Outline },
                accent: if line.speaker == Some(Speaker::Friends) { FRIENDS } else { YOU },
            }
        })
        .collect()
}

pub fn painter(project: Arc<Project>, segment: usize, source: (u32, u32), size: (u32, u32), selected: Option<String>, frozen: bool) -> Painter {
    let scene = move |pts: f64| {
        let mut i = segment;
        while project.segments.get(i).is_some_and(|s| pts >= s.trim_end_ms as f64) && crate::media_host::continues_into_next(&project, i) {
            i += 1;
        }
        let edits = project.segments.get(i).and_then(|s| s.edits());
        let framed = picture(project.canvas_size, edits, source, size, pts);
        let (w, h) = (size.0 as f64, size.1 as f64);
        let (cw, ch) = canvas_dimensions(source.0.max(2), source.1.max(2), project.canvas_size);
        let mut items = Vec::new();
        for o in overlays(edits, (cw as f64, ch as f64)).iter().filter(|o| pts >= o.start_ms as f64 && pts < o.end_ms as f64) {
            let at = area(o.x * w, o.y * h, o.width * w, o.height * h);
            match o.kind {
                OverlayKind::Text => items.push(Item::Text {
                    text: o.content.clone().unwrap_or_default(),
                    size: overlay_text_size(o, w, h) as f32,
                    center_x: ((o.x + o.width / 2.0) * w) as f32,
                    top: at[1],
                    pad: TEXT_BOX_PAD * h as f32,
                }),
                OverlayKind::Blur => items.push(Item::Blur { area: at, sigma: (h * (ch as f64 * 0.02).max(3.0) / ch as f64) as f32 }),
                OverlayKind::Pixelate => {
                    let cell = (h * (ch as f64 / 60.0).max(6.0) / ch as f64) as f32;
                    let cells = |v: f32| (v / cell).round().max(2.0) as u32;
                    items.push(Item::Pixelate { area: at, cells: (cells(at[2]), cells(at[3])) });
                }
            }
            if selected.as_deref() == Some(o.id.as_str()) {
                items.push(Item::Outline { area: at, color: SELECTION });
            }
        }
        items.extend(captions(edits, size, pts).into_iter().map(Item::Caption));
        if frozen {
            let unit = (h as f32 / 60.0).clamp(11.0, 22.0);
            items.push(Item::Badge { text: "Freeze frame".into(), size: unit, right: w as f32 - unit, top: unit });
        }
        Scene { look: look(edits), backdrop: framed.backdrop, layers: framed.layers, items }
    };
    Painter { size, scene: Box::new(scene) }
}
