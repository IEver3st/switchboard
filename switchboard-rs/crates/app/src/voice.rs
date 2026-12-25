use std::ffi::{CString, c_char, c_void};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture,
    eConsole,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, PCSTR};

use crate::packs::{self, VoiceTools};

pub const DEFAULT_PHRASE: &str = "clip that";
pub const HELPER_ARG: &str = "--voice";
const PHRASE_WORDS: usize = 6;
const PHRASE_CHARS: usize = 40;
const SHORTEST_PHRASE: usize = 4;
const RATE: u32 = 16_000;
const CHUNK: usize = RATE as usize / 10;
const SPELLINGS: usize = 8;
const PATHS: i32 = 12;
const LISTENERS: usize = 2;
const SECOND_LISTENER_LAG: usize = 2560;
const LOUDNESS: f32 = 0.3;
const MOST_GAIN: f32 = 20.0;
const LOUDNESS_FADE: f32 = 0.98;
const QUIET: f32 = 0.0015;
const QUIET_CHUNKS: usize = 20;
const KEPT_CHUNKS: usize = 3;
const AGAIN_AFTER: Duration = Duration::from_secs(3);
const MIC_RETRY: Duration = Duration::from_secs(10);
const FIRST_RETRY: Duration = Duration::from_secs(10);
const LAST_RETRY: Duration = Duration::from_secs(600);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CANNOT_LISTEN: i32 = 3;
const LISTENING: &str = "listening";
const HEARD: &str = "heard";
const PROBLEM: &str = "problem ";

struct Strictness {
    boost: f32,
    certainty: f32,
    trailing_blanks: i32,
}

const SEVERAL_WORDS: Strictness = Strictness { boost: 2.5, certainty: 0.05, trailing_blanks: 0 };
const ONE_WORD: Strictness = Strictness { boost: 1.5, certainty: 0.1, trailing_blanks: 1 };

pub fn too_short(text: &str) -> bool {
    spoken(text).chars().count() < SHORTEST_PHRASE
}

pub fn clean_phrase(text: &str) -> String {
    if too_short(text) { DEFAULT_PHRASE.into() } else { spoken(text) }
}

fn spoken(text: &str) -> String {
    let kept: String = text.chars().map(|c| if c.is_alphanumeric() || c == '\'' { c } else { ' ' }).collect();
    let words: Vec<&str> = kept.split_whitespace().take(PHRASE_WORDS).collect();
    let phrase: String = words.join(" ").chars().take(PHRASE_CHARS).collect();
    phrase.trim().to_string()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Default, PartialEq)]
pub enum Status {
    #[default]
    Listening,
    Downloading(u8),
    Problem(String),
}

#[derive(Default)]
struct Stop {
    cancel: std::sync::atomic::AtomicBool,
    helper: Mutex<Option<Child>>,
    asleep: Condvar,
}

impl Stop {
    fn requested(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Acquire)
    }

    fn sleep(&self, time: Option<Duration>) {
        let until = time.map(|t| Instant::now() + t);
        let mut helper = lock(&self.helper);
        while !self.requested() {
            helper = match until.map(|u| u.saturating_duration_since(Instant::now())) {
                Some(Duration::ZERO) => return,
                Some(left) => self.asleep.wait_timeout(helper, left).unwrap_or_else(|e| e.into_inner()).0,
                None => self.asleep.wait(helper).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    fn now(&self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Release);
        if let Some(helper) = lock(&self.helper).as_mut() {
            let _ = helper.kill();
        }
        self.asleep.notify_all();
    }
}

pub struct Listener {
    pub phrase: String,
    pub device: Option<String>,
    stop: Arc<Stop>,
    status: Arc<Mutex<Status>>,
}

impl Listener {
    pub fn start(phrase: String, device: Option<String>, heard: impl Fn() + Send + 'static, changed: impl Fn() + Send + 'static) -> Result<Listener> {
        let (stop, status) = (Arc::new(Stop::default()), Arc::new(Mutex::new(Status::default())));
        let (signal, shared, words, microphone) = (stop.clone(), status.clone(), phrase.clone(), device.clone());
        std::thread::Builder::new().name("voice".into()).spawn(move || {
            let report = |new: Status| {
                let mut current = lock(&shared);
                if *current != new {
                    if let Status::Problem(why) = &new {
                        switchboard_log::log!("voice: {why}");
                    }
                    *current = new;
                    drop(current);
                    changed();
                }
            };
            let mut last: Option<Instant> = None;
            let mut wait = FIRST_RETRY;
            while !signal.requested() {
                let began = Instant::now();
                let ended = run_helper(&words, microphone.as_deref(), &signal, &report, &mut || {
                    if last.is_none_or(|at| at.elapsed() >= AGAIN_AFTER) {
                        last = Some(Instant::now());
                        heard();
                    }
                });
                if signal.requested() {
                    break;
                }
                match ended {
                    Ok(Some(CANNOT_LISTEN)) => signal.sleep(None),
                    Ok(_) => report(Status::Problem("Voice recognition stopped. It starts again by itself.".into())),
                    Err(e) => report(Status::Problem(format!("{e:#}"))),
                }
                wait = if began.elapsed() > LAST_RETRY { FIRST_RETRY } else { wait };
                signal.sleep(Some(wait));
                wait = (wait * 2).min(LAST_RETRY);
            }
        })?;
        Ok(Listener { phrase, device, stop, status })
    }

    pub fn status(&self) -> Status {
        lock(&self.status).clone()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.now();
    }
}

fn run_helper(phrase: &str, device: Option<&str>, stop: &Stop, report: &dyn Fn(Status), heard: &mut dyn FnMut()) -> Result<Option<i32>> {
    if packs::voice_download_mb().is_some() {
        report(Status::Downloading(0));
    }
    packs::voice_tools(&stop.cancel, &|part| report(Status::Downloading((part * 100.0) as u8))).context("Voice recognition couldn't be downloaded")?;
    let mut helper = Command::new(std::env::current_exe()?)
        .args([HELPER_ARG, phrase, device.unwrap_or_default()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Voice recognition couldn't start")?;
    crate::media_client::tie_to_window(helper.as_raw_handle());
    let output = helper.stdout.take().context("voice recognition has no output")?;
    *lock(&stop.helper) = Some(helper);
    if stop.requested() {
        stop.now();
    }
    for line in BufReader::new(output).lines().map_while(|l| l.ok()) {
        match line.as_str() {
            LISTENING => report(Status::Listening),
            HEARD => heard(),
            other => {
                if let Some(why) = other.strip_prefix(PROBLEM) {
                    report(Status::Problem(why.into()));
                }
            }
        }
    }
    let helper = lock(&stop.helper).take();
    let Some(mut helper) = helper else { return Ok(None) };
    Ok(helper.wait()?.code())
}

fn say(line: &str) {
    let mut out = std::io::stdout();
    if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
        std::process::exit(0);
    }
}

pub fn helper(phrase: &str, device: &str) -> Result<()> {
    let spotter = packs::voice_tools_ready().context("voice recognition isn't downloaded").and_then(|tools| Spotter::open(&tools, phrase));
    let mut ears = match spotter {
        Ok(spotter) => Ears::new(spotter),
        Err(e) => {
            say(&format!("{PROBLEM}{e:#}"));
            std::process::exit(CANNOT_LISTEN);
        }
    };
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    let device = Some(device).filter(|d| !d.is_empty());
    loop {
        let outcome = Microphone::open(device).and_then(|mut microphone| {
            say(LISTENING);
            let mut chunk = [0f32; CHUNK];
            loop {
                microphone.fill(&mut chunk)?;
                if ears.hear(&mut chunk) {
                    say(HEARD);
                }
            }
        });
        if let Err::<(), _>(e) = outcome {
            say(&format!("{PROBLEM}{e}"));
        }
        std::thread::sleep(MIC_RETRY);
    }
}

struct Ears {
    spotter: Spotter,
    quiet: usize,
    before: Vec<f32>,
    loudest: f32,
    gain: f32,
}

impl Ears {
    fn new(spotter: Spotter) -> Ears {
        Ears { spotter, quiet: 0, before: Vec::with_capacity(CHUNK * (KEPT_CHUNKS + 1)), loudest: LOUDNESS / MOST_GAIN, gain: MOST_GAIN }
    }

    fn level(&mut self, chunk: &mut [f32], peak: f32) {
        self.loudest = peak.max(self.loudest * LOUDNESS_FADE);
        let from = self.gain;
        self.gain = (LOUDNESS / self.loudest).min(MOST_GAIN);
        let step = (self.gain - from) / chunk.len() as f32;
        for (i, sample) in chunk.iter_mut().enumerate() {
            *sample *= from + step * i as f32;
        }
    }

    fn hear(&mut self, chunk: &mut [f32]) -> bool {
        let peak = chunk.iter().fold(0f32, |most, s| most.max(s.abs()));
        self.quiet = if peak > QUIET { 0 } else { self.quiet + 1 };
        self.level(chunk, peak);
        if self.quiet > QUIET_CHUNKS {
            self.before.extend_from_slice(chunk);
            let extra = self.before.len().saturating_sub(CHUNK * KEPT_CHUNKS);
            self.before.drain(..extra);
            return false;
        }
        if !self.before.is_empty() {
            self.spotter.feed(&self.before);
            self.before.clear();
        }
        self.spotter.feed(chunk);
        self.spotter.heard()
    }
}

#[repr(C)]
struct SpotterConfig {
    sample_rate: i32,
    feature_dim: i32,
    encoder: *const c_char,
    decoder: *const c_char,
    joiner: *const c_char,
    paraformer: [*const c_char; 2],
    zipformer2_ctc: *const c_char,
    tokens: *const c_char,
    num_threads: i32,
    provider: *const c_char,
    debug: i32,
    model_type: *const c_char,
    modeling_unit: *const c_char,
    bpe_vocab: *const c_char,
    tokens_buf: *const c_char,
    tokens_buf_size: i32,
    nemo_ctc: *const c_char,
    t_one_ctc: *const c_char,
    kaldi: *const c_char,
    max_active_paths: i32,
    num_trailing_blanks: i32,
    keywords_score: f32,
    keywords_threshold: f32,
    keywords_file: *const c_char,
    keywords_buf: *const c_char,
    keywords_buf_size: i32,
}

type Handle = *const c_void;

struct Spotter {
    spotter: Handle,
    streams: [Handle; LISTENERS],
    accept: unsafe extern "C" fn(Handle, i32, *const f32, i32),
    ready: unsafe extern "C" fn(Handle, Handle) -> i32,
    decode: unsafe extern "C" fn(Handle, Handle),
    result: unsafe extern "C" fn(Handle, Handle) -> *const *const c_char,
    free_result: unsafe extern "C" fn(*const *const c_char),
    reset: unsafe extern "C" fn(Handle, Handle),
}

unsafe fn function<F: Copy>(library: HMODULE, name: &std::ffi::CStr) -> Result<F> {
    unsafe {
        let found = GetProcAddress(library, PCSTR(name.as_ptr().cast())).with_context(|| format!("voice recognition is missing {name:?}"))?;
        Ok(std::mem::transmute_copy(&found))
    }
}

impl Spotter {
    fn open(tools: &VoiceTools, phrase: &str) -> Result<Spotter> {
        let vocabulary = pieces(&std::fs::read(&tools.vocabulary)?);
        let spellings = spell(phrase, &vocabulary);
        if spellings.is_empty() {
            bail!("Only English words can be used, so \u{201c}{phrase}\u{201d} can't be recognized.");
        }
        let keywords: String = spellings.iter().enumerate().map(|(i, sounds)| format!("{sounds} @phrase{i}\n")).collect();
        let strictness = if phrase.contains(' ') { SEVERAL_WORDS } else { ONE_WORD };
        let tokens = std::fs::read(&tools.tokens)?;
        let text = |p: &Path| CString::new(p.to_string_lossy().as_bytes());
        let (encoder, decoder, joiner) = (text(&tools.encoder)?, text(&tools.decoder)?, text(&tools.joiner)?);
        unsafe {
            let library = LoadLibraryExW(&HSTRING::from(tools.library.as_os_str()), None, LOAD_WITH_ALTERED_SEARCH_PATH).context("Voice recognition doesn't run on this PC")?;
            let create: unsafe extern "C" fn(*const SpotterConfig) -> Handle = function(library, c"SherpaOnnxCreateKeywordSpotter")?;
            let stream: unsafe extern "C" fn(Handle) -> Handle = function(library, c"SherpaOnnxCreateKeywordStream")?;
            let config = SpotterConfig {
                sample_rate: RATE as i32,
                feature_dim: 80,
                encoder: encoder.as_ptr(),
                decoder: decoder.as_ptr(),
                joiner: joiner.as_ptr(),
                num_threads: 1,
                provider: c"cpu".as_ptr(),
                tokens_buf: tokens.as_ptr().cast(),
                tokens_buf_size: tokens.len() as i32,
                max_active_paths: PATHS,
                num_trailing_blanks: strictness.trailing_blanks,
                keywords_score: strictness.boost,
                keywords_threshold: strictness.certainty,
                keywords_buf: keywords.as_ptr().cast(),
                keywords_buf_size: keywords.len() as i32,
                ..std::mem::zeroed()
            };
            let spotter = create(&config);
            if spotter.is_null() {
                bail!("Voice recognition doesn't run on this PC");
            }
            let accept: unsafe extern "C" fn(Handle, i32, *const f32, i32) = function(library, c"SherpaOnnxOnlineStreamAcceptWaveform")?;
            let streams: [Handle; LISTENERS] = std::array::from_fn(|_| stream(spotter));
            for (i, stream) in streams.iter().enumerate() {
                let lag = vec![0f32; i * SECOND_LISTENER_LAG];
                accept(*stream, RATE as i32, lag.as_ptr(), lag.len() as i32);
            }
            Ok(Spotter {
                spotter,
                streams,
                accept,
                ready: function(library, c"SherpaOnnxIsKeywordStreamReady")?,
                decode: function(library, c"SherpaOnnxDecodeKeywordStream")?,
                result: function(library, c"SherpaOnnxGetKeywordResult")?,
                free_result: function(library, c"SherpaOnnxDestroyKeywordResult")?,
                reset: function(library, c"SherpaOnnxResetKeywordStream")?,
            })
        }
    }

    fn feed(&mut self, samples: &[f32]) {
        for stream in self.streams {
            unsafe { (self.accept)(stream, RATE as i32, samples.as_ptr(), samples.len() as i32) }
        }
    }

    fn heard(&mut self) -> bool {
        self.streams.iter().fold(false, |found, stream| unsafe { self.heard_on(*stream) } || found)
    }

    unsafe fn heard_on(&self, stream: Handle) -> bool {
        let mut found = false;
        unsafe {
            while (self.ready)(self.spotter, stream) != 0 {
                (self.decode)(self.spotter, stream);
                let result = (self.result)(self.spotter, stream);
                if !result.is_null() {
                    if !(*result).is_null() && **result != 0 {
                        found = true;
                        (self.reset)(self.spotter, stream);
                    }
                    (self.free_result)(result);
                }
            }
        }
        found
    }
}

fn pieces(model: &[u8]) -> Vec<(String, f32)> {
    fn number(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(value);
            }
        }
        None
    }
    fn field<'a>(bytes: &mut &'a [u8]) -> Option<(u64, u64, &'a [u8])> {
        let key = number(bytes)?;
        let (value, length) = match key & 7 {
            0 => (number(bytes)?, 0),
            1 => (0, 8),
            2 => (0, number(bytes)? as usize),
            5 => (0, 4),
            _ => return None,
        };
        let data = bytes.get(..length)?;
        *bytes = &bytes[length..];
        Some((key >> 3, value, data))
    }
    const PIECE: u64 = 1;
    const NORMAL: u64 = 1;
    let mut found = Vec::new();
    let mut rest = model;
    while let Some((id, _, mut piece)) = field(&mut rest) {
        if id != PIECE {
            continue;
        }
        let (mut text, mut score, mut kind) = (String::new(), 0.0, NORMAL);
        while let Some((id, value, data)) = field(&mut piece) {
            match id {
                1 => text = String::from_utf8_lossy(data).into_owned(),
                2 => score = data.try_into().map(f32::from_le_bytes).unwrap_or_default(),
                3 => kind = value,
                _ => {}
            }
        }
        if kind == NORMAL {
            found.push((text, score));
        }
    }
    found
}

fn spell(phrase: &str, vocabulary: &[(String, f32)]) -> Vec<String> {
    let text: String = phrase.to_uppercase().split_whitespace().map(|word| format!("\u{2581}{word}")).collect();
    let mut best: Vec<Vec<(f32, Vec<&str>)>> = vec![Vec::new(); text.len() + 1];
    best[0].push((0.0, Vec::new()));
    for start in 0..text.len() {
        let so_far = std::mem::take(&mut best[start]);
        for (piece, score) in vocabulary.iter().filter(|(p, _)| !p.is_empty() && text.as_bytes()[start..].starts_with(p.as_bytes())) {
            let end = &mut best[start + piece.len()];
            end.extend(so_far.iter().map(|(total, sounds)| (total + score, sounds.iter().copied().chain([piece.as_str()]).collect())));
            end.sort_by(|a, b| b.0.total_cmp(&a.0));
            end.truncate(SPELLINGS);
        }
    }
    best.pop().unwrap_or_default().into_iter().filter(|(_, sounds)| !sounds.is_empty()).map(|(_, sounds)| sounds.join(" ")).collect()
}

struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn pcm() -> WAVEFORMATEX {
    WAVEFORMATEX { wFormatTag: 1, nChannels: 1, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * 2, nBlockAlign: 2, wBitsPerSample: 16, cbSize: 0 }
}

struct Microphone {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    ready: Event,
    spare: Vec<f32>,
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
            let ready = Event(CreateEventW(None, false, false, None)?);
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
                let frames_read = frames as usize;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    self.spare.resize(self.spare.len() + frames_read, 0.0);
                } else {
                    self.spare.extend(std::slice::from_raw_parts(data as *const i16, frames_read).iter().map(|s| f32::from(*s) / 32768.0));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }

    fn fill(&mut self, out: &mut [f32]) -> Result<()> {
        while self.spare.len() < out.len() {
            if unsafe { WaitForSingleObject(self.ready.0, 2000) } != WAIT_OBJECT_0 && unsafe { self.client.GetCurrentPadding() }.is_err() {
                bail!("The microphone stopped.");
            }
            self.drain().context("The microphone stopped.")?;
        }
        out.copy_from_slice(&self.spare[..out.len()]);
        self.spare.drain(..out.len());
        Ok(())
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}
