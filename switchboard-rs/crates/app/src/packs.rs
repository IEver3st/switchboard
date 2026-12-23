use std::io::{BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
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
const PHRASE_ENGINE: Download = Download {
    name: "sherpa-onnx-2.0.4.tar.bz2",
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-win-x64-shared-MT-MinSizeRel-no-tts-lib.tar.bz2",
    bytes: 7_168_064,
    sha256: "b4bd82e3e7aa3ea41e1f2f086fbcf6bc0189dbef86e7fd1cfc813c90e434e302",
};
const PHRASE_MODEL: Download = Download {
    name: "kws-zipformer-gigaspeech-3.3m.tar.bz2",
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2",
    bytes: 17_626_723,
    sha256: "f170013b4716e41b62b9bfd809687c207cef798ef9bc6534d524e17af9b6561a",
};
const PHRASES_DIR: &str = "phrases-2.0.4";
const PHRASE_ENGINE_FILES: [&str; 2] = ["sherpa-onnx-c-api.dll", "onnxruntime.dll"];
const PHRASE_MODEL_FILES: [&str; 5] = [
    "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
    "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
    "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
    "tokens.txt",
    "bpe.model",
];
const WHISPER_DIR: &str = "whisper-1.9.2";
const WHISPER_FILES: [&str; 5] = ["whisper-cli.exe", "whisper.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu-*.dll"];

pub struct CaptionTools {
    pub program: PathBuf,
    pub words: PathBuf,
    pub voices: PathBuf,
}

pub struct VoiceTools {
    pub library: PathBuf,
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub joiner: PathBuf,
    pub tokens: PathBuf,
    pub vocabulary: PathBuf,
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

pub fn voice_tools_ready() -> Option<VoiceTools> {
    let dir = dir().join(PHRASES_DIR);
    let [library, runtime] = PHRASE_ENGINE_FILES.map(|f| dir.join(f));
    let [encoder, decoder, joiner, tokens, vocabulary] = PHRASE_MODEL_FILES.map(|f| dir.join(f));
    let tools = VoiceTools { library, encoder, decoder, joiner, tokens, vocabulary };
    [&runtime, &tools.library, &tools.encoder, &tools.decoder, &tools.joiner, &tools.tokens, &tools.vocabulary].iter().all(|f| f.is_file()).then_some(tools)
}

pub fn voice_download_mb() -> Option<u64> {
    voice_tools_ready().is_none().then(|| (PHRASE_ENGINE.bytes + PHRASE_MODEL.bytes).div_ceil(1_000_000))
}

pub fn voice_tools(cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<VoiceTools> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tools) = voice_tools_ready() {
        return Ok(tools);
    }
    let staging = dir().join(format!("{PHRASES_DIR}.{}.part", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).with_context(|| format!("couldn't create {}", staging.display()))?;
    let result = fetch_voice_tools(&staging, cancel, progress);
    let _ = std::fs::remove_dir_all(&staging);
    result?;
    voice_tools_ready().context("the voice recognition files are incomplete")
}

fn fetch_voice_tools(staging: &Path, cancel: &AtomicBool, progress: &dyn Fn(f32)) -> Result<()> {
    let total = (PHRASE_ENGINE.bytes + PHRASE_MODEL.bytes) as f32;
    let mut before = 0;
    for (d, wanted) in [(&PHRASE_ENGINE, &PHRASE_ENGINE_FILES[..]), (&PHRASE_MODEL, &PHRASE_MODEL_FILES[..])] {
        fetch(d, cancel, &|done| progress((before + done) as f32 / total))?;
        let archive = dir().join(d.name);
        let unpacked = unpack_tar_bz2(&archive, wanted, staging);
        let _ = std::fs::remove_file(&archive);
        unpacked?;
        before += d.bytes;
    }
    let ready = dir().join(PHRASES_DIR);
    let _ = std::fs::remove_dir_all(&ready);
    std::fs::rename(staging, ready).context("couldn't move voice recognition into place")
}

fn unpack_tar_bz2(archive: &Path, wanted: &[&str], into: &Path) -> Result<()> {
    const BLOCK: u64 = 512;
    let mut tar = bzip2::read::MultiBzDecoder::new(BufReader::new(std::fs::File::open(archive)?));
    let mut left = wanted.len();
    let mut long_name: Option<String> = None;
    while left > 0 {
        let mut header = [0u8; BLOCK as usize];
        tar.read_exact(&mut header).context("the download is missing files")?;
        let text = |range: std::ops::Range<usize>| String::from_utf8_lossy(&header[range]).trim_matches(['\0', ' ']).to_string();
        if header[0] == 0 {
            bail!("the download is missing files");
        }
        let size = u64::from_str_radix(&text(124..136), 8).context("the download is damaged")?;
        let mut body = tar.by_ref().take(size.next_multiple_of(BLOCK));
        if matches!(header[156], b'L' | b'x') {
            let mut value = String::new();
            body.read_to_string(&mut value).context("the download is damaged")?;
            let value = value.trim_end_matches('\0');
            let name = if header[156] == b'L' { Some(value) } else { value.lines().find_map(|l| l.split_once(" path=")).map(|(_, p)| p) };
            long_name = name.map(str::to_string);
            continue;
        }
        let name = long_name.take().unwrap_or_else(|| text(0..100));
        let file = name.rsplit('/').next().unwrap_or_default();
        if wanted.contains(&file) {
            let mut out = std::fs::File::create(into.join(file)).context("couldn't unpack the download")?;
            std::io::copy(&mut body.by_ref().take(size), &mut out).context("couldn't unpack the download")?;
            out.sync_all()?;
            left -= 1;
        }
        std::io::copy(&mut body, &mut std::io::sink()).context("couldn't unpack the download")?;
    }
    Ok(())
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
