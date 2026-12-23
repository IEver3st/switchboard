use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, E_NOTIMPL, HANDLE, S_OK, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture,
    eConsole,
};
use windows::Win32::Media::Speech::{
    ISpObjectToken, ISpObjectTokenCategory, ISpRecoResult, ISpRecognizer, ISpStream, SPCAT_RECOGNIZERS, SPEI_RECOGNITION, SPEVENT, SPLO_STATIC,
    SPRAF_Active, SPRAF_TopLevel, SPRS_ACTIVE, SPRST_ACTIVE_ALWAYS, SPRST_INACTIVE_WITH_PURGE, SPSTATEHANDLE, SPWT_LEXICAL, SpInprocRecognizer,
    SpObjectTokenCategory, SpStream,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, ISequentialStream_Impl,
    IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG, STGC, STREAM_SEEK,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, w};
use windows_core::implement;

pub const DEFAULT_PHRASE: &str = "clip that";
const PHRASE_WORDS: usize = 6;
const PHRASE_CHARS: usize = 40;
const SHORTEST_PHRASE: usize = 4;
const RATE: u32 = 16_000;
const WAVE_FORMAT: GUID = GUID::from_u128(0xc31adbae_527f_4ff5_a230_f62bb61ff70c);
const ENGLISH: u16 = 0x09;
const RECOGNITION_ONLY: u64 = (1 << SPEI_RECOGNITION.0) | (1 << 30) | (1 << 33);
const EVENT_KINDS: i32 = 0xffff;
const AGAIN_AFTER: Duration = Duration::from_secs(3);
const RETRY_MS: u32 = 10_000;
const ANYTHING: SPSTATEHANDLE = SPSTATEHANDLE(-2isize as *mut _);
const COMMAND: u64 = 1;
const ORDINARY_SPEECH: u64 = 2;

pub fn too_short(text: &str) -> bool {
    text.chars().filter(|c| c.is_alphanumeric() || *c == ' ').count() < SHORTEST_PHRASE
}

pub fn clean_phrase(text: &str) -> String {
    let kept: String = text.chars().map(|c| if c.is_alphanumeric() || c == '\'' { c } else { ' ' }).collect();
    let words: Vec<&str> = kept.split_whitespace().take(PHRASE_WORDS).collect();
    let phrase: String = words.join(" ").chars().take(PHRASE_CHARS).collect();
    if phrase.trim().chars().count() < SHORTEST_PHRASE { DEFAULT_PHRASE.into() } else { phrase.trim().to_string() }
}

struct Event(HANDLE);

unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    fn new(manual: bool) -> Result<Event> {
        Ok(Event(unsafe { CreateEventW(None, manual, false, None) }.context("couldn't create an event")?))
    }

    fn is_set(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

trait Source {
    fn fill(&mut self, out: &mut [u8], stop: HANDLE) -> usize;
}

pub struct Listener {
    pub phrase: String,
    pub device: Option<String>,
    stop: Arc<Event>,
    problem: Arc<Mutex<Option<String>>>,
}

impl Listener {
    pub fn start(phrase: String, device: Option<String>, heard: impl Fn() + Send + 'static, changed: impl Fn() + Send + 'static) -> Result<Listener> {
        let stop = Arc::new(Event::new(true)?);
        let problem = Arc::new(Mutex::new(None));
        let (signal, report, words, microphone) = (stop.clone(), problem.clone(), phrase.clone(), device.clone());
        std::thread::Builder::new().name("voice".into()).spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let mut last: Option<Instant> = None;
            while !signal.is_set() {
                let started = || {
                    if report.lock().unwrap_or_else(|e| e.into_inner()).take().is_some() {
                        changed();
                    }
                };
                let outcome = Microphone::open(microphone.as_deref()).and_then(|source| {
                    listen(&words, Box::new(source), &signal, &started, &mut || {
                        if last.is_none_or(|at| at.elapsed() >= AGAIN_AFTER) {
                            last = Some(Instant::now());
                            heard();
                        }
                    })
                });
                if signal.is_set() {
                    break;
                }
                let message = outcome.err().map_or_else(|| "The microphone stopped.".into(), |e| format!("{e:#}"));
                let mut current = report.lock().unwrap_or_else(|e| e.into_inner());
                if current.as_ref() != Some(&message) {
                    switchboard_log::log!("voice: {message}");
                    *current = Some(message);
                    drop(current);
                    changed();
                } else {
                    drop(current);
                }
                unsafe { WaitForSingleObject(signal.0, RETRY_MS) };
            }
            unsafe { CoUninitialize() };
        })?;
        Ok(Listener { phrase, device, stop, problem })
    }

    pub fn problem(&self) -> Option<String> {
        self.problem.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = unsafe { SetEvent(self.stop.0) };
    }
}

fn listen(phrase: &str, source: Box<dyn Source>, stop: &Arc<Event>, started: &dyn Fn(), heard: &mut dyn FnMut()) -> Result<()> {
    unsafe {
        let recognizer: ISpRecognizer = CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_INPROC_SERVER).context("Windows speech recognition isn't available")?;
        let (engine, language) = recognizer_token()?.context("Windows has no speech recognizer installed")?;
        recognizer.SetRecognizer(&engine)?;
        let _ = recognizer.SetPropertyNum(w!("AdaptationOn"), 0);
        let _ = recognizer.SetPropertyNum(w!("PersistedBackgroundAdaptation"), 0);
        let ended = Arc::new(Event::new(true)?);
        let base: IStream = Feed { source: Mutex::new(source), stop: stop.clone(), ended: ended.clone(), position: Mutex::new(0) }.into();
        let format = pcm();
        let stream: ISpStream = CoCreateInstance(&SpStream, None, CLSCTX_INPROC_SERVER)?;
        stream.SetBaseStream(&base, &WAVE_FORMAT, &format)?;
        recognizer.SetInput(&stream.cast::<IUnknown>()?, true)?;
        let context = recognizer.CreateRecoContext()?;
        context.SetNotifyWin32Event()?;
        let notified = context.GetNotifyEventHandle();
        context.SetInterest(RECOGNITION_ONLY, RECOGNITION_ONLY)?;

        let commands = context.CreateGrammar(COMMAND)?;
        commands.ResetGrammar(language)?;
        let mut state = SPSTATEHANDLE::default();
        commands.GetRule(w!("clip"), 1, (SPRAF_TopLevel.0 | SPRAF_Active.0) as u32, true, &mut state)?;
        commands.AddWordTransition(state, SPSTATEHANDLE::default(), &HSTRING::from(phrase), w!(" "), SPWT_LEXICAL, 1.0, std::ptr::null())?;
        let mut lead = SPSTATEHANDLE::default();
        commands.GetRule(w!("lead"), 2, (SPRAF_TopLevel.0 | SPRAF_Active.0) as u32, true, &mut lead)?;
        let mut after = SPSTATEHANDLE::default();
        commands.CreateNewState(lead, &mut after)?;
        commands.AddRuleTransition(lead, after, ANYTHING, 1.0, std::ptr::null())?;
        commands.AddWordTransition(after, SPSTATEHANDLE::default(), &HSTRING::from(phrase), w!(" "), SPWT_LEXICAL, 1.0, std::ptr::null())?;
        commands.Commit(0)?;
        commands.SetRuleIdState(1, SPRS_ACTIVE)?;
        commands.SetRuleIdState(2, SPRS_ACTIVE)?;
        let ordinary = context.CreateGrammar(ORDINARY_SPEECH)?;
        ordinary.LoadDictation(PCWSTR::null(), SPLO_STATIC)?;
        ordinary.SetDictationState(SPRS_ACTIVE)?;
        recognizer.SetRecoState(SPRST_ACTIVE_ALWAYS)?;
        started();

        loop {
            let woke = WaitForMultipleObjects(&[stop.0, notified, ended.0], false, u32::MAX);
            let last = woke != windows::Win32::Foundation::WAIT_EVENT(WAIT_OBJECT_0.0 + 1);
            if last && !stop.is_set() {
                WaitForSingleObject(notified, 1500);
            }
            let mut event = SPEVENT::default();
            let mut count = 0;
            while context.GetEvents(1, &mut event, &mut count).is_ok() && count == 1 {
                if event.lParam.0 != 0 && event._bitfield & EVENT_KINDS == SPEI_RECOGNITION.0 {
                    let result = ISpRecoResult::from_raw(event.lParam.0 as *mut _);
                    if is_command(&result, phrase) {
                        heard();
                    }
                }
                event = SPEVENT::default();
            }
            if last {
                let _ = recognizer.SetRecoState(SPRST_INACTIVE_WITH_PURGE);
                return Ok(());
            }
        }
    }
}

unsafe fn is_command(result: &ISpRecoResult, wanted: &str) -> bool {
    unsafe {
        let Ok(phrase) = result.GetPhrase() else { return false };
        let base = &(*phrase).Base;
        let heard = if base.ullGrammarID == COMMAND {
            true
        } else if base.pElements.is_null() {
            false
        } else {
            let said = std::slice::from_raw_parts(base.pElements, base.Rule.ulCountOfElements as usize);
            let words: Vec<String> = said.iter().map(|e| plain(&e.pszDisplayText.to_string().unwrap_or_default())).filter(|w| !w.is_empty()).collect();
            let wanted: Vec<String> = wanted.split_whitespace().map(plain).collect();
            words.ends_with(&wanted)
        };
        CoTaskMemFree(Some(phrase as *const _));
        heard
    }
}

fn plain(word: &str) -> String {
    word.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase()
}

fn recognizer_token() -> Result<Option<(ISpObjectToken, u16)>> {
    unsafe {
        let category: ISpObjectTokenCategory = CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_ALL).context("Windows speech recognition isn't available")?;
        category.SetId(SPCAT_RECOGNIZERS, false)?;
        let tokens = category.EnumTokens(PCWSTR::null(), PCWSTR::null())?;
        let mut best: Option<(ISpObjectToken, u16)> = None;
        loop {
            let mut token = None;
            let _ = tokens.Next(1, &mut token, None);
            let Some(token) = token else { return Ok(best) };
            let Ok(attributes) = token.OpenKey(w!("Attributes")) else { continue };
            let Ok(text) = attributes.GetStringValue(w!("Language")) else { continue };
            let languages = text.to_string().unwrap_or_default();
            CoTaskMemFree(Some(text.0 as *const _));
            let Some(language) = languages.split(';').next().and_then(|l| u16::from_str_radix(l, 16).ok()) else { continue };
            if best.is_none() || (language & 0x3ff == ENGLISH && best.as_ref().is_some_and(|b| b.1 & 0x3ff != ENGLISH)) {
                best = Some((token, language));
            }
        }
    }
}

pub fn available() -> bool {
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let found = recognizer_token().is_ok_and(|t| t.is_some());
        if initialized {
            CoUninitialize();
        }
        found
    }
}

fn pcm() -> WAVEFORMATEX {
    WAVEFORMATEX { wFormatTag: 1, nChannels: 1, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * 2, nBlockAlign: 2, wBitsPerSample: 16, cbSize: 0 }
}

struct Microphone {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    ready: Event,
    spare: Vec<u8>,
}

impl Microphone {
    fn open(device: Option<&str>) -> Result<Microphone> {
        unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let chosen = device.and_then(|id| devices.GetDevice(&HSTRING::from(id)).ok());
            let device = match chosen {
                Some(d) => d,
                None => devices.GetDefaultAudioEndpoint(eCapture, eConsole).context("No microphone is connected")?,
            };
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).context("The microphone can't be used")?;
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &pcm(), None).context("Windows didn't allow the microphone")?;
            let ready = Event::new(false)?;
            client.SetEventHandle(ready.0)?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Microphone { client, capture, ready, spare: Vec::with_capacity(RATE as usize) })
        }
    }

    fn drain(&mut self) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let bytes = frames as usize * 2;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    self.spare.resize(self.spare.len() + bytes, 0);
                } else {
                    self.spare.extend_from_slice(std::slice::from_raw_parts(data, bytes));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Source for Microphone {
    fn fill(&mut self, out: &mut [u8], stop: HANDLE) -> usize {
        while self.spare.len() < out.len() {
            let woke = unsafe { WaitForMultipleObjects(&[stop, self.ready.0], false, 2000) };
            if woke == WAIT_OBJECT_0 || self.drain().is_err() {
                return 0;
            }
        }
        out.copy_from_slice(&self.spare[..out.len()]);
        self.spare.drain(..out.len());
        out.len()
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

#[implement(IStream)]
struct Feed {
    source: Mutex<Box<dyn Source>>,
    stop: Arc<Event>,
    ended: Arc<Event>,
    position: Mutex<u64>,
}

impl ISequentialStream_Impl for Feed_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        let out = unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) };
        let got = self.source.lock().unwrap_or_else(|e| e.into_inner()).fill(out, self.stop.0);
        *self.position.lock().unwrap_or_else(|e| e.into_inner()) += got as u64;
        if !pcbread.is_null() {
            unsafe { *pcbread = got as u32 };
        }
        if got < cb as usize {
            let _ = unsafe { SetEvent(self.ended.0) };
        }
        S_OK
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        E_NOTIMPL
    }
}

impl IStream_Impl for Feed_Impl {
    fn Seek(&self, _: i64, _: STREAM_SEEK, at: *mut u64) -> windows::core::Result<()> {
        if !at.is_null() {
            unsafe { *at = *self.position.lock().unwrap_or_else(|e| e.into_inner()) };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn CopyTo(&self, _: windows_core::Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Stat(&self, out: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
        if !out.is_null() {
            unsafe { *out = STATSTG::default() };
        }
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}
