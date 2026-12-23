use std::io::{BufReader, Read};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use switchboard_media::TrackRole;
use switchboard_media::speech::{SPEECH_RATE, SpeechAudio, WavWriter};
use switchboard_project::{CaptionLine, CaptionWord, Speaker, caption_lines, uuid};

use crate::packs::CaptionTools;
use crate::ui::task::Job;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
const QUIET_PEAK: f32 = 0.01;
const SHORTEST_MS: i64 = 300;
const WORD_BASE_MS: i64 = 400;
const WORD_CHAR_MS: i64 = 120;
const CROWDED_MS: i64 = 60;
const FILES_PER_RUN: usize = 40;
const READ_MS: i64 = 300_000;
const WORK_PREFIX: &str = "captions-";
const WORK_LOCK: &str = "in-use";

pub const LANGUAGES: [(&str, &str); 19] = [
    ("auto", "Detect automatically"),
    ("en", "English"),
    ("ar", "Arabic"),
    ("zh", "Chinese"),
    ("cs", "Czech"),
    ("nl", "Dutch"),
    ("fr", "French"),
    ("de", "German"),
    ("hi", "Hindi"),
    ("id", "Indonesian"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("ru", "Russian"),
    ("es", "Spanish"),
    ("sv", "Swedish"),
    ("tr", "Turkish"),
];

pub fn windows_language() -> String {
    use windows::Win32::Globalization::GetUserDefaultLocaleName;
    let mut name = [0u16; 85];
    let written = unsafe { GetUserDefaultLocaleName(&mut name) }.max(1) as usize - 1;
    let name = String::from_utf16_lossy(&name[..written]);
    let code = name.split('-').next().unwrap_or_default();
    LANGUAGES.iter().find(|l| l.0 == code).map_or("auto", |l| l.0).to_string()
}

#[derive(Clone, Debug)]
pub struct Part {
    pub id: String,
    pub path: PathBuf,
    pub from_ms: i64,
    pub to_ms: i64,
    pub tracks: Vec<(usize, Option<Speaker>)>,
}

#[derive(Clone, Debug)]
pub struct Transcript {
    pub id: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub lines: Vec<CaptionLine>,
}

pub fn speaker(role: Option<TrackRole>) -> Option<Speaker> {
    match role {
        Some(TrackRole::Microphone) => Some(Speaker::You),
        Some(TrackRole::Chat) => Some(Speaker::Friends),
        _ => None,
    }
}

struct Work {
    dir: PathBuf,
    lock: Option<std::fs::File>,
}

impl Work {
    fn new() -> Result<Work> {
        let dir = crate::packs::dir().join(format!("{WORK_PREFIX}{}", uuid()));
        std::fs::create_dir_all(&dir).context("couldn't create a work folder")?;
        let lock = dir.join(WORK_LOCK);
        std::fs::write(&lock, []).context("couldn't create a work folder")?;
        Ok(Work { lock: crate::ui::library::hold(&lock), dir })
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        self.lock = None;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn sweep() {
    let Ok(folders) = std::fs::read_dir(crate::packs::dir()) else { return };
    for f in folders.flatten().filter(|f| f.file_name().to_string_lossy().starts_with(WORK_PREFIX)) {
        let lock = f.path().join(WORK_LOCK);
        if !lock.exists() || std::fs::remove_file(&lock).is_ok() {
            let _ = std::fs::remove_dir_all(f.path());
        }
    }
}

struct Piece {
    part: usize,
    speaker: Option<Speaker>,
    base: PathBuf,
}

pub fn run(parts: &[Part], language: &str, job: &Job) -> Result<Vec<Transcript>> {
    job.stage("Getting ready\u{2026}", None);
    let size = crate::packs::caption_download_mb().unwrap_or(0);
    let tools = crate::packs::caption_tools(job.cancel(), &|f| job.stage(format!("Downloading speech recognition ({size} MB)"), Some(f)))?;
    job.stage("Reading the sound\u{2026}", None);
    let work = Work::new()?;
    let mut pieces = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        if part.to_ms - part.from_ms < SHORTEST_MS {
            continue;
        }
        let audio = SpeechAudio::open(&part.path)?;
        for (track, speaker) in &part.tracks {
            job.check()?;
            let base = work.dir.join(pieces.len().to_string());
            if write_voice(&audio, *track, part, &base.with_extension("wav"), job)? {
                pieces.push(Piece { part: i, speaker: *speaker, base });
            }
        }
    }
    job.stage("Writing captions", Some(0.0));
    let total = pieces.len();
    for (n, batch) in pieces.chunks(FILES_PER_RUN).enumerate() {
        recognize(&tools, batch, language, &|done| job.stage("Writing captions", Some((n * FILES_PER_RUN) as f32 / total as f32 + done / total as f32)), job)?;
    }
    let mut transcripts: Vec<Transcript> =
        parts.iter().map(|p| Transcript { id: p.id.clone(), from_ms: p.from_ms, to_ms: p.to_ms, lines: Vec::new() }).collect();
    for piece in &pieces {
        let part = &parts[piece.part];
        let words = words(&piece.base.with_extension("json"), part.from_ms, part.to_ms)?;
        transcripts[piece.part].lines.extend(caption_lines(words, piece.speaker));
    }
    for t in &mut transcripts {
        t.lines.sort_by_key(CaptionLine::start_ms);
    }
    Ok(transcripts)
}

fn write_voice(audio: &SpeechAudio, track: usize, part: &Part, wav: &Path, job: &Job) -> Result<bool> {
    let mut out = WavWriter::create(wav)?;
    let (mut heard, mut written, mut from) = (false, 0, part.from_ms);
    while from < part.to_ms {
        job.check()?;
        let to = (from + READ_MS).min(part.to_ms);
        let samples = audio.read(track, from as f64, to as f64, job.cancel())?;
        heard |= samples.iter().any(|s| s.abs() >= QUIET_PEAK);
        out.write(&samples)?;
        written += samples.len();
        from = to;
    }
    let shortest = SPEECH_RATE as usize * 11 / 10;
    out.write(&vec![0.0; shortest.saturating_sub(written)])?;
    out.finish()?;
    Ok(heard)
}

fn inside(path: &Path) -> &Path {
    path.strip_prefix(crate::packs::dir()).unwrap_or(path)
}

fn recognize(tools: &CaptionTools, pieces: &[Piece], language: &str, progress: &dyn Fn(f32), job: &Job) -> Result<()> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get() / 2).clamp(2, 12);
    let mut cmd = Command::new(&tools.program);
    cmd.current_dir(crate::packs::dir());
    cmd.arg("-m").arg(inside(&tools.words)).args(["--vad", "-vm"]).arg(inside(&tools.voices));
    cmd.args(["-t", &threads.to_string(), "-l", language, "-ml", "1", "-sow", "-sns", "-oj", "-np", "-pp"]);
    for p in pieces {
        cmd.arg("-f").arg(inside(&p.base.with_extension("wav"))).arg("-of").arg(inside(&p.base));
    }
    cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = cmd.spawn().context("couldn't start speech recognition")?;
    crate::media_client::tie_to_window(child.as_raw_handle());
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("speech recognition has no output"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut tail = String::new();
        let mut line = Vec::new();
        for byte in BufReader::new(stderr).bytes().map_while(|b| b.ok()) {
            if byte != b'\n' && byte != b'\r' {
                line.push(byte);
                continue;
            }
            let text = String::from_utf8_lossy(&line).trim().to_string();
            line.clear();
            match text.rsplit_once("progress =").and_then(|(_, p)| p.trim().trim_end_matches('%').parse::<f32>().ok()) {
                Some(percent) => {
                    let _ = tx.send(percent / 100.0);
                }
                None if !text.is_empty() => tail = text,
                None => {}
            }
        }
        tail
    });
    let status = loop {
        if job.cancel().load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            bail!("cancelled");
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(fraction) => {
                let written = pieces.iter().filter(|p| p.base.with_extension("json").is_file()).count();
                progress((written as f32 + if fraction < 1.0 { fraction } else { 0.0 }).min(pieces.len() as f32));
            }
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(Duration::from_millis(20)),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if let Some(status) = child.try_wait().context("speech recognition stopped answering")? {
            break status;
        }
    };
    let tail = reader.join().unwrap_or_default();
    if !status.success() {
        switchboard_log::log!("captions: speech recognition exited with {status}: {tail}");
        bail!("speech recognition stopped ({status})");
    }
    Ok(())
}

#[derive(Deserialize)]
struct Output {
    transcription: Vec<Token>,
}

#[derive(Deserialize)]
struct Token {
    offsets: Offsets,
    text: String,
}

#[derive(Deserialize)]
struct Offsets {
    from: i64,
    to: i64,
}

fn spread_crowded(words: &mut [CaptionWord]) {
    let mut first = 0;
    while first < words.len() {
        let mut last = first;
        while last + 1 < words.len() && words[last + 1].start_ms - words[last].start_ms < CROWDED_MS {
            last += 1;
        }
        if last > first {
            let group = &mut words[first..=last];
            let start = group[0].start_ms;
            let end = group.iter().map(|w| w.end_ms).max().unwrap_or(start).max(start + group.len() as i64);
            let letters: i64 = group.iter().map(|w| w.text.chars().count() as i64 + 1).sum();
            let mut before = 0;
            for w in group {
                w.start_ms = start + (end - start) * before / letters;
                before += w.text.chars().count() as i64 + 1;
                w.end_ms = start + (end - start) * before / letters;
            }
        }
        first = last + 1;
    }
}

fn unspaced(c: char) -> bool {
    matches!(c as u32, 0x0E00..=0x0EFF | 0x2E80..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

const LONGEST_ASIDE: usize = 24;

fn words(json: &Path, from_ms: i64, to_ms: i64) -> Result<Vec<CaptionWord>> {
    let Ok(bytes) = std::fs::read(json) else { return Ok(Vec::new()) };
    let output: Output = serde_json::from_str(&String::from_utf8_lossy(&bytes)).context("couldn't read the recognized words")?;
    let mut words: Vec<CaptionWord> = Vec::new();
    let mut aside: Option<char> = None;
    for (i, token) in output.transcription.iter().enumerate() {
        let text = token.text.trim();
        if let Some(close) = aside {
            if text.contains(close) {
                aside = None;
            }
            continue;
        }
        let opened = text.chars().next().and_then(|c| match c {
            '[' => Some(']'),
            '(' => Some(')'),
            '*' => Some('*'),
            _ => None,
        });
        if let Some(close) = opened {
            let closed = text.chars().skip(1).any(|c| c == close);
            if closed || output.transcription.iter().skip(i + 1).take(LONGEST_ASIDE).any(|t| t.text.contains(close)) {
                aside = (!closed).then_some(close);
                continue;
            }
        }
        let text: String = text.chars().filter(|c| !matches!(c, '\u{266a}' | '\u{266b}' | '\u{fffd}' | '[' | ']' | '(' | ')' | '*')).collect();
        if text.is_empty() {
            continue;
        }
        let start_ms = (from_ms + token.offsets.from).min(to_ms - 1).max(from_ms);
        let end_ms = (from_ms + token.offsets.to).clamp(start_ms + 1, to_ms.max(start_ms + 1));
        let glued = !token.text.starts_with(' ') && !text.chars().next().is_some_and(unspaced);
        let punctuation = text.chars().all(|c| !c.is_alphanumeric());
        match words.last_mut() {
            Some(w) if glued || punctuation => {
                w.text.push_str(&text);
                w.end_ms = w.end_ms.max(end_ms);
            }
            _ if punctuation => {}
            _ => words.push(CaptionWord { start_ms, end_ms, text }),
        }
    }
    spread_crowded(&mut words);
    for i in 0..words.len() {
        let next = words.get(i + 1).map_or(i64::MAX, |w| w.start_ms);
        let w = &mut words[i];
        let longest = WORD_BASE_MS + WORD_CHAR_MS * w.text.chars().count() as i64;
        w.end_ms = w.end_ms.min(w.start_ms + longest).min(next).max(w.start_ms + 1);
    }
    Ok(words)
}
