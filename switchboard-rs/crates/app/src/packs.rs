use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, bail};

use crate::update::{Sha256, http_stream};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct Download {
    name: &'static str,
    url: &'static str,
    bytes: u64,
    sha256: &'static str,
}

const SOUNDS: Download = Download {
    name: "yamnet.fp16.onnx",
    url: "https://huggingface.co/audiojs/yamnet/resolve/32997c946aaca3ebca95148c657838b28fe0d794/yamnet.fp16.onnx",
    bytes: 7_495_175,
    sha256: "0a1f3b050ebfdfa651e78fb12714c3c1fe750ceebd58529818a1ddddec515688",
};
const WORDS: Download = Download {
    name: "ggml-small-q5_1.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-small-q5_1.bin",
    bytes: 190_085_487,
    sha256: "ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
};
const VOICES: Download = Download {
    name: "ggml-silero-v6.2.0.bin",
    url: "https://huggingface.co/ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b/ggml-silero-v6.2.0.bin",
    bytes: 885_098,
    sha256: "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
};
const WHISPER: Download = Download {
    name: "whisper-1.9.2.zip",
    url: "https://github.com/ggml-org/whisper.cpp/releases/download/v1.9.2/whisper-bin-x64.zip",
    bytes: 8_194_445,
    sha256: "49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a",
};
const WHISPER_DIR: &str = "whisper-1.9.2";
const WHISPER_FILES: [&str; 5] = ["whisper-cli.exe", "whisper.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu-*.dll"];

pub struct CaptionTools {
    pub program: PathBuf,
    pub words: PathBuf,
    pub voices: PathBuf,
}

pub fn dir() -> PathBuf {
    crate::settings::data_dir().join("Speech")
}

fn present(d: &Download) -> bool {
    std::fs::metadata(dir().join(d.name)).is_ok_and(|m| m.len() == d.bytes)
}

fn whisper() -> PathBuf {
    dir().join(WHISPER_DIR).join(WHISPER_FILES[0])
}

fn missing_caption_bytes() -> u64 {
    let models: u64 = [&WORDS, &VOICES].into_iter().filter(|d| !present(d)).map(|d| d.bytes).sum();
    models + if whisper().is_file() { 0 } else { WHISPER.bytes }
}

pub fn caption_download_mb() -> Option<u64> {
    let bytes = missing_caption_bytes();
    (bytes > 0).then(|| bytes.div_ceil(1_000_000))
}

pub fn sound_model(cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<PathBuf> {
    if !present(&SOUNDS) {
        fetch(&SOUNDS, cancel, &|done| progress(done as f32 / SOUNDS.bytes as f32))?;
    }
    Ok(dir().join(SOUNDS.name))
}

pub fn caption_tools(cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<CaptionTools> {
    let total = missing_caption_bytes().max(1) as f32;
    let mut before = 0;
    if !whisper().is_file() {
        fetch(&WHISPER, cancel, &|done| progress(done as f32 / total))?;
        let zip = dir().join(WHISPER.name);
        let unpacked = unpack(&zip);
        let _ = std::fs::remove_file(&zip);
        unpacked?;
        before += WHISPER.bytes;
    }
    for d in [&VOICES, &WORDS] {
        if !present(d) {
            fetch(d, cancel, &|done| progress((before + done) as f32 / total))?;
            before += d.bytes;
        }
    }
    Ok(CaptionTools { program: whisper(), words: dir().join(WORDS.name), voices: dir().join(VOICES.name) })
}

fn fetch(d: &Download, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
    std::fs::create_dir_all(dir()).with_context(|| format!("couldn't create {}", dir().display()))?;
    let part = dir().join(format!("{}.{}.part", d.name, std::process::id()));
    let result = receive(d, &part, cancel, progress).and_then(|()| std::fs::rename(&part, dir().join(d.name)).context("couldn't move the download into place"));
    if let Err(e) = &result {
        let _ = std::fs::remove_file(&part);
        switchboard_log::log!("speech: {} failed: {e:#}", d.name);
    }
    result
}

fn receive(d: &Download, part: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<()> {
    let mut file = std::fs::File::create(part).context("couldn't create the download file")?;
    let mut hash = Sha256::new()?;
    let got = http_stream(d.url, "application/octet-stream", Some(cancel), &mut |chunk, done, _| {
        file.write_all(chunk).context("couldn't write the download")?;
        hash.update(chunk)?;
        progress(done);
        Ok(())
    })?;
    file.sync_all()?;
    if got != d.bytes {
        bail!("the download is {got} bytes, expected {}", d.bytes);
    }
    if hash.hex()? != d.sha256 {
        bail!("the download doesn't match its published checksum");
    }
    Ok(())
}

fn unpack(zip: &Path) -> Result<()> {
    let staging = dir().join(format!("{WHISPER_DIR}.{}.part", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let result = unpack_into(zip, &staging).and_then(|()| {
        let ready = dir().join(WHISPER_DIR);
        let _ = std::fs::remove_dir_all(&ready);
        std::fs::rename(staging.join("Release"), ready).context("couldn't move the speech tools into place")
    });
    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn unpack_into(zip: &Path, staging: &Path) -> Result<()> {
    let tar = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join(r"System32\tar.exe");
    let mut cmd = Command::new(tar);
    cmd.arg("-xf").arg(zip).arg("-C").arg(staging);
    for f in WHISPER_FILES {
        cmd.arg("--include").arg(format!("Release/{f}"));
    }
    let out = cmd.creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).output().context("couldn't run Windows' tar")?;
    if !out.status.success() {
        bail!("Windows couldn't unpack the download: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let runs = Command::new(staging.join("Release").join(WHISPER_FILES[0]))
        .arg("--help")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !runs {
        bail!("the speech tools don't run on this PC. Installing Microsoft's Visual C++ Redistributable (x64) usually fixes it");
    }
    Ok(())
}

pub fn sweep() {
    let Ok(files) = std::fs::read_dir(dir()) else { return };
    for path in files.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|x| x == "part") && crate::ui::library::untouched(p)) {
        let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
    }
}

pub fn remove() {
    let _ = std::fs::remove_dir_all(dir());
}
