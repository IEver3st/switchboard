use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{CloseHandle, HANDLE, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactoryMedia, IDXGISwapChain1,
};
use windows::core::Interface;

use crate::scene::{Composer, Painter};
use crate::video::{Gpu, Scaler, even_up};

const BUFFERS: u32 = 3;

pub struct Surface {
    handle: HANDLE,
    chain: Mutex<Option<Chain>>,
    picture: AtomicU64,
    failed: AtomicBool,
    trace: Option<Mutex<Trace>>,
}

unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

struct Chain {
    device: usize,
    swap: IDXGISwapChain1,
    scaler: Option<Scaler>,
    composer: Option<Composer>,
    size: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub width: u32,
    pub height: u32,
    pub composed: bool,
}

const COMPOSED: u64 = 1 << 31;

impl Surface {
    pub fn from_handle(handle: HANDLE) -> Surface {
        Surface {
            handle,
            chain: Mutex::new(None),
            picture: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            trace: std::env::var_os("SWITCHBOARD_REVIEW_PLAY").map(|_| Mutex::new(Trace::default())),
        }
    }

    pub fn picture(&self) -> Option<Shown> {
        match self.picture.load(Ordering::Acquire) {
            0 => None,
            v => Some(Shown { width: (v >> 32) as u32, height: (v & !COMPOSED) as u32, composed: v & COMPOSED != 0 }),
        }
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub(crate) fn mark_failed(&self) {
        self.failed.store(true, Ordering::Release);
        self.release();
    }

    pub fn reset_picture(&self) {
        self.picture.store(0, Ordering::Release);
    }

    pub(crate) fn release(&self) {
        self.reset_picture();
        *self.chain.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub(crate) fn present(
        &self,
        gpu: &Gpu,
        decoded: (u32, u32),
        (tex, slice, src, color): (&ID3D11Texture2D, u32, RECT, DXGI_COLOR_SPACE_TYPE),
        pts_ms: f64,
        painter: Option<&Painter>,
    ) -> Result<()> {
        let (w, h) = painter.map_or(decoded, |p| p.size);
        let mut slot = self.chain.lock().unwrap_or_else(PoisonError::into_inner);
        let device = gpu.device.as_raw() as usize;
        if slot.as_ref().is_some_and(|c| c.device != device) {
            *slot = None;
        }
        if slot.is_none() {
            *slot = Some(Chain { device, swap: self.create_chain(gpu, w, h)?, scaler: None, composer: None, size: (w, h) });
        }
        let chain = slot.as_mut().ok_or_else(|| anyhow!("no swap chain"))?;
        if chain.size != (w, h) {
            chain.scaler = None;
            if let Some(c) = &mut chain.composer {
                c.forget_target();
            }
            unsafe {
                gpu.context.ClearState();
                gpu.context.Flush();
                chain
                    .swap
                    .ResizeBuffers(BUFFERS, even_up(w), even_up(h), DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))
                    .context("resize the preview surface")?;
            }
            chain.size = (w, h);
        }
        if let Some(painter) = painter {
            chain.scaler = None;
            if chain.composer.is_none() {
                chain.composer = Some(Composer::new(gpu)?);
            }
            if let Some(composer) = chain.composer.as_mut() {
                let back: ID3D11Texture2D = unsafe { chain.swap.GetBuffer(0) }.context("preview back buffer")?;
                composer.draw(gpu, &back, decoded, (tex, slice, src, color), &(painter.scene)(pts_ms))?;
            }
        } else {
            chain.composer = None;
            if chain.scaler.is_none() {
                let back: ID3D11Texture2D = unsafe { chain.swap.GetBuffer(0) }.context("preview back buffer")?;
                chain.scaler = Some(Scaler::new(gpu, back, w, h)?);
            }
            if let Some(scaler) = chain.scaler.as_mut() {
                scaler.blt(tex, slice, src, color)?;
            }
        }
        unsafe { chain.swap.Present(0, DXGI_PRESENT(0)) }.ok().context("present the preview")?;
        let composed = if painter.is_some() { COMPOSED } else { 0 };
        self.picture.store((w as u64) << 32 | h as u64 | composed, Ordering::Release);
        if let Some(t) = &self.trace {
            let mut t = t.lock().unwrap_or_else(PoisonError::into_inner);
            t.shown.push((Instant::now(), pts_ms));
            if t.shown.len().is_multiple_of(300) {
                t.report();
            }
        }
        Ok(())
    }

    fn create_chain(&self, gpu: &Gpu, w: u32, h: u32) -> Result<IDXGISwapChain1> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: even_up(w),
            Height: even_up(h),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: BUFFERS,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        unsafe {
            let factory: IDXGIFactoryMedia = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            factory
                .CreateSwapChainForCompositionSurfaceHandle(&gpu.device, Some(self.handle), &desc, None)
                .context("create the preview surface")
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.release();
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

#[derive(Default)]
struct Trace {
    shown: Vec<(Instant, f64)>,
}

impl Trace {
    fn report(&self) {
        let steady: Vec<_> = self.shown.iter().rev().take(300).rev().collect();
        let (Some(first), Some(last)) = (steady.first(), steady.last()) else { return };
        let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1e3;
        let mut gaps: Vec<f64> = steady.windows(2).map(|w| ms(w[0].0, w[1].0)).collect();
        let mut judder: Vec<f64> = steady.windows(2).map(|w| (ms(w[0].0, w[1].0) - (w[1].1 - w[0].1)).abs()).collect();
        let long = gaps.iter().filter(|g| **g > 25.0).count();
        gaps.sort_by(f64::total_cmp);
        judder.sort_by(f64::total_cmp);
        let q = |v: &[f64], q: f64| v.get(((v.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0.0);
        eprintln!(
            "gpu presents: {} total, last {} at {:.1} fps, picture {:?}, gap ms p50 {:.1} p95 {:.1} p99 {:.1} max {:.1}, over 25 ms: {long}, judder p50 {:.1} p95 {:.1} p99 {:.1}",
            self.shown.len(),
            steady.len(),
            (steady.len() - 1) as f64 / ms(first.0, last.0).max(1.0) * 1e3,
            (first.1 as i64, last.1 as i64),
            q(&gaps, 0.5),
            q(&gaps, 0.95),
            q(&gaps, 0.99),
            q(&gaps, 1.0),
            q(&judder, 0.5),
            q(&judder, 0.95),
            q(&judder, 0.99),
        );
    }
}
