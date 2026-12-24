use std::cell::RefCell;
use std::time::Instant;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

const WIDTH: f32 = 900.0;
const HEIGHT: f32 = 90.0;
const LIGHT: [f32; 3] = [63.0, 209.0, 187.0];
const BRIGHTEST: f32 = 0.85;
const CORE: f32 = 0.85;
const TIMER: usize = 1;
const FRAME_MS: u32 = 15;
const RISE: f32 = 0.28;
const HOLD: f32 = 0.75;
const FALL: f32 = 0.75;

struct Showing {
    canvas: Canvas,
    at: POINT,
    scale: f32,
    since: Instant,
}

thread_local! {
    static SHOWING: RefCell<Option<Showing>> = const { RefCell::new(None) };
}

#[derive(Default)]
pub struct Glow {
    hwnd: Option<HWND>,
}

impl Glow {
    pub fn show(&mut self, device: Option<&str>) {
        let Some((monitor, handle)) = crate::guide::monitor_rect(device) else { return };
        let Some(hwnd) = self.window() else { return };
        let (mut dpi, mut dpi_y) = (96, 96);
        unsafe {
            let _ = GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        }
        let screen = (monitor.right - monitor.left, monitor.bottom - monitor.top);
        let scale = (dpi.max(96) as f32 / 96.0).max(screen.1 as f32 / 1080.0);
        let (w, h) = (((WIDTH * scale) as i32).min(screen.0), (HEIGHT * scale) as i32);
        let Some(canvas) = Canvas::new(w, h) else { return };
        let at = POINT { x: monitor.left + (screen.0 - w) / 2, y: monitor.top };
        SHOWING.set(Some(Showing { canvas, at, scale, since: Instant::now() }));
        frame(hwnd);
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), at.x, at.y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            SetTimer(Some(hwnd), TIMER, FRAME_MS, None);
        }
    }

    fn window(&mut self) -> Option<HWND> {
        if self.hwnd.is_some() {
            return self.hwnd;
        }
        unsafe {
            let instance = GetModuleHandleW(None).ok()?;
            let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance.into(), lpszClassName: w!("SwitchboardGlow"), ..Default::default() };
            RegisterClassW(&class);
            let style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(style, w!("SwitchboardGlow"), w!("Switchboard"), WS_POPUP, 0, 0, 1, 1, None, None, Some(instance.into()), None).ok()?;
            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                switchboard_log::log!("the save glow stays off because Windows can't keep it out of recordings: {e}");
                let _ = DestroyWindow(hwnd);
                return None;
            }
            self.hwnd = Some(hwnd);
        }
        self.hwnd
    }
}

impl Drop for Glow {
    fn drop(&mut self) {
        if let Some(hwnd) = self.hwnd.take() {
            let _ = unsafe { DestroyWindow(hwnd) };
        }
    }
}

struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    before: HGDIOBJ,
    bits: *mut u32,
    w: i32,
    h: i32,
}

impl Canvas {
    fn new(w: i32, h: i32) -> Option<Canvas> {
        let header = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() };
        let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        unsafe {
            let dc = CreateCompatibleDC(None);
            match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) if !bits.is_null() => Some(Canvas { dc, bitmap, before: SelectObject(dc, bitmap.into()), bits: bits.cast(), w, h }),
                _ => {
                    let _ = DeleteDC(dc);
                    None
                }
            }
        }
    }

    fn pixels(&mut self) -> &mut [u32] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize) }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.before);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

fn eased(t: f32) -> f32 {
    let left = 1.0 - t.clamp(0.0, 1.0);
    1.0 - left * left * left
}

fn strength(seconds: f32) -> Option<f32> {
    let falling = seconds - RISE - HOLD;
    if falling >= FALL {
        return None;
    }
    let t = (falling / FALL).max(0.0);
    Some(eased(seconds / RISE) * (1.0 - t * t * (3.0 - 2.0 * t)))
}

fn draw(out: &mut [u32], w: usize, scale: f32, seconds: f32) {
    let strength = strength(seconds).unwrap_or(0.0);
    let spread = 0.7 + 0.3 * eased(seconds / (RISE * 2.0));
    let middle = w as f32 / 2.0;
    let across: Vec<f32> = (0..w).map(|x| 1.0 - ((x as f32 + 0.5 - middle) / middle / spread).abs().min(1.0).powi(2)).collect();
    for (row, line) in out.chunks_exact_mut(w).enumerate() {
        let y = row as f32 + 0.5;
        let up = 1.0 - (y / (HEIGHT * scale)).min(1.0);
        let (light_here, core_here) = (up.powi(5) * BRIGHTEST * strength, up.powi(22) * CORE * strength);
        for (x, pixel) in line.iter_mut().enumerate() {
            let light = across[x].powi(3) * light_here;
            let core = across[x].powi(8) * core_here;
            let noise = (52.982_918 * (0.067_110_56 * (x as f32 + 0.5) + 0.005_837_15 * y).fract()).fract();
            let whole = |v: f32| (v * 255.0 + noise) as u32;
            let part = |c: f32| whole(light * (c / 255.0 * (1.0 - core) + core));
            *pixel = whole(light) << 24 | part(LIGHT[0]) << 16 | part(LIGHT[1]) << 8 | part(LIGHT[2]);
        }
    }
}

fn frame(hwnd: HWND) {
    let done = SHOWING.with_borrow_mut(|showing| {
        let Some(s) = showing else { return true };
        let seconds = s.since.elapsed().as_secs_f32();
        if strength(seconds).is_none() {
            return true;
        }
        let (w, scale) = (s.canvas.w, s.scale);
        draw(s.canvas.pixels(), w as usize, scale, seconds);
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
        let size = SIZE { cx: w, cy: s.canvas.h };
        unsafe { UpdateLayeredWindow(hwnd, None, Some(&s.at), Some(&size), Some(s.canvas.dc), Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA) }.is_err()
    });
    if done {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        SHOWING.set(None);
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            frame(hwnd);
            LRESULT(0)
        }
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
