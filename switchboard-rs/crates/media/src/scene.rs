use std::cell::RefCell;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use windows::core::{BOOL, IUnknown, Interface, Ref, Result as WinResult, implement, w};
use windows_numerics::{Matrix3x2, Vector2};

use crate::video::{Gpu, Scaler, even_up};

pub type Area = [f32; 4];

#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub crop: Area,
    pub to: Area,
    pub clip: Area,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub flip: bool,
}

impl Default for Look {
    fn default() -> Self {
        Look { brightness: 0.0, contrast: 1.0, saturation: 1.0, flip: false }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Backdrop {
    pub to: Area,
    pub sigma: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptionLook {
    Outline,
    Box,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CaptionText {
    pub rows: Vec<Vec<(String, bool)>>,
    pub em: f32,
    pub row: f32,
    pub center: [f32; 2],
    pub look: CaptionLook,
    pub accent: [u8; 3],
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Text { text: String, size: f32, center_x: f32, top: f32, pad: f32 },
    Blur { area: Area, sigma: f32 },
    Pixelate { area: Area, cells: (u32, u32) },
    Caption(CaptionText),
    Outline { area: Area, color: [u8; 3] },
    Badge { text: String, size: f32, right: f32, top: f32 },
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Scene {
    pub look: Look,
    pub backdrop: Option<Backdrop>,
    pub layers: Vec<Layer>,
    pub items: Vec<Item>,
}

pub struct Painter {
    pub size: (u32, u32),
    pub scene: Box<dyn Fn(f64) -> Scene + Send + Sync>,
}

struct Picture {
    size: (u32, u32),
    scaler: Scaler,
    bitmap: ID2D1Bitmap1,
}

pub struct Composer {
    factory: ID2D1Factory1,
    dc: ID2D1DeviceContext,
    write: IDWriteFactory,
    lock: ID3D11Multithread,
    picture: Option<Picture>,
    target: Option<ID2D1Bitmap1>,
    patches: Vec<((u32, u32), ID2D1Bitmap1)>,
    round_joins: ID2D1StrokeStyle1,
}

const PATCHES: usize = 8;

fn rect([x, y, w, h]: Area) -> D2D_RECT_F {
    D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h }
}

fn color([r, g, b]: [u8; 3], a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a }
}

fn properties(options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        ..Default::default()
    }
}

fn floats(values: &[f32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

fn channel_matrix(rows: [[f32; 3]; 3], offset: f32) -> [f32; 20] {
    let mut m = [0.0; 20];
    for (from, row) in rows.iter().enumerate() {
        m[from * 4..from * 4 + 3].copy_from_slice(row);
    }
    m[15] = 1.0;
    m[16..19].fill(offset);
    m
}

fn scale_matrix(k: f32) -> [[f32; 3]; 3] {
    [[k, 0.0, 0.0], [0.0, k, 0.0], [0.0, 0.0, k]]
}

impl Composer {
    pub fn new(gpu: &Gpu) -> Result<Composer> {
        unsafe {
            let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None).context("Direct2D")?;
            let dxgi: IDXGIDevice = gpu.device.cast()?;
            let device = factory.CreateDevice(&dxgi).context("Direct2D device")?;
            let dc = device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).context("DirectWrite")?;
            let round_joins = factory.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES1 { lineJoin: D2D1_LINE_JOIN_ROUND, miterLimit: 2.0, ..Default::default() },
                None,
            )?;
            Ok(Composer { factory, dc, write, lock: gpu.device.cast()?, picture: None, target: None, patches: Vec::new(), round_joins })
        }
    }

    pub fn forget_target(&mut self) {
        self.target = None;
        unsafe { self.dc.SetTarget(None) };
    }

    fn picture(
        &mut self,
        gpu: &Gpu,
        size: (u32, u32),
        (tex, slice, src, space): (&ID3D11Texture2D, u32, RECT, DXGI_COLOR_SPACE_TYPE),
    ) -> Result<ID2D1Bitmap1> {
        if self.picture.as_ref().is_none_or(|p| p.size != size) {
            self.picture = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: even_up(size.0),
                Height: even_up(size.1),
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let mut texture = None;
            unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut texture)) }.context("preview picture")?;
            let texture = texture.ok_or_else(|| anyhow!("no preview picture"))?;
            let surface: IDXGISurface = texture.cast()?;
            let bitmap = unsafe { self.dc.CreateBitmapFromDxgiSurface(&surface, Some(&properties(D2D1_BITMAP_OPTIONS_NONE))) }?;
            self.picture = Some(Picture { size, scaler: Scaler::new(gpu, texture, size.0, size.1)?, bitmap });
        }
        let p = self.picture.as_mut().ok_or_else(|| anyhow!("no preview picture"))?;
        p.scaler.blt(tex, slice, src, space)?;
        Ok(p.bitmap.clone())
    }

    pub fn draw(
        &mut self,
        gpu: &Gpu,
        back: &ID3D11Texture2D,
        decoded: (u32, u32),
        frame: (&ID3D11Texture2D, u32, RECT, DXGI_COLOR_SPACE_TYPE),
        scene: &Scene,
    ) -> Result<()> {
        let picture = self.picture(gpu, decoded, frame)?;
        if self.target.is_none() {
            let surface: IDXGISurface = back.cast()?;
            let options = D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW;
            self.target = Some(unsafe { self.dc.CreateBitmapFromDxgiSurface(&surface, Some(&properties(options))) }?);
        }
        unsafe { self.lock.Enter() };
        let result = self.paint(&picture, decoded, scene);
        unsafe { self.lock.Leave() };
        result
    }

    fn paint(&mut self, picture: &ID2D1Bitmap1, (w, h): (u32, u32), scene: &Scene) -> Result<()> {
        unsafe {
            self.dc.SetTarget(self.target.as_ref().ok_or_else(|| anyhow!("no preview target"))?);
            self.dc.BeginDraw();
            self.dc.SetTransform(&Matrix3x2::identity());
            self.dc.Clear(Some(&color([0, 0, 0], 1.0)));
        }
        let drawn = self.paint_items(picture, (w as f32, h as f32), scene);
        let ended = unsafe { self.dc.EndDraw(None, None) }.context("draw the preview");
        unsafe { self.dc.SetTarget(None) };
        drawn.and(ended)
    }

    fn paint_items(&mut self, picture: &ID2D1Bitmap1, size: (f32, f32), scene: &Scene) -> Result<()> {
        let looked = self.looked(picture, &scene.look)?;
        if let Some(b) = &scene.backdrop {
            let sigma = b.sigma * size.0 / b.to[2].max(1.0);
            let blurred = self.blurred(&looked, sigma)?;
            self.place(&blurred, size, &Layer { crop: [0.0, 0.0, 1.0, 1.0], to: b.to, clip: b.to }, scene.look.flip);
        }
        for layer in &scene.layers {
            self.place(&looked, size, layer, scene.look.flip);
        }
        for item in &scene.items {
            self.item(item)?;
        }
        Ok(())
    }

    fn place(&self, image: &ID2D1Image, (w, h): (f32, f32), layer: &Layer, flip: bool) {
        let [cx, cy, cw, ch] = layer.crop;
        let crop = [if flip { 1.0 - cx - cw } else { cx } * w, cy * h, cw * w, ch * h];
        let [x, y, tw, th] = layer.to;
        let (sx, sy) = (tw / crop[2].max(1.0), th / crop[3].max(1.0));
        let exact = (sx - 1.0).abs() < 0.0005 && (sy - 1.0).abs() < 0.0005;
        let mode = if exact { D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR } else { D2D1_INTERPOLATION_MODE_LINEAR };
        let transform = if flip {
            Matrix3x2 { M11: -sx, M12: 0.0, M21: 0.0, M22: sy, M31: x + tw, M32: y }
        } else {
            Matrix3x2 { M11: sx, M12: 0.0, M21: 0.0, M22: sy, M31: x, M32: y }
        };
        unsafe {
            self.dc.PushAxisAlignedClip(&rect(layer.clip), D2D1_ANTIALIAS_MODE_ALIASED);
            self.dc.SetTransform(&transform);
            self.dc.DrawImage(image, None, Some(&rect(crop)), mode, D2D1_COMPOSITE_MODE_SOURCE_OVER);
            self.dc.SetTransform(&Matrix3x2::identity());
            self.dc.PopAxisAlignedClip();
        }
    }

    fn looked(&self, picture: &ID2D1Bitmap1, look: &Look) -> Result<ID2D1Image> {
        let mut image: ID2D1Image = picture.cast()?;
        let mut steps = Vec::new();
        if look.brightness != 0.0 {
            steps.push(channel_matrix(scale_matrix(1.0 + look.brightness), 0.0));
        }
        if look.contrast != 1.0 {
            steps.push(channel_matrix(scale_matrix(look.contrast), 0.5 - 0.5 * look.contrast));
        }
        if look.saturation != 1.0 {
            let s = look.saturation;
            let (r, g, b) = (0.213 * (1.0 - s), 0.715 * (1.0 - s), 0.072 * (1.0 - s));
            steps.push(channel_matrix([[r + s, r, r], [g, g + s, g], [b, b, b + s]], 0.0));
        }
        for matrix in steps {
            unsafe {
                let effect = self.dc.CreateEffect(&CLSID_D2D1ColorMatrix)?;
                effect.SetInput(0, &image, true);
                effect.SetValue(D2D1_COLORMATRIX_PROP_COLOR_MATRIX.0 as u32, D2D1_PROPERTY_TYPE_MATRIX_5X4, &floats(&matrix))?;
                effect.SetValue(D2D1_COLORMATRIX_PROP_CLAMP_OUTPUT.0 as u32, D2D1_PROPERTY_TYPE_BOOL, &1i32.to_ne_bytes())?;
                image = effect.GetOutput()?;
            }
        }
        Ok(image)
    }

    fn blurred(&self, image: &ID2D1Image, sigma: f32) -> Result<ID2D1Image> {
        unsafe {
            let effect = self.dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
            effect.SetInput(0, image, true);
            effect.SetValue(D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32, D2D1_PROPERTY_TYPE_FLOAT, &sigma.clamp(0.1, 250.0).to_ne_bytes())?;
            effect.SetValue(
                D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION.0 as u32,
                D2D1_PROPERTY_TYPE_ENUM,
                &(D2D1_GAUSSIANBLUR_OPTIMIZATION_SPEED.0 as u32).to_ne_bytes(),
            )?;
            effect.SetValue(D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32, D2D1_PROPERTY_TYPE_ENUM, &(D2D1_BORDER_MODE_HARD.0 as u32).to_ne_bytes())?;
            Ok(effect.GetOutput()?)
        }
    }

    fn patch(&mut self, size: (u32, u32)) -> Result<ID2D1Bitmap1> {
        if let Some(i) = self.patches.iter().position(|p| p.0 == size) {
            let found = self.patches.remove(i);
            let bitmap = found.1.clone();
            self.patches.push(found);
            return Ok(bitmap);
        }
        let bitmap = unsafe {
            self.dc.CreateBitmap(D2D_SIZE_U { width: size.0, height: size.1 }, None, 0, &properties(D2D1_BITMAP_OPTIONS_TARGET))
        }?;
        if self.patches.len() >= PATCHES {
            self.patches.remove(0);
        }
        self.patches.push((size, bitmap.clone()));
        Ok(bitmap)
    }

    fn grab(&mut self, area: Area) -> Result<Option<(ID2D1Bitmap1, Area)>> {
        let Some(target) = &self.target else { return Ok(None) };
        let full = unsafe { target.GetPixelSize() };
        let left = (area[0].round().max(0.0) as u32).min(full.width);
        let top = (area[1].round().max(0.0) as u32).min(full.height);
        let right = ((area[0] + area[2]).round().max(0.0) as u32).min(full.width);
        let bottom = ((area[1] + area[3]).round().max(0.0) as u32).min(full.height);
        if right <= left + 1 || bottom <= top + 1 {
            return Ok(None);
        }
        let patch = self.patch((right - left, bottom - top))?;
        let from = D2D_RECT_U { left, top, right, bottom };
        unsafe { patch.CopyFromRenderTarget(Some(&D2D_POINT_2U { x: 0, y: 0 }), &self.dc, Some(&from)) }?;
        Ok(Some((patch, [left as f32, top as f32, (right - left) as f32, (bottom - top) as f32])))
    }

    fn item(&mut self, item: &Item) -> Result<()> {
        match item {
            Item::Blur { area, sigma } => {
                let Some((patch, at)) = self.grab(*area)? else { return Ok(()) };
                let blurred = self.blurred(&patch.cast()?, *sigma)?;
                self.place(&blurred, (at[2], at[3]), &Layer { crop: [0.0, 0.0, 1.0, 1.0], to: at, clip: at }, false);
                Ok(())
            }
            Item::Pixelate { area, cells } => {
                let Some((patch, at)) = self.grab(*area)? else { return Ok(()) };
                let small = self.patch(*cells)?;
                let Some(target) = &self.target else { return Ok(()) };
                let whole = [0.0, 0.0, cells.0 as f32, cells.1 as f32];
                unsafe {
                    self.dc.SetTarget(&small);
                    self.dc.DrawBitmap(&patch, Some(&rect(whole)), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
                    self.dc.SetTarget(target);
                    self.dc.DrawBitmap(&small, Some(&rect(at)), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);
                }
                Ok(())
            }
            Item::Text { text, size, center_x, top, pad } => {
                let (layout, m) = self.text(text, w!("Arial"), DWRITE_FONT_WEIGHT_BOLD, *size)?;
                let left = center_x - m.widthIncludingTrailingWhitespace / 2.0;
                let area = [left - pad, top - pad, m.widthIncludingTrailingWhitespace + pad * 2.0, m.height + pad * 2.0];
                unsafe {
                    self.dc.FillRectangle(&rect(area), &self.dc.CreateSolidColorBrush(&color([0, 0, 0], 0.55), None)?);
                    let white = self.dc.CreateSolidColorBrush(&color([255, 255, 255], 1.0), None)?;
                    let base: &ID2D1RenderTarget = &self.dc;
                    base.DrawTextLayout(Vector2 { X: left, Y: *top }, &layout, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
                }
                Ok(())
            }
            Item::Badge { text, size, right, top } => {
                let (layout, m) = self.text(text, w!("Segoe UI"), DWRITE_FONT_WEIGHT_SEMI_BOLD, *size)?;
                unsafe {
                    let base: &ID2D1RenderTarget = &self.dc;
                    let shade = self.dc.CreateSolidColorBrush(&color([0, 0, 0], 0.7), None)?;
                    let white = self.dc.CreateSolidColorBrush(&color([225, 230, 236], 1.0), None)?;
                    let left = right - m.width;
                    base.DrawTextLayout(Vector2 { X: left + 1.0, Y: top + 1.0 }, &layout, &shade, D2D1_DRAW_TEXT_OPTIONS_NONE);
                    base.DrawTextLayout(Vector2 { X: left, Y: *top }, &layout, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
                }
                Ok(())
            }
            Item::Outline { area, color: c } => {
                unsafe {
                    let brush = self.dc.CreateSolidColorBrush(&color(*c, 1.0), None)?;
                    self.dc.DrawRectangle(&rect(*area), &brush, 2.0, None);
                }
                Ok(())
            }
            Item::Caption(c) => self.caption(c),
        }
    }

    fn text(&self, text: &str, family: windows::core::PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32) -> Result<(IDWriteTextLayout, DWRITE_TEXT_METRICS)> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            let format =
                self.write.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size.max(1.0), w!(""))?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let layout = self.write.CreateTextLayout(&wide, &format, 16_384.0, 16_384.0)?;
            let mut m = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut m)?;
            Ok((layout, m))
        }
    }

    fn caption(&self, c: &CaptionText) -> Result<()> {
        let top = c.center[1] - c.rows.len() as f32 * c.row / 2.0;
        let stroke = c.em * 0.17;
        unsafe {
            let ink = self.dc.CreateSolidColorBrush(&color([12, 13, 16], 1.0), None)?;
            let white = self.dc.CreateSolidColorBrush(&color([255, 255, 255], 1.0), None)?;
            let accent = self.dc.CreateSolidColorBrush(&color(c.accent, 1.0), None)?;
            for (i, row) in c.rows.iter().enumerate() {
                let text = row.iter().map(|w| w.0.as_str()).collect::<Vec<_>>().join(" ");
                let (layout, m) = self.text(&text, w!("Segoe UI"), DWRITE_FONT_WEIGHT_BLACK, c.em)?;
                let left = c.center[0] - m.width / 2.0;
                let y = top + i as f32 * c.row + (c.row - m.height) / 2.0;
                let mut at = 0;
                for (word, lit) in row {
                    let length = word.encode_utf16().count() as u32;
                    if *lit {
                        layout.SetDrawingEffect(&accent, DWRITE_TEXT_RANGE { startPosition: at, length })?;
                    }
                    at += length + 1;
                }
                if c.look == CaptionLook::Box {
                    let pad = c.em * 0.33;
                    let area = [left - pad, top + i as f32 * c.row, m.width + pad * 2.0, c.row];
                    self.dc.FillRectangle(&rect(area), &ink);
                }
                let glyphs = std::rc::Rc::new(RefCell::new(Vec::new()));
                let outliner: IDWriteTextRenderer = Outliner { factory: self.factory.clone(), glyphs: glyphs.clone() }.into();
                layout.Draw(None, &outliner, left, y)?;
                let glyphs = glyphs.borrow();
                if c.look == CaptionLook::Outline {
                    for g in glyphs.iter() {
                        self.dc.SetTransform(&Matrix3x2::translation(g.x, g.y));
                        self.dc.DrawGeometry(&g.shape, &ink, stroke, &self.round_joins);
                    }
                }
                for g in glyphs.iter() {
                    self.dc.SetTransform(&Matrix3x2::translation(g.x, g.y));
                    match &g.brush {
                        Some(b) => self.dc.FillGeometry(&g.shape, b, None),
                        None => self.dc.FillGeometry(&g.shape, &white, None),
                    }
                }
                self.dc.SetTransform(&Matrix3x2::identity());
            }
        }
        Ok(())
    }
}

struct Glyphs {
    shape: ID2D1PathGeometry1,
    x: f32,
    y: f32,
    brush: Option<ID2D1Brush>,
}

#[implement(IDWriteTextRenderer)]
struct Outliner {
    factory: ID2D1Factory1,
    glyphs: std::rc::Rc<RefCell<Vec<Glyphs>>>,
}

impl IDWritePixelSnapping_Impl for Outliner_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const core::ffi::c_void) -> WinResult<BOOL> {
        Ok(true.into())
    }

    fn GetCurrentTransform(&self, _: *const core::ffi::c_void, transform: *mut DWRITE_MATRIX) -> WinResult<()> {
        unsafe { *transform = DWRITE_MATRIX { m11: 1.0, m22: 1.0, ..Default::default() } };
        Ok(())
    }

    fn GetPixelsPerDip(&self, _: *const core::ffi::c_void) -> WinResult<f32> {
        Ok(1.0)
    }
}

impl IDWriteTextRenderer_Impl for Outliner_Impl {
    fn DrawGlyphRun(
        &self,
        _: *const core::ffi::c_void,
        x: f32,
        y: f32,
        _: DWRITE_MEASURING_MODE,
        run: *const DWRITE_GLYPH_RUN,
        _: *const DWRITE_GLYPH_RUN_DESCRIPTION,
        effect: Ref<IUnknown>,
    ) -> WinResult<()> {
        unsafe {
            let run = &*run;
            let Some(face) = run.fontFace.as_ref() else { return Ok(()) };
            let shape = self.factory.CreatePathGeometry()?;
            let sink = shape.Open()?;
            let simple: ID2D1SimplifiedGeometrySink = sink.cast()?;
            face.GetGlyphRunOutline(
                run.fontEmSize,
                run.glyphIndices,
                (!run.glyphAdvances.is_null()).then_some(run.glyphAdvances),
                (!run.glyphOffsets.is_null()).then_some(run.glyphOffsets),
                run.glyphCount,
                run.isSideways.as_bool(),
                run.bidiLevel % 2 == 1,
                &simple,
            )?;
            sink.Close()?;
            let brush = effect.as_ref().and_then(|e| e.cast::<ID2D1Brush>().ok());
            self.glyphs.borrow_mut().push(Glyphs { shape, x, y, brush });
        }
        Ok(())
    }

    fn DrawUnderline(&self, _: *const core::ffi::c_void, _: f32, _: f32, _: *const DWRITE_UNDERLINE, _: Ref<IUnknown>) -> WinResult<()> {
        Ok(())
    }

    fn DrawStrikethrough(&self, _: *const core::ffi::c_void, _: f32, _: f32, _: *const DWRITE_STRIKETHROUGH, _: Ref<IUnknown>) -> WinResult<()> {
        Ok(())
    }

    fn DrawInlineObject(
        &self,
        _: *const core::ffi::c_void,
        _: f32,
        _: f32,
        _: Ref<IDWriteInlineObject>,
        _: BOOL,
        _: BOOL,
        _: Ref<IUnknown>,
    ) -> WinResult<()> {
        Ok(())
    }
}
