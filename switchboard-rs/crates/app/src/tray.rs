//! Main thread of the background process: tray icon, global hotkey, toast,
//! and the Win32 message loop they all need. Purely event driven.

use std::str::FromStr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::Result;
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG, PostQuitMessage,
    PostThreadMessageW, RegisterClassW, TranslateMessage, WM_APP, WM_DISPLAYCHANGE, WM_POWERBROADCAST, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS};
use windows::core::w;

use crate::guide::{Guide, WM_GUIDE_LAYOUT};
use crate::pipe;
use crate::protocol::Request;
use crate::service::{self, Msg};
use crate::settings::{Settings, VerticalGuide};
use crate::glow::Glow;
use crate::toast::Toast;

const WM_TRAY_UPDATE: u32 = WM_APP + 1;
const WM_SET_HOTKEY: u32 = WM_APP + 2;
const WM_TOAST: u32 = WM_APP + 3;
const WM_QUIT_APP: u32 = WM_APP + 4;
const WM_GUIDE: u32 = WM_APP + 5;
const WM_WATCH_FOREGROUND: u32 = WM_APP + 7;
const WM_GLOW: u32 = WM_APP + 8;

static DISPLAY_TX: std::sync::OnceLock<mpsc::Sender<Msg>> = std::sync::OnceLock::new();

#[derive(Clone, Default, PartialEq)]
pub struct Shortcuts {
    pub save: String,
    pub record: String,
}

impl Shortcuts {
    pub fn of(s: &Settings) -> Shortcuts {
        Shortcuts { save: s.hotkey.clone(), record: s.record_hotkey.clone() }
    }
}

#[derive(Default)]
pub struct TrayState {
    pub replay_on: bool,
    pub recording: bool,
    pub tooltip: String,
    pub shortcuts: Shortcuts,
}

#[derive(Default)]
struct Pending {
    tray: Option<TrayState>,
    shortcuts: Option<Shortcuts>,
    toast: Option<(bool, String, String)>,
    glow: Option<Option<String>>,
    guide: Option<(VerticalGuide, Option<String>)>,
}

/// Handle for other threads to ask the main thread to do UI work.
#[derive(Clone)]
pub struct MainThread {
    tid: u32,
    pending: Arc<Mutex<Pending>>,
}

impl MainThread {
    fn post(&self, msg: u32) {
        unsafe {
            let _ = PostThreadMessageW(self.tid, msg, WPARAM(0), LPARAM(0));
        }
    }
    pub fn update_tray(&self, state: TrayState) {
        self.pending.lock().unwrap().tray = Some(state);
        self.post(WM_TRAY_UPDATE);
    }
    pub fn set_shortcuts(&self, shortcuts: Shortcuts) {
        self.pending.lock().unwrap().shortcuts = Some(shortcuts);
        self.post(WM_SET_HOTKEY);
    }
    pub fn toast(&self, ok: bool, title: String, detail: String) {
        self.pending.lock().unwrap().toast = Some((ok, title, detail));
        self.post(WM_TOAST);
    }
    pub fn glow(&self, device: Option<String>) {
        self.pending.lock().unwrap().glow = Some(device);
        self.post(WM_GLOW);
    }
    /// Shows, moves or hides the framing guide on the named display.
    pub fn set_guide(&self, guide: VerticalGuide, device: Option<String>) {
        self.pending.lock().unwrap().guide = Some((guide, device));
        self.post(WM_GUIDE);
    }
    pub fn watch_foreground(&self, on: bool) {
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_WATCH_FOREGROUND, WPARAM(on as usize), LPARAM(0));
        }
    }
    pub fn quit(&self) {
        self.post(WM_QUIT_APP);
    }
}

pub fn run(open_ui: bool, recovery: service::Recovery) -> Result<()> {
    // Crisp tray menu and saved-clip notice on scaled displays.
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    switchboard_capture::clock::now_hns();
    Settings::repair();
    crate::library_index::LibraryIndex::repair();
    let settings = Settings::load();
    let main = MainThread { tid: unsafe { GetCurrentThreadId() }, pending: Arc::new(Mutex::new(Pending::default())) };
    let (tx, rx) = mpsc::channel::<Msg>();

    // UI connections.
    let next_conn = Arc::new(AtomicU64::new(1));
    let pipe_tx = tx.clone();
    pipe::serve(move |conn| {
        let id = next_conn.fetch_add(1, Ordering::Relaxed);
        let (etx, erx) = mpsc::channel();
        let _ = pipe_tx.send(Msg::Connected { conn: id, out: etx });
        let mut writer = conn.writer;
        std::thread::spawn(move || {
            for event in erx {
                if pipe::send(&mut writer, &event).is_err() {
                    break;
                }
            }
        });
        let reader = conn.reader;
        let tx = pipe_tx.clone();
        std::thread::spawn(move || {
            pipe::read_loop::<Request>(reader, |req| {
                let _ = tx.send(Msg::Request { conn: id, req });
            });
            let _ = tx.send(Msg::Disconnected { conn: id });
        });
    });

    // Tray icon and menu.
    let open_item = MenuItem::with_id("open", "Open Switchboard", true, None);
    let save_item = MenuItem::with_id("save", format!("Save clip\t{}", settings.hotkey), true, None);
    let record_item = CheckMenuItem::with_id("record", format!("Record session\t{}", settings.record_hotkey), true, false, None);
    let replay_item = CheckMenuItem::with_id("replay", "Instant Replay", true, settings.replay_enabled, None);
    let guide_item = CheckMenuItem::with_id("guide", "Vertical guide (9:16)", true, settings.vertical_guide.enabled, None);
    let quit_item = MenuItem::with_id("quit", "Quit Switchboard", true, None);
    let menu = Menu::new();
    menu.append_items(&[&open_item, &save_item, &record_item, &replay_item, &guide_item, &PredefinedMenuItem::separator(), &quit_item])?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Switchboard")
        .with_icon(Icon::from_resource(1, Some((32, 32)))?)
        .build()?;

    let t = tx.clone();
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
            let _ = t.send(Msg::Request { conn: 0, req: Request::OpenUi });
        }
    }));
    let t = tx.clone();
    let replay_check = Arc::new(Mutex::new(settings.replay_enabled));
    let rc = replay_check.clone();
    let record_check = Arc::new(Mutex::new(false));
    let recording = record_check.clone();
    let guide_check = Arc::new(Mutex::new(settings.vertical_guide.enabled));
    let gc = guide_check.clone();
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        let req = match e.id.as_ref() {
            "open" => Request::OpenUi,
            "save" => Request::SaveClip,
            "record" => Request::SetSession { enabled: !*recording.lock().unwrap() },
            "replay" => {
                let mut on = rc.lock().unwrap();
                *on = !*on;
                Request::SetReplay { enabled: *on }
            }
            "guide" => {
                let mut on = gc.lock().unwrap();
                *on = !*on;
                Request::SetGuide { enabled: *on }
            }
            "quit" => Request::Quit,
            _ => return,
        };
        let _ = t.send(Msg::Request { conn: 0, req });
    }));

    // Global hotkey.
    let hotkeys = GlobalHotKeyManager::new()?;
    let record_id = Arc::new(AtomicU32::new(0));
    let mut current: Vec<HotKey> = Vec::new();
    let id = record_id.clone();
    let mut register_all = move |keys: &Shortcuts| -> Msg {
        for old in current.drain(..) {
            let _ = hotkeys.unregister(old);
        }
        id.store(0, Ordering::Relaxed);
        let save = register(&hotkeys, &keys.save, &mut current);
        let taken = HotKey::from_str(&keys.record).is_ok_and(|k| current.iter().any(|c| c.id() == k.id()));
        let record = if taken {
            Some(format!("{} already saves clips", keys.record))
        } else {
            register(&hotkeys, &keys.record, &mut current)
        };
        if record.is_none() && let Ok(k) = HotKey::from_str(&keys.record) {
            id.store(k.id(), Ordering::Relaxed);
        }
        Msg::HotkeyResult { save, record }
    };
    let _ = tx.send(register_all(&Shortcuts::of(&settings)));
    let t = tx.clone();
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state == HotKeyState::Pressed {
            let _ = t.send(if e.id == record_id.load(Ordering::Relaxed) { Msg::RecordHotkey } else { Msg::Hotkey });
        }
    }));

    let service_main = main.clone();
    let service_tx = tx.clone();
    std::thread::Builder::new()
        .name("sb-service".into())
        .spawn(move || supervise(settings, rx, service_tx, service_main, open_ui, recovery))?;

    let mut toast = Toast::default();
    let mut glow = Glow::default();
    let mut guide = Guide::default();
    let _ = DISPLAY_TX.set(tx.clone());
    let displays = display_watch();
    let mut foreground: Option<HWINEVENTHOOK> = None;
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if msg.hwnd.is_invalid() {
            match msg.message {
                WM_TRAY_UPDATE => {
                    if let Some(s) = main.pending.lock().unwrap().tray.take() {
                        replay_item.set_checked(s.replay_on);
                        *replay_check.lock().unwrap() = s.replay_on;
                        record_item.set_checked(s.recording);
                        let was = std::mem::replace(&mut *record_check.lock().unwrap(), s.recording);
                        if was != s.recording {
                            let icon = if s.recording { recording_icon() } else { Icon::from_resource(1, Some((32, 32))).ok() };
                            if let Some(icon) = icon {
                                let _ = tray.set_icon(Some(icon));
                            }
                        }
                        save_item.set_text(format!("Save clip\t{}", s.shortcuts.save));
                        record_item.set_text(format!("Record session\t{}", s.shortcuts.record));
                        let _ = tray.set_tooltip(Some(s.tooltip));
                    }
                }
                WM_SET_HOTKEY => {
                    if let Some(keys) = main.pending.lock().unwrap().shortcuts.take() {
                        let _ = tx.send(register_all(&keys));
                    }
                }
                WM_TOAST => {
                    if let Some((ok, title, detail)) = main.pending.lock().unwrap().toast.take() {
                        toast.show(ok, &title, &detail);
                    }
                }
                WM_GLOW => {
                    if let Some(device) = main.pending.lock().unwrap().glow.take() {
                        glow.show(device.as_deref());
                    }
                }
                WM_GUIDE => {
                    if let Some((g, device)) = main.pending.lock().unwrap().guide.take() {
                        let on = g.enabled;
                        let err = guide.apply(g, device);
                        guide_item.set_checked(on && err.is_none());
                        *guide_check.lock().unwrap() = on && err.is_none();
                        let _ = tx.send(Msg::GuideResult(err));
                    }
                }
                WM_GUIDE_LAYOUT => {
                    if let Some(err) = guide.layout() {
                        let _ = tx.send(Msg::GuideResult(Some(err)));
                    }
                }
                WM_WATCH_FOREGROUND => match (msg.wParam.0 != 0, foreground.take()) {
                    (true, None) => foreground = foreground_watch(),
                    (true, hook) => foreground = hook,
                    (false, Some(hook)) => unsafe {
                        let _ = UnhookWinEvent(hook);
                    },
                    (false, None) => {}
                },
                WM_QUIT_APP => unsafe { PostQuitMessage(0) },
                _ => {}
            }
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    if let Some(hook) = foreground {
        unsafe {
            let _ = UnhookWinEvent(hook);
        }
    }
    if let Some(hwnd) = displays {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    drop(guide);
    drop(glow);
    drop(tray);
    Ok(())
}

fn register(hotkeys: &GlobalHotKeyManager, hk: &str, current: &mut Vec<HotKey>) -> Option<String> {
    match HotKey::from_str(hk) {
        Ok(k) => match hotkeys.register(k) {
            Ok(()) => {
                current.push(k);
                None
            }
            Err(e) => Some(format!("{hk} is in use by another app ({e})")),
        },
        Err(e) => Some(format!("{hk} is not a valid shortcut ({e})")),
    }
}

fn recording_icon() -> Option<Icon> {
    let (mut rgba, w, h) = crate::ui::icon_rgba()?;
    let (cx, cy, r) = (w as f32 * 0.72, h as f32 * 0.72, w as f32 * 0.28);
    for y in 0..h {
        for x in 0..w {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let cover = (r - d + 0.5).clamp(0.0, 1.0);
            let px = &mut rgba[((y * w + x) * 4) as usize..][..4];
            for (c, v) in px.iter_mut().zip([242.0, 72.0, 72.0, 255.0]) {
                *c = (*c as f32 * (1.0 - cover) + v * cover).round() as u8;
            }
        }
    }
    Icon::from_rgba(rgba, w, h).ok()
}

const RESTART_WINDOW: std::time::Duration = std::time::Duration::from_secs(600);
const MAX_RESTARTS: usize = 3;

fn supervise(
    settings: Settings,
    rx: mpsc::Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
    main: MainThread,
    open_ui: bool,
    recovery: service::Recovery,
) {
    let mut carry = service::Carry::default();
    let mut restarts: Vec<std::time::Instant> = Vec::new();
    let mut first = Some(settings);
    let mut recovery = Some(recovery);
    if switchboard_log::take_unseen_crash().is_some() {
        main.toast(false, "Switchboard ran into a problem last time".into(), "Details are in Settings > Diagnostics.".into());
    }
    loop {
        let settings = first.take().unwrap_or_else(Settings::load);
        let open = open_ui && restarts.is_empty();
        let rec = recovery.take().unwrap_or_default();
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            service::run(settings, &rx, tx.clone(), main.clone(), open, rec, &mut carry)
        }));
        if run.is_ok() {
            return;
        }
        let _ = switchboard_log::take_unseen_crash();
        restarts.retain(|t| t.elapsed() < RESTART_WINDOW);
        restarts.push(std::time::Instant::now());
        if restarts.len() > MAX_RESTARTS {
            switchboard_log::log!("service stopped after {} restarts in {:?}", MAX_RESTARTS, RESTART_WINDOW);
            main.toast(false, "Instant Replay stopped".into(), "It kept running into a problem. Restart Switchboard, and see Settings > Diagnostics.".into());
            main.update_tray(TrayState { tooltip: "Switchboard \u{b7} Instant Replay stopped after a problem".into(), ..Default::default() });
            for msg in rx.iter() {
                if let Msg::Request { req: Request::Quit, .. } = msg {
                    main.quit();
                    return;
                }
            }
            return;
        }
        switchboard_log::log!("restarting the service after a panic");
        main.toast(false, "Switchboard recovered from a problem".into(), "Instant Replay restarted. Details are in Settings > Diagnostics.".into());
    }
}

fn foreground_watch() -> Option<HWINEVENTHOOK> {
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let hook = unsafe { SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(foreground_proc), 0, 0, flags) };
    (!hook.is_invalid()).then_some(hook)
}

unsafe extern "system" fn foreground_proc(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    if let Some(tx) = DISPLAY_TX.get() {
        let _ = tx.send(Msg::ForegroundChanged);
    }
}

fn display_watch() -> Option<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(display_proc),
            hInstance: instance.into(),
            lpszClassName: w!("SwitchboardDisplays"),
            ..Default::default()
        };
        RegisterClassW(&class);
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("SwitchboardDisplays"),
            w!("Switchboard"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .ok()
    }
}

const PBT_APMSUSPEND: usize = 0x4;
const PBT_APMRESUMESUSPEND: usize = 0x7;
const PBT_APMRESUMEAUTOMATIC: usize = 0x12;

unsafe extern "system" fn display_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let tx = DISPLAY_TX.get();
        match (msg, wparam.0) {
            (WM_DISPLAYCHANGE, _) => {
                if let Some(tx) = tx {
                    let _ = tx.send(Msg::DisplaysChanged);
                }
            }
            (WM_POWERBROADCAST, PBT_APMSUSPEND) => {
                if let Some(tx) = tx {
                    let _ = tx.send(Msg::Suspend);
                }
                return LRESULT(1);
            }
            (WM_POWERBROADCAST, PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC) => {
                if let Some(tx) = tx {
                    let _ = tx.send(Msg::Resume);
                }
                return LRESULT(1);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}
