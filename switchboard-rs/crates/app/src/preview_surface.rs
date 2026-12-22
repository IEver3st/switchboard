
use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::DirectComposition::{
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR, DCompositionCreateDevice2, DCompositionCreateSurfaceHandle, IDCompositionDesktopDevice,
    IDCompositionTarget, IDCompositionVisual2,
};
use windows::core::IUnknown;
use windows_numerics::Matrix3x2;

const COMPOSITIONOBJECT_ALL_ACCESS: u32 = 0x0003;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Placement {
    pub clip: [f32; 4],
    pub picture: [f32; 4],
    pub pixels: (u32, u32),
}

pub struct PreviewSurface {
    handle: HANDLE,
    device: IDCompositionDesktopDevice,
    target: IDCompositionTarget,
    frame: IDCompositionVisual2,
    picture: IDCompositionVisual2,
    placed: Option<Placement>,
}

impl PreviewSurface {
    pub fn create(hwnd: HWND) -> Result<PreviewSurface> {
        unsafe {
            let device: IDCompositionDesktopDevice = DCompositionCreateDevice2(None::<&IUnknown>).context("DirectComposition device")?;
            let target = device.CreateTargetForHwnd(hwnd, true).context("DirectComposition target")?;
            let frame = device.CreateVisual()?;
            let picture = device.CreateVisual()?;
            picture.SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)?;
            frame.AddVisual(&picture, true, None)?;
            let handle = DCompositionCreateSurfaceHandle(COMPOSITIONOBJECT_ALL_ACCESS, None).context("composition surface")?;
            let surface = PreviewSurface { handle, device, target, frame, picture, placed: None };
            let content = surface.device.CreateSurfaceFromHandle(handle).context("composition surface content")?;
            surface.picture.SetContent(&content)?;
            Ok(surface)
        }
    }

    pub fn handle(&self) -> HANDLE {
        self.handle
    }

    pub fn visible(&self) -> bool {
        self.placed.is_some()
    }

    pub fn show(&mut self, at: Placement) -> Result<()> {
        if self.placed == Some(at) {
            return Ok(());
        }
        let [cx, cy, cw, ch] = at.clip;
        let [px, py, pw, ph] = at.picture;
        let scale = Matrix3x2 { M11: pw / at.pixels.0.max(1) as f32, M22: ph / at.pixels.1.max(1) as f32, ..Default::default() };
        unsafe {
            self.frame.SetOffsetX2(cx)?;
            self.frame.SetOffsetY2(cy)?;
            self.frame.SetClip2(&D2D_RECT_F { left: 0.0, top: 0.0, right: cw, bottom: ch })?;
            self.picture.SetOffsetX2(px - cx)?;
            self.picture.SetOffsetY2(py - cy)?;
            self.picture.SetTransform2(&scale)?;
            if self.placed.is_none() {
                self.target.SetRoot(&self.frame)?;
            }
            self.device.Commit()?;
        }
        self.placed = Some(at);
        Ok(())
    }

    pub fn hide(&mut self) {
        if self.placed.take().is_some() {
            unsafe {
                let _ = self.target.SetRoot(None);
                let _ = self.device.Commit();
            }
        }
    }
}

impl Drop for PreviewSurface {
    fn drop(&mut self) {
        self.hide();
        unsafe {
            let _ = self.picture.SetContent(None);
            let _ = self.device.Commit();
            let _ = CloseHandle(self.handle);
        }
    }
}
