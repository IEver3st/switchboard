use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::audio::SAMPLE_RATE;
use crate::clock::{HNS_PER_SECOND, hns_to_unix_ms, now_hns};
use crate::engine::{SavedClip, SessionTap, VIDEO_TS, aac_codec, to_90k, unique_clip_path};
use crate::mp4::{self, Sample};
use crate::ring::Packet;

const CUT_WRITING: &str = "cut-writing";
const CLIP_WRITING: &str = "clip-writing";
const UNREADABLE_SUFFIX: &str = "session-unreadable";
const LEFT_BY_AN_EARLIER_RUN: Duration = Duration::from_secs(60);
const COPY_INTERVAL: Duration = Duration::from_millis(500);
const AUDIO_SETTLE: Duration = Duration::from_millis(250);
const DISK_CHECK: Duration = Duration::from_secs(5);
const FREE_SPACE_FLOOR: u64 = 2 << 30;
const PACKETS_PER_CHUNK: usize = 128;
const PAUSE_HNS: i64 = HNS_PER_SECOND;
const AAC_FRAME: i64 = 1024;
const AAC_TOLERANCE: i64 = 640;
const SILENT_AAC: [u8; 9] = [0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80];
const REMEMBERED_RUNS: usize = 8;
const EARLY_MARK_HNS: i64 = 2 * HNS_PER_SECOND;
const FAT32_PART: u64 = 3_900_000_000;
const REWIND: u64 = 400;
const LARGEST_SAMPLE_COUNT: usize = 1 << 26;
const FILE_SHARE_READ: u32 = 1;
const SHARING_VIOLATION: i32 = 32;

const DATA_SUFFIX: &str = "session-writing";
const INDEX_SUFFIX: &str = "session-index";
const MAGIC: &[u8; 8] = b"SBSESS01";
const CHUNK: u8 = 1;
const MOMENT: u8 = 2;
const KEY_BIT: u32 = 1 << 31;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Moment {
    pub offset_ms: i64,
    pub kind: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionStatus {
    pub seconds: f64,
    pub bytes: u64,
    pub moments: u32,
    pub free_bytes: u64,
    pub recording: bool,
}

#[derive(Clone, Debug)]
pub struct FinishedSession {
    pub clip: SavedClip,
    pub game: String,
    pub moments: Vec<Moment>,
}

#[derive(Clone, Debug)]
pub enum SessionEnd {
    Part(FinishedSession),
    Ended { problem: Option<String> },
}

enum Command {
    Attach(SessionTap),
    Detach,
    Mark { at: i64, kind: String, label: String },
    Stop,
}

pub struct SessionRecorder {
    commands: mpsc::Sender<Command>,
    status: Arc<Mutex<SessionStatus>>,
    worker: Option<JoinHandle<()>>,
}

impl SessionRecorder {
    pub fn start(dir: &Path, game: &str, on_end: impl Fn(SessionEnd) + Send + 'static) -> Result<SessionRecorder> {
        std::fs::create_dir_all(dir).with_context(|| format!("can't open {}", dir.display()))?;
        let free = free_space(dir).unwrap_or(u64::MAX);
        ensure!(free > FREE_SPACE_FLOOR + (1 << 30), "the clips drive is almost full");
        let (commands, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(SessionStatus { free_bytes: free, ..Default::default() }));
        let mut worker = Worker {
            largest_part: largest_part(dir),
            dir: dir.to_path_buf(),
            game: game.to_string(),
            status: status.clone(),
            tap: None,
            part: None,
            earlier: (0.0, 0, 0),
            waiting: Vec::new(),
            on_end: Box::new(on_end),
        };
        let handle = std::thread::Builder::new().name("sb-session".into()).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run(rx)));
            let problem = match result {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(format!("{e:#}")),
                Err(_) => Some("the session recorder ran into an internal error".to_string()),
            };
            if let Some(p) = &problem {
                switchboard_log::log!("session: stopped early: {p}");
            }
            let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.finish_part())).is_ok_and(|r| r.is_ok());
            let problem = problem.or_else(|| (!finished).then(|| "the recording couldn't be completed; Switchboard tries again the next time it starts".into()));
            worker.set_status(false);
            (worker.on_end)(SessionEnd::Ended { problem });
        })?;
        Ok(SessionRecorder { commands, status, worker: Some(handle) })
    }

    pub fn attach(&self, tap: SessionTap) {
        let _ = self.commands.send(Command::Attach(tap));
    }

    pub fn detach(&self) {
        let _ = self.commands.send(Command::Detach);
    }

    pub fn mark(&self, kind: &str, label: &str, seconds_ago: f64) {
        let at = now_hns() - (seconds_ago * HNS_PER_SECOND as f64) as i64;
        let _ = self.commands.send(Command::Mark { at, kind: kind.into(), label: label.into() });
    }

    pub fn status(&self) -> SessionStatus {
        self.status.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn request_stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }
}

impl Drop for SessionRecorder {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

struct Attached {
    tap: SessionTap,
    video_at: Option<u64>,
    audio_at: Vec<u64>,
    held: Option<(Packet, Vec<u8>)>,
    fresh: bool,
    from_oldest: bool,
}

#[derive(Clone, Copy)]
struct Run {
    from: i64,
    until: i64,
    out: i64,
}

#[derive(PartialEq, Serialize, Deserialize)]
struct TrackHeader {
    name: String,
    codec: mp4::Codec,
    timescale: u32,
}

#[derive(Serialize, Deserialize)]
struct Header {
    game: String,
    started_unix_ms: u64,
    tracks: Vec<TrackHeader>,
}

struct Part {
    data: File,
    index: File,
    path: PathBuf,
    tracks: Vec<TrackHeader>,
    offset: u64,
    runs: Vec<Run>,
    out_end: i64,
    audio_out: Vec<i64>,
    moments: u32,
}

struct Worker {
    largest_part: u64,
    dir: PathBuf,
    game: String,
    status: Arc<Mutex<SessionStatus>>,
    tap: Option<Attached>,
    part: Option<Part>,
    earlier: (f64, u64, u32),
    waiting: Vec<(i64, String, String)>,
    on_end: Box<dyn Fn(SessionEnd) + Send>,
}

impl Worker {
    fn run(&mut self, commands: mpsc::Receiver<Command>) -> Result<()> {
        let mut disk_at = Instant::now();
        let mut behind = false;
        loop {
            let command = match &self.tap {
                Some(_) => match commands.recv_timeout(if behind { Duration::ZERO } else { COPY_INTERVAL }) {
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => Some(Command::Stop),
                    Ok(c) => Some(c),
                },
                None => Some(commands.recv().unwrap_or(Command::Stop)),
            };
            match command {
                Some(Command::Attach(tap)) => {
                    self.release()?;
                    self.tap = Some(Attached {
                        video_at: None,
                        audio_at: vec![0; tap.audio.len()],
                        held: None,
                        fresh: true,
                        from_oldest: self.part.is_some() || self.earlier.0 > 0.0,
                        tap,
                    });
                }
                Some(Command::Detach) => self.release()?,
                Some(Command::Mark { at, kind, label }) => self.waiting.push((at, kind, label)),
                Some(Command::Stop) => {
                    self.release()?;
                    return Ok(());
                }
                None => {}
            }
            behind = self.copy_for(COPY_INTERVAL)?;
            self.place_moments(false)?;
            self.set_status(true);
            if disk_at.elapsed() >= DISK_CHECK {
                disk_at = Instant::now();
                let free = free_space(&self.dir).unwrap_or(u64::MAX);
                self.status.lock().unwrap_or_else(PoisonError::into_inner).free_bytes = free;
                if free < FREE_SPACE_FLOOR {
                    let _ = self.release();
                    bail!("the clips drive is almost full");
                }
            }
        }
    }

    fn release(&mut self) -> Result<()> {
        if self.tap.is_none() {
            return Ok(());
        }
        std::thread::sleep(AUDIO_SETTLE);
        let end = self.tap.as_ref().map_or(0, |t| t.tap.video.next_index());
        while self.copy(false)? && self.tap.as_ref().is_some_and(|t| t.video_at.is_none_or(|at| at < end)) {}
        self.copy(true)?;
        self.tap = None;
        self.place_moments(true)
    }

    fn set_status(&self, recording: bool) {
        let (seconds, bytes, moments) = self.part.as_ref().map_or((0.0, 0, 0), |p| (p.out_end as f64 / HNS_PER_SECOND as f64, p.offset, p.moments));
        let mut s = self.status.lock().unwrap_or_else(PoisonError::into_inner);
        s.seconds = self.earlier.0 + seconds;
        s.bytes = self.earlier.1 + bytes;
        s.moments = self.earlier.2 + moments + self.waiting.len() as u32;
        s.recording = recording && self.tap.is_some() && self.part.is_some();
    }

    fn open_part(&mut self) -> Result<bool> {
        let Some(at) = &self.tap else { return Ok(false) };
        if !at.fresh {
            return Ok(true);
        }
        let Some(video) = at.tap.params.lock().unwrap().mp4_codec() else { return Ok(false) };
        let mut tracks = vec![TrackHeader { name: "Video".into(), codec: video, timescale: VIDEO_TS }];
        tracks.extend(at.tap.audio.iter().map(|(kind, _)| TrackHeader { name: kind.label().into(), codec: aac_codec(), timescale: SAMPLE_RATE }));
        if self.part.as_ref().is_some_and(|p| p.tracks != tracks) {
            self.finish_part()?;
        }
        if self.part.is_none() {
            self.part = Some(Part::create(&self.dir, &self.game, tracks)?);
        }
        if let Some(at) = &mut self.tap {
            at.fresh = false;
        }
        Ok(true)
    }

    fn copy_for(&mut self, budget: Duration) -> Result<bool> {
        let started = Instant::now();
        while self.copy(false)? {
            if started.elapsed() >= budget {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn roll_part(&mut self) -> Result<()> {
        if self.part.as_ref().is_none_or(|p| p.offset < self.largest_part) {
            return Ok(());
        }
        self.finish_part()?;
        let Some(at) = &mut self.tap else { return Ok(()) };
        let next = at.video_at.unwrap_or(0);
        let (first, packets, _pin) = at.tap.video.from_index(next.saturating_sub(REWIND), REWIND as usize);
        at.video_at = packets.iter().rposition(|p| p.key).map_or(Some(next), |k| Some(first + k as u64));
        at.audio_at.fill(0);
        at.held = None;
        at.fresh = true;
        Ok(())
    }

    fn copy(&mut self, last: bool) -> Result<bool> {
        if !last {
            self.roll_part()?;
        }
        if self.tap.as_ref().is_none_or(|t| t.tap.video.next_index() == 0) || !self.open_part()? {
            return Ok(false);
        }
        let (Some(at), Some(part)) = (&mut self.tap, &mut self.part) else { return Ok(false) };
        let more = part.copy_video(at, last)?;
        for i in 0..at.tap.audio.len() {
            while part.copy_audio(at, i)? {}
        }
        Ok(more)
    }

    fn place_moments(&mut self, all: bool) -> Result<()> {
        let Some(part) = &mut self.part else { return Ok(()) };
        for (at, kind, label) in std::mem::take(&mut self.waiting) {
            let reached = part.runs.last().is_some_and(|r| r.until >= at);
            if !reached && !all {
                self.waiting.push((at, kind, label));
                continue;
            }
            let Some(out) = part.place(at) else { continue };
            part.add_moment(&Moment { offset_ms: out / 10_000, kind, label })?;
        }
        Ok(())
    }

    fn finish_part(&mut self) -> Result<()> {
        self.place_moments(true)?;
        let Some(part) = self.part.take() else { return Ok(()) };
        self.earlier.0 += part.out_end as f64 / HNS_PER_SECOND as f64;
        self.earlier.1 += part.offset;
        self.earlier.2 += part.moments;
        let path = part.path.clone();
        drop(part);
        match finalize(&path) {
            Ok(Some(done)) => (self.on_end)(SessionEnd::Part(done)),
            Ok(None) => {}
            Err(e) => {
                switchboard_log::log!("session: couldn't complete {}: {e:#}", path.display());
                return Err(e);
            }
        }
        Ok(())
    }
}

fn exclusive() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.read(true).write(true).share_mode(FILE_SHARE_READ);
    o
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    path.with_extension(format!("mp4.{suffix}"))
}

fn as_tracks(headers: &[TrackHeader]) -> Vec<mp4::Track> {
    headers
        .iter()
        .map(|h| mp4::Track { name: h.name.clone(), codec: h.codec.clone(), timescale: h.timescale, samples: Vec::new(), start_offset: 0 })
        .collect()
}

fn mdat_header(payload: u64) -> [u8; 16] {
    let mut h = [0u8; 16];
    h[..4].copy_from_slice(&1u32.to_be_bytes());
    h[4..8].copy_from_slice(b"mdat");
    h[8..].copy_from_slice(&(payload + 16).to_be_bytes());
    h
}

impl Part {
    fn create(dir: &Path, game: &str, tracks: Vec<TrackHeader>) -> Result<Part> {
        let path = unique_clip_path(dir, game);
        let mut data = exclusive().create_new(true).open(with_suffix(&path, DATA_SUFFIX)).context("create the session file")?;
        let mut index = exclusive().create_new(true).open(with_suffix(&path, INDEX_SUFFIX)).context("create the session index")?;
        let ftyp = mp4::ftyp(&as_tracks(&tracks));
        data.write_all(&ftyp)?;
        data.write_all(&mdat_header(0))?;
        let header = Header { game: game.to_string(), started_unix_ms: hns_to_unix_ms(now_hns()), tracks };
        let json = serde_json::to_vec(&header)?;
        let mut head = MAGIC.to_vec();
        head.extend_from_slice(&(json.len() as u32).to_le_bytes());
        head.extend_from_slice(&json);
        index.write_all(&head)?;
        let audio = header.tracks.len() - 1;
        Ok(Part {
            data,
            index,
            path,
            tracks: header.tracks,
            offset: ftyp.len() as u64 + 16,
            runs: Vec::new(),
            out_end: 0,
            audio_out: vec![0; audio],
            moments: 0,
        })
    }

    fn append(&mut self, track: usize, bytes: &[u8], samples: &[Sample]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        self.data.write_all(bytes).context("write the session")?;
        let mut record = Vec::with_capacity(14 + samples.len() * 8);
        record.push(CHUNK);
        record.push(track as u8);
        record.extend_from_slice(&self.offset.to_le_bytes());
        record.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        for s in samples {
            record.extend_from_slice(&s.size.to_le_bytes());
            record.extend_from_slice(&(s.duration | if s.key { KEY_BIT } else { 0 }).to_le_bytes());
        }
        self.index.write_all(&record).context("write the session index")?;
        self.offset += bytes.len() as u64;
        Ok(())
    }

    fn add_moment(&mut self, m: &Moment) -> Result<()> {
        let json = serde_json::to_vec(m)?;
        let mut record = vec![MOMENT];
        record.extend_from_slice(&(json.len() as u32).to_le_bytes());
        record.extend_from_slice(&json);
        self.index.write_all(&record)?;
        self.moments += 1;
        Ok(())
    }

    fn place(&self, at: i64) -> Option<i64> {
        let run = self.runs.iter().rev().find(|r| at >= r.from).or_else(|| self.runs.first().filter(|r| at >= r.from - EARLY_MARK_HNS))?;
        Some(run.out + (at - run.from).clamp(0, run.until - run.from))
    }

    fn copy_video(&mut self, at: &mut Attached, last: bool) -> Result<bool> {
        let start = match at.video_at {
            Some(i) => i,
            None if at.from_oldest => 0,
            None => match at.tap.video.last_key_index() {
                Some(i) => i,
                None => return Ok(false),
            },
        };
        let (first, packets, _pin) = at.tap.video.from_index(start, PACKETS_PER_CHUNK);
        let more = packets.len() == PACKETS_PER_CHUNK;
        at.video_at = Some(first + packets.len() as u64);
        let skipped = first > start || at.held.is_none();
        let from_key = if skipped { packets.iter().position(|p| p.key).unwrap_or(packets.len()) } else { 0 };
        if first > start {
            switchboard_log::log!("session: {} video frames left the replay buffer before they were copied", first - start);
        }
        let mut reader = at.tap.video.reader();
        let mut bytes = Vec::new();
        let mut samples = Vec::new();
        let mut buf = Vec::new();
        for p in &packets[from_key..] {
            reader.read(p, &mut buf)?;
            if let Some((held, data)) = at.held.replace((*p, buf.clone())) {
                self.take_frame(&held, Some(p), &data, &mut bytes, &mut samples);
            }
        }
        if last && let Some((held, data)) = at.held.take() {
            self.take_frame(&held, None, &data, &mut bytes, &mut samples);
        }
        self.append(0, &bytes, &samples)?;
        Ok(more)
    }

    fn take_frame(&mut self, p: &Packet, next: Option<&Packet>, data: &[u8], bytes: &mut Vec<u8>, samples: &mut Vec<Sample>) {
        let length = next.map(|n| n.pts - p.pts).filter(|d| (1..=PAUSE_HNS).contains(d)).unwrap_or(p.dur);
        match self.runs.last_mut() {
            Some(r) if r.until == p.pts => r.until += length,
            _ => {
                self.runs.push(Run { from: p.pts, until: p.pts + length, out: self.out_end });
                if self.runs.len() > REMEMBERED_RUNS {
                    self.runs.remove(0);
                }
            }
        }
        let duration = to_90k(self.out_end + length) - to_90k(self.out_end);
        self.out_end += length;
        bytes.extend_from_slice(data);
        samples.push(Sample { size: p.len, duration: duration.max(1) as u32, key: p.key });
    }

    fn copy_audio(&mut self, at: &mut Attached, track: usize) -> Result<bool> {
        let Some(frontier) = self.runs.last().map(|r| r.until) else { return Ok(false) };
        let ring = &at.tap.audio[track].1;
        let (first, packets, _pin) = ring.from_index(at.audio_at[track], PACKETS_PER_CHUNK);
        let mut reader = ring.reader();
        let mut bytes = Vec::new();
        let mut samples = Vec::new();
        let mut buf = Vec::new();
        let mut taken = 0;
        let mut position = self.audio_out[track];
        for p in &packets {
            if p.pts >= frontier {
                break;
            }
            taken += 1;
            let Some(run) = self.runs.iter().rev().find(|r| p.pts >= r.from - p.dur / 2) else { continue };
            if p.pts >= run.until {
                continue;
            }
            let out = run.out + p.pts - run.from;
            let wanted = (out as i128 * SAMPLE_RATE as i128 / HNS_PER_SECOND as i128) as i64;
            let gap = wanted - position;
            if gap <= -AAC_TOLERANCE {
                continue;
            }
            if gap >= AAC_TOLERANCE {
                for _ in 0..(gap + AAC_FRAME / 2) / AAC_FRAME {
                    bytes.extend_from_slice(&SILENT_AAC);
                    samples.push(Sample { size: SILENT_AAC.len() as u32, duration: AAC_FRAME as u32, key: true });
                    position += AAC_FRAME;
                }
            }
            reader.read(p, &mut buf)?;
            bytes.extend_from_slice(&buf);
            samples.push(Sample { size: p.len, duration: AAC_FRAME as u32, key: true });
            position += AAC_FRAME;
        }
        at.audio_at[track] = first + taken;
        self.append(track + 1, &bytes, &samples)?;
        self.audio_out[track] = position;
        Ok(taken as usize == PACKETS_PER_CHUNK)
    }
}

struct Index {
    header: Header,
    tracks: Vec<mp4::Track>,
    offsets: Vec<Vec<(u64, usize)>>,
    moments: Vec<Moment>,
    end: u64,
}

fn read_index(raw: &[u8], data_len: u64) -> Result<Index> {
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = raw.get(at..at.checked_add(n)?)?;
        at += n;
        Some(s)
    };
    let u32_of = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    ensure!(take(8) == Some(MAGIC), "not a session index");
    let len = take(4).map(u32_of).ok_or_else(|| anyhow!("the session index is empty"))?;
    let header: Header = serde_json::from_slice(take(len as usize).ok_or_else(|| anyhow!("the session index is cut short"))?)?;
    let mut tracks = as_tracks(&header.tracks);
    ensure!(!tracks.is_empty() && tracks.iter().all(|t| t.timescale > 0), "the session index is damaged");
    let mut offsets: Vec<Vec<(u64, usize)>> = vec![Vec::new(); tracks.len()];
    let mut moments = Vec::new();
    let mut end = mp4::ftyp(&tracks).len() as u64 + 16;
    while let Some(tag) = take(1) {
        match tag[0] {
            CHUNK => {
                let Some(h) = take(13) else { break };
                let track = h[0] as usize;
                let offset = u64::from_le_bytes([h[1], h[2], h[3], h[4], h[5], h[6], h[7], h[8]]);
                let count = u32_of(&h[9..13]) as usize;
                let Some(body) = take(count * 8) else { break };
                let samples: Vec<Sample> = body
                    .chunks_exact(8)
                    .map(|s| {
                        let d = u32_of(&s[4..8]);
                        Sample { size: u32_of(&s[..4]), duration: d & !KEY_BIT, key: d & KEY_BIT != 0 }
                    })
                    .collect();
                let bytes: u64 = samples.iter().map(|s| s.size as u64).sum();
                if track >= tracks.len() || offset != end || offset + bytes > data_len {
                    break;
                }
                offsets[track].push((offset, count));
                tracks[track].samples.extend(samples);
                end = offset + bytes;
            }
            MOMENT => {
                let Some(body) = take(4).map(u32_of).and_then(|n| take(n as usize)) else { break };
                let Ok(m) = serde_json::from_slice(body) else { break };
                moments.push(m);
            }
            _ => break,
        }
    }
    Ok(Index { header, tracks, offsets, moments, end })
}

fn finalize(path: &Path) -> Result<Option<FinishedSession>> {
    let (data_path, index_path) = (with_suffix(path, DATA_SUFFIX), with_suffix(path, INDEX_SUFFIX));
    let mut data = exclusive().open(&data_path).context("open the session file")?;
    let index = read_index(&std::fs::read(&index_path)?, data.metadata()?.len())?;
    let video = &index.tracks[0];
    if video.samples.is_empty() {
        drop(data);
        let _ = std::fs::remove_file(&data_path);
        let _ = std::fs::remove_file(&index_path);
        return Ok(None);
    }
    let seconds = video.samples.iter().map(|s| s.duration as u64).sum::<u64>() as f64 / VIDEO_TS as f64;
    let header_end = mp4::ftyp(&index.tracks).len() as u64;
    let kept: Vec<usize> = (0..index.tracks.len()).filter(|&i| !index.tracks[i].samples.is_empty()).collect();
    let mut tracks = Vec::new();
    let mut offsets = Vec::new();
    for (i, (t, o)) in index.tracks.into_iter().zip(index.offsets).enumerate() {
        if kept.contains(&i) {
            tracks.push(t);
            offsets.push(o);
        }
    }
    data.set_len(index.end)?;
    data.seek(SeekFrom::Start(index.end))?;
    data.write_all(&mp4::moov(&tracks, &offsets, true)).context("write the session's index")?;
    data.seek(SeekFrom::Start(header_end))?;
    data.write_all(&mdat_header(index.end - header_end - 16))?;
    data.sync_all()?;
    let bytes = data.metadata()?.len();
    drop(data);
    let path = if path.exists() { unique_clip_path(path.parent().unwrap_or(Path::new(".")), &index.header.game) } else { path.to_path_buf() };
    std::fs::rename(&data_path, &path).context("name the session file")?;
    let _ = std::fs::remove_file(&index_path);
    Ok(Some(FinishedSession {
        clip: SavedClip {
            path,
            seconds: seconds as f32,
            bytes,
            started_unix_ms: index.header.started_unix_ms,
            cursor_track: None,
            cursor_error: None,
        },
        game: index.header.game,
        moments: index.moments,
    }))
}

#[derive(Default)]
pub struct Recovered {
    pub finished: Vec<FinishedSession>,
    pub failed: usize,
    pub unreadable: usize,
}

fn finished_before_its_index(path: &Path) -> Option<FinishedSession> {
    let bytes = std::fs::metadata(path).ok()?.len();
    let index = read_index(&std::fs::read(with_suffix(path, INDEX_SUFFIX)).ok()?, bytes).ok()?;
    let seconds = mp4::probe(path)?.seconds as f32;
    let recorded = index.tracks[0].samples.iter().map(|s| s.duration as u64).sum::<u64>() as f64 / VIDEO_TS as f64;
    if bytes <= index.end || (recorded - seconds as f64).abs() > 1.0 {
        return None;
    }
    Some(FinishedSession {
        clip: SavedClip { path: path.to_path_buf(), seconds, bytes, started_unix_ms: index.header.started_unix_ms, cursor_track: None, cursor_error: None },
        game: index.header.game,
        moments: index.moments,
    })
}

fn index_is_unreadable(path: &Path) -> bool {
    std::fs::read(with_suffix(path, INDEX_SUFFIX)).is_ok_and(|raw| read_index(&raw, u64::MAX).is_err())
}

pub fn recover(dir: &Path) -> Recovered {
    let mut recovered = Recovered::default();
    let Ok(entries) = std::fs::read_dir(dir) else { return recovered };
    let suffix = format!(".{INDEX_SUFFIX}");
    let unfinished = entries.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(&suffix)).map(|n| dir.join(n)));
    for path in unfinished {
        let (data, index) = (with_suffix(&path, DATA_SUFFIX), with_suffix(&path, INDEX_SUFFIX));
        if matches!(data.try_exists(), Ok(false)) {
            if exclusive().open(&index).is_err() {
                continue;
            }
            recovered.finished.extend(finished_before_its_index(&path));
            let _ = std::fs::remove_file(&index);
            continue;
        }
        let result = std::panic::catch_unwind(|| finalize(&path)).unwrap_or_else(|_| Err(anyhow!("an internal error stopped the recovery")));
        match result {
            Ok(done) => recovered.finished.extend(done),
            Err(e) if in_use(&e) => {}
            Err(e) if index_is_unreadable(&path) => {
                switchboard_log::log!("session: {} has no readable index: {e:#}", path.display());
                if std::fs::metadata(&data).is_ok_and(|m| m.len() == 0) {
                    let _ = std::fs::remove_file(&data);
                    let _ = std::fs::remove_file(&index);
                } else if std::fs::rename(&index, with_suffix(&path, UNREADABLE_SUFFIX)).is_ok() {
                    recovered.unreadable += 1;
                } else {
                    recovered.failed += 1;
                }
            }
            Err(e) => {
                switchboard_log::log!("session: couldn't recover {}: {e:#}", path.display());
                recovered.failed += 1;
            }
        }
    }
    recovered
}

fn in_use(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>().and_then(std::io::Error::raw_os_error) == Some(SHARING_VIOLATION)
}

fn largest_part(dir: &Path) -> u64 {
    use windows::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    use windows::core::HSTRING;
    let mut root = vec![0u16; dir.as_os_str().len() + 261];
    let mut kind = [0u16; 32];
    let found = unsafe {
        GetVolumePathNameW(&HSTRING::from(dir.as_os_str()), &mut root)
            .and_then(|()| GetVolumeInformationW(&HSTRING::from_wide(root.split(|c| *c == 0).next().unwrap_or(&[])), None, None, None, None, Some(&mut kind)))
    };
    let name = String::from_utf16_lossy(kind.split(|c| *c == 0).next().unwrap_or(&[]));
    if found.is_ok() && name.starts_with("FAT") { FAT32_PART } else { u64::MAX }
}

struct Source {
    name: String,
    entry: Vec<u8>,
    size: Option<(u32, u32)>,
    timescale: u32,
    samples: Vec<Sample>,
    offsets: Vec<u64>,
    delay: i64,
    reordered: bool,
}

pub struct Cut {
    pub clip: SavedClip,
    pub lead_ms: i64,
}

pub fn sweep_unfinished_clips(dir: &Path) {
    let Ok(files) = std::fs::read_dir(dir) else { return };
    let abandoned = |p: &PathBuf| {
        p.extension().is_some_and(|x| x == CUT_WRITING || x == CLIP_WRITING)
            && std::fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > LEFT_BY_AN_EARLIER_RUN))
    };
    for path in files.flatten().map(|f| f.path()).filter(abandoned) {
        let _ = std::fs::remove_file(path);
    }
}

pub fn cut(source: &Path, from_ms: i64, to_ms: i64, dir: &Path, game: &str) -> Result<Cut> {
    let mut file = File::open(source).with_context(|| format!("can't open {}", source.display()))?;
    let sources = mp4_tables(&mut file)?;
    let video = sources.iter().find(|s| s.size.is_some()).ok_or_else(|| anyhow!("this file has no video"))?;
    ensure!(!video.reordered, "this clip can't be cut without re-encoding it. Trim it in the editor and share it instead");
    let ticks = |ms: i64, scale: u32| (ms.max(0) as i128 * scale as i128 / 1000).min(i64::MAX as i128) as i64;
    let length: i64 = video.samples.iter().map(|s| s.duration as i64).sum();
    ensure!(to_ms > from_ms && ticks(from_ms, video.timescale) < length, "there is nothing to save there");
    let (mut time, mut first, mut start, mut last, mut end) = (0i64, 0usize, 0i64, 0usize, 0i64);
    for (i, s) in video.samples.iter().enumerate() {
        if s.key && time <= ticks(from_ms, video.timescale) {
            (first, start) = (i, time);
        }
        if time >= ticks(to_ms, video.timescale) && i > first {
            break;
        }
        time += s.duration as i64;
        (last, end) = (i + 1, time);
    }
    ensure!(last > first, "there is nothing to save there");
    let mut tracks = Vec::new();
    let mut offsets = Vec::new();
    for s in &sources {
        let scale = |t: i64| (t as i128 * s.timescale as i128 / video.timescale as i128) as i64;
        let (a, b, offset) = if s.size.is_some() {
            (first, last, 0)
        } else {
            let (from, until) = (scale(start), scale(end));
            let mut t = s.delay;
            let mut picked: Option<(usize, i64)> = None;
            let mut stop = s.samples.len();
            for (i, x) in s.samples.iter().enumerate() {
                if picked.is_none() && t + x.duration as i64 > from {
                    picked = Some((i, t));
                }
                if t >= until {
                    stop = i;
                    break;
                }
                t += x.duration as i64;
            }
            match picked {
                Some((i, t)) if stop > i => (i, stop, t - from),
                _ => continue,
            }
        };
        tracks.push(mp4::Track {
            name: s.name.clone(),
            codec: mp4::Codec::Copied { entry: s.entry.clone(), size: s.size },
            timescale: s.timescale,
            samples: s.samples[a..b].to_vec(),
            start_offset: offset,
        });
        offsets.push(s.offsets[a..b].to_vec());
    }
    std::fs::create_dir_all(dir)?;
    let path = unique_clip_path(dir, game);
    let partial = path.with_extension(format!("mp4.{CUT_WRITING}"));
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut at = reader.stream_position()?;
    let result = mp4::write(&partial, &tracks, |t, i, buf| {
        let offset = offsets[t][i];
        reader.seek_relative(offset as i64 - at as i64)?;
        buf.resize(tracks[t].samples[i].size as usize, 0);
        reader.read_exact(buf)?;
        at = offset + buf.len() as u64;
        Ok(())
    });
    if let Err(e) = result {
        let _ = std::fs::remove_file(&partial);
        return Err(e);
    }
    std::fs::rename(&partial, &path)?;
    let clip = SavedClip {
        bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        path,
        seconds: (end - start) as f32 / video.timescale as f32,
        started_unix_ms: 0,
        cursor_track: None,
        cursor_error: None,
    };
    Ok(Cut { clip, lead_ms: from_ms.max(0) - start * 1000 / video.timescale as i64 })
}

fn mp4_tables(f: &mut File) -> Result<Vec<Source>> {
    let moov = mp4::read_moov(f).ok_or_else(|| anyhow!("this file has no index"))?;
    let sources: Vec<Source> = mp4::boxes(&moov).filter(|(k, _)| k == b"trak").filter_map(|(_, t)| source_track(t)).collect();
    ensure!(!sources.is_empty(), "this file has no tracks");
    Ok(sources)
}

fn source_track(trak: &[u8]) -> Option<Source> {
    use mp4::{be32, be64, child};
    let mdia = child(trak, b"mdia")?;
    let mdhd = child(mdia, b"mdhd")?;
    let timescale = if *mdhd.first()? == 1 { be32(mdhd, 20)? } else { be32(mdhd, 12)? };
    if timescale == 0 {
        return None;
    }
    let hdlr = child(mdia, b"hdlr")?;
    let video = hdlr.get(8..12)? == b"vide";
    if !video && hdlr.get(8..12)? != b"soun" {
        return None;
    }
    let name = hdlr.get(24..)?.split(|&b| b == 0).next().map(|n| String::from_utf8_lossy(n).to_string())?;
    let stbl = child(child(mdia, b"minf")?, b"stbl")?;
    let entry = child(stbl, b"stsd")?.get(8..)?.to_vec();
    let size = video.then(|| {
        let field = |at: usize| entry.get(at..at + 2).map_or(0, |b| u16::from_be_bytes([b[0], b[1]]) as u32);
        (field(32), field(34))
    });
    let stsz = child(stbl, b"stsz")?;
    let (constant, count) = (be32(stsz, 4)?, be32(stsz, 8)? as usize);
    if count > LARGEST_SAMPLE_COUNT {
        return None;
    }
    let mut samples: Vec<Sample> = (0..count)
        .map_while(|i| if constant != 0 { Some(constant) } else { be32(stsz, 12 + i * 4) })
        .map(|size| Sample { size, duration: 0, key: true })
        .collect();
    let stts = child(stbl, b"stts")?;
    let mut i = 0;
    for run in 0..be32(stts, 4)? as usize {
        let (n, d) = (be32(stts, 8 + run * 8)?, be32(stts, 12 + run * 8)?);
        for s in samples.iter_mut().skip(i).take(n as usize) {
            s.duration = d;
        }
        i += n as usize;
    }
    if let Some(stss) = child(stbl, b"stss") {
        samples.iter_mut().for_each(|s| s.key = false);
        for k in 0..be32(stss, 4)? as usize {
            if let Some(s) = (be32(stss, 8 + k * 4)? as usize).checked_sub(1).and_then(|at| samples.get_mut(at)) {
                s.key = true;
            }
        }
    }
    let chunks: Vec<u64> = match (child(stbl, b"co64"), child(stbl, b"stco")) {
        (Some(b), _) => (0..be32(b, 4)? as usize).map_while(|i| be64(b, 8 + i * 8)).collect(),
        (_, Some(b)) => (0..be32(b, 4)? as usize).map_while(|i| be32(b, 8 + i * 4).map(u64::from)).collect(),
        _ => return None,
    };
    let stsc = child(stbl, b"stsc")?;
    let runs: Vec<(usize, usize)> =
        (0..be32(stsc, 4)? as usize).map_while(|i| Some((be32(stsc, 8 + i * 12)? as usize, be32(stsc, 12 + i * 12)? as usize))).collect();
    let mut offsets = Vec::with_capacity(samples.len());
    let mut run = 0;
    for (c, start) in chunks.iter().enumerate() {
        while runs.get(run + 1).is_some_and(|r| r.0 <= c + 1) {
            run += 1;
        }
        let mut at = *start;
        for _ in 0..runs.get(run)?.1 {
            let Some(s) = samples.get(offsets.len()) else { break };
            offsets.push(at);
            at += s.size as u64;
        }
    }
    samples.truncate(offsets.len());
    let delay = child(trak, b"edts").and_then(|e| child(e, b"elst")).map_or(0, |e| edit_delay(e, timescale));
    Some(Source { name, entry, size, timescale, samples, offsets, delay, reordered: child(stbl, b"ctts").is_some() })
}

fn edit_delay(elst: &[u8], timescale: u32) -> i64 {
    let wide = elst.first() == Some(&1);
    let mut delay = 0i64;
    for i in 0..mp4::be32(elst, 4).unwrap_or(0).min(8) as usize {
        let entry = if wide {
            mp4::be64(elst, 8 + i * 20).zip(mp4::be64(elst, 16 + i * 20).map(|m| m as i64))
        } else {
            mp4::be32(elst, 8 + i * 12).map(u64::from).zip(mp4::be32(elst, 12 + i * 12).map(|m| m as i32 as i64))
        };
        match entry {
            Some((d, -1)) => delay += d as i64 * timescale as i64 / mp4::MOVIE_TIMESCALE as i64,
            Some((_, media)) => return delay - media,
            None => break,
        }
    }
    delay
}

pub fn free_space(dir: &Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&windows::core::HSTRING::from(dir.as_os_str()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}
