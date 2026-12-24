use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use switchboard_export::{ClipSource, Encoders, ExportJob, ProbedClip, SizeTarget};
use switchboard_media::TrackRole;
use switchboard_project::{Canvas, CaptionStyle, Captions, Facecam, MIN_SEGMENT_MS, Project, Segment, VideoEdits, now_ms};

use super::live::Live;
use super::shelf;
use super::tools::Args;
use super::lock;
use crate::protocol::{Event, Request};
use crate::settings::{Settings, VerticalClips, VerticalLayout};
use crate::transcribe::{self, Part};
use crate::ui::task::Job;
use crate::ui::{library, share, vertical};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
const MOST_PICTURES: usize = 12;
const USUAL_PICTURES: usize = 6;
const PICTURE_WIDTH: i64 = 640;
const MOST_CLIPS: usize = 100;
const TITLE_SET: Duration = Duration::from_secs(5);

static ONE_HEAVY_JOB: Mutex<()> = Mutex::new(());

fn ms(seconds: f64) -> i64 {
    (seconds * 1000.0).round() as i64
}

fn range(a: &Args, duration_ms: i64) -> Result<(i64, i64)> {
    let from = a.number("start")?.map_or(0, ms);
    let to = a.number("end")?.map_or(duration_ms, ms).min(duration_ms);
    if from < 0 || to - from < MIN_SEGMENT_MS {
        bail!("start and end need to be inside the clip, which is {:.1} seconds long, with start before end.", duration_ms as f64 / 1000.0);
    }
    Ok((from, to))
}

pub struct Picture {
    pub at: f64,
    pub jpeg: Vec<u8>,
}

pub fn pictures(a: &Args, job: &Job) -> Result<(String, Vec<Picture>)> {
    let path = shelf::path_of(&a.needed("file")?)?;
    let (ffmpeg, _) = shelf::tools_ready()?;
    let clip = shelf::clip(&shelf::name_of(&path))?;
    let last = (clip.seconds().unwrap_or(0.0) - 0.1).max(0.0);
    let width = a.whole("width")?.unwrap_or(PICTURE_WIDTH).clamp(160, 1920);
    let times = match a.numbers("times")? {
        Some(times) if times.len() > MOST_PICTURES => bail!("Ask for {MOST_PICTURES} pictures or fewer at a time."),
        Some(times) if !times.is_empty() => {
            if let Some(outside) = times.iter().find(|t| !(0.0..=last + 0.1).contains(*t)) {
                bail!("{outside} is outside the clip, which is {:.1} seconds long.", last + 0.1);
            }
            times
        }
        _ => {
            let (from, to) = range(a, clip.duration_ms())?;
            let count = a.whole("count")?.map_or(USUAL_PICTURES, |n| n.clamp(1, MOST_PICTURES as i64) as usize);
            let step = (to - from) as f64 / 1000.0 / count as f64;
            (0..count).map(|i| from as f64 / 1000.0 + step * (i as f64 + 0.5)).collect()
        }
    };
    let mut found = Vec::new();
    for (i, at) in times.iter().map(|t| t.min(last)).enumerate() {
        job.check()?;
        job.stage("Reading pictures", Some(i as f32 / times.len() as f32));
        found.push(Picture { at, jpeg: picture(&ffmpeg, &path, at, width)? });
    }
    Ok((clip.file_name, found))
}

pub fn picture(ffmpeg: &Path, clip: &Path, at: f64, width: i64) -> Result<Vec<u8>> {
    let mut child = Command::new(ffmpeg)
        .args(["-v", "error", "-nostdin", "-ss", &format!("{at:.3}"), "-i"])
        .arg(clip)
        .args(["-frames:v", "1", "-an", "-vf", &format!("scale='min({width},iw)':-2"), "-q:v", "4", "-c:v", "mjpeg", "-f", "image2pipe", "-"])
        .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("FFmpeg couldn't start")?;
    crate::media_client::tie_to_window(child.as_raw_handle());
    let mut jpeg = Vec::new();
    child.stdout.take().context("FFmpeg has no output")?.read_to_end(&mut jpeg)?;
    child.wait()?;
    if jpeg.is_empty() {
        bail!("There is no picture at {at:.1} seconds.");
    }
    Ok(jpeg)
}

fn language(a: &Args) -> Result<String> {
    let codes: Vec<&str> = transcribe::LANGUAGES.iter().map(|l| l.0).collect();
    Ok(a.one_of("language", &codes)?.unwrap_or_else(|| Settings::load().caption_language))
}

pub fn transcript(a: &Args, job: &Job) -> Result<Value> {
    let path = shelf::path_of(&a.needed("file")?)?;
    let probed = shelf::probe(&path)?;
    let (from_ms, to_ms) = range(a, probed.duration_ms)?;
    let language = language(a)?;
    let _turn = lock(&ONE_HEAVY_JOB);
    let part = Part { id: String::new(), path: path.clone(), from_ms, to_ms, tracks: shelf::voices(&probed) };
    let written = transcribe::run(&[part], &language, job)?;
    let lines: Vec<Value> = written
        .iter()
        .flat_map(|t| &t.lines)
        .map(|l| json!({ "start": l.start_ms() as f64 / 1000.0, "end": l.end_ms() as f64 / 1000.0, "speaker": l.speaker, "text": l.text() }))
        .collect();
    Ok(json!({ "file": shelf::name_of(&path), "speakers": { "you": "Microphone track", "friends": "Chat track" }, "lines": lines }))
}

pub fn moments(a: &Args, job: &Job) -> Result<Value> {
    let path = shelf::path_of(&a.needed("file")?)?;
    let probed = shelf::probe(&path)?;
    let _turn = lock(&ONE_HEAVY_JOB);
    let found = crate::listen::find(&path, &shelf::roles(&probed), job)?;
    let rows: Vec<Value> = found.iter().map(|f| json!({ "at": f.at_ms as f64 / 1000.0, "label": f.label })).collect();
    Ok(json!({ "file": shelf::name_of(&path), "found": rows }))
}

fn caption_style(a: &Args) -> Result<Option<CaptionStyle>> {
    Ok(match a.one_of("captions", &["off", "highlight", "plain", "box"])?.as_deref() {
        Some("highlight") => Some(CaptionStyle::Highlight),
        Some("plain") => Some(CaptionStyle::Outline),
        Some("box") => Some(CaptionStyle::Box),
        _ => None,
    })
}

fn segment(a: &Args, probed: &ProbedClip) -> Result<Segment> {
    let (from, to) = range(a, probed.duration_ms)?;
    let mut s = Segment::new(&probed.source.clip_id, probed.duration_ms, None);
    (s.trim_start_ms, s.trim_end_ms) = (from, to);
    s.muted = a.flag("mute")?.unwrap_or(false);
    if let Some(speed) = a.number("speed")? {
        if !(0.25..=4.0).contains(&speed) {
            bail!("speed goes from 0.25 to 4.");
        }
        s.video_edits = Some(VideoEdits { speed: Some(speed), ..Default::default() });
    }
    if let Some(levels) = a.object("levels")? {
        let roles = shelf::roles(probed);
        for (name, role) in [("game", TrackRole::Game), ("chat", TrackRole::Chat), ("microphone", TrackRole::Microphone)] {
            let Some(level) = levels.whole(name)? else { continue };
            let Some(track) = roles.iter().position(|r| *r == Some(role)) else { bail!("{} has no {name} track.", probed.source.clip_id) };
            s.set_level(track, level.clamp(0, 100) as u8, roles.len());
        }
        levels.only(&["game", "chat", "microphone"])?;
    }
    Ok(s)
}

fn canvas(a: &Args) -> Result<Option<Canvas>> {
    a.one_of("canvas", &["original", "16:9", "9:16", "1:1", "4:5"])?.map(|c| Ok(serde_json::from_value(json!(c))?)).transpose()
}

fn write_captions(project: &mut Project, sources: &[ProbedClip], style: CaptionStyle, language: &str, job: &Job) -> Result<()> {
    let probed = |id: &str| sources.iter().find(|p| p.source.clip_id == id);
    let parts: Vec<Part> = project
        .segments
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.muted)
        .filter_map(|(i, s)| {
            let p = probed(&s.clip_id)?;
            let tracks = shelf::voices(p).into_iter().filter(|(t, _)| s.level(*t) > 0.0).collect();
            Some(Part { id: i.to_string(), path: p.source.path.clone(), from_ms: s.trim_start_ms, to_ms: s.trim_end_ms, tracks })
        })
        .collect();
    for t in transcribe::run(&parts, language, job)? {
        let Some(s) = t.id.parse::<usize>().ok().and_then(|i| project.segments.get_mut(i)) else { continue };
        if !t.lines.is_empty() {
            s.video_edits.get_or_insert_default().captions = Some(Captions { style, lines: t.lines, ..Default::default() });
        }
    }
    Ok(())
}

pub fn export(a: &Args, job: &Job) -> Result<Value> {
    let (ffmpeg, _) = shelf::tools_ready()?;
    let (pieces, saved) = (a.objects("clips")?, a.text("project_id")?);
    let mut sources: Vec<ProbedClip> = Vec::new();
    let mut project = match (pieces, saved) {
        (Some(pieces), None) if !pieces.is_empty() => {
            if pieces.len() > MOST_CLIPS {
                bail!("One video takes up to {MOST_CLIPS} clips.");
            }
            let mut segments = Vec::new();
            for piece in &pieces {
                job.check()?;
                piece.only(&["file", "start", "end", "speed", "mute", "levels"])?;
                let path = shelf::path_of(&piece.needed("file")?)?;
                let id = shelf::name_of(&path);
                if !sources.iter().any(|p| p.source.clip_id == id) {
                    sources.push(shelf::probe(&path)?);
                }
                let Some(probed) = sources.iter().find(|p| p.source.clip_id == id) else { continue };
                segments.push(segment(piece, probed)?);
            }
            let first = segments.first().map(|s| s.clip_id.clone()).unwrap_or_default();
            let mut project = if segments.len() == 1 { Project::for_clip(&first, "", 0, None, now_ms()) } else { Project::montage("", &[], now_ms()) };
            project.name = match a.text("name")? {
                Some(name) => name,
                None => format!("{} edit", shelf::clip(&first)?.title),
            };
            project.segments = segments;
            project
        }
        (None, Some(id)) => {
            let mut project = shelf::projects().into_iter().find(|p| p.id == id).context("There is no saved project with that id. list_projects shows them.")?;
            for s in &project.segments {
                if !sources.iter().any(|p| p.source.clip_id == s.clip_id) {
                    sources.push(shelf::probe(&shelf::path_of(&s.clip_id)?)?);
                }
            }
            project.name = a.text("name")?.unwrap_or(project.name);
            project
        }
        _ => bail!("Give either clips, a list with at least one clip, or project_id."),
    };
    project.canvas_size = canvas(a)?.unwrap_or(project.canvas_size);
    let target = match a.whole("max_megabytes")? {
        Some(mb) if mb < 1 => bail!("max_megabytes needs to be 1 or more."),
        Some(mb) => SizeTarget::Megabytes(mb as u64),
        None => SizeTarget::Original,
    };
    let (style, language) = (caption_style(a)?, language(a)?);
    let folder = a.text("save_to")?.map(PathBuf::from);
    if let Some(dir) = folder.as_ref().filter(|d| !d.is_absolute() || !d.is_dir()) {
        bail!("save_to needs the full path of a folder that exists. {} isn't one.", dir.display());
    }

    let _turn = lock(&ONE_HEAVY_JOB);
    job.check()?;
    if let Some(style) = style {
        write_captions(&mut project, &sources, style, &language, job)?;
    }
    let project = project.sanitized();
    let first = project.segments.first().map(|s| s.clip_id.clone()).unwrap_or_default();
    let in_library = folder.is_none();
    let output = match folder {
        Some(dir) => unused(&dir, &switchboard_export::sanitize_file_base(&project.name)),
        None => vertical::unused_name(&shelf::clips_dir(), &first, "export"),
    };
    let _held: Vec<_> = sources.iter().map(|p| library::hold(&p.source.path)).collect();
    let music_path = share::music_file(&project).map_err(anyhow::Error::msg)?;
    let (name, seconds) = (project.name.clone(), project.duration_ms as f64 / 1000.0);
    let sources: Vec<ClipSource> = sources.into_iter().map(|p| p.source).collect();
    let order = ExportJob { project, sources, music_path, target, fit_within: None, output };
    let encoders = if switchboard_export::needs_encoder(&order) { switchboard_export::detect_encoders(&ffmpeg) } else { Encoders::default() };
    job.stage("Exporting", Some(0.0));
    let path = vertical::render(order, encoders, &ffmpeg, job, &|f| job.stage("Exporting", Some(f)))?;
    if in_library {
        set_title(&shelf::name_of(&path), &name, job);
    }
    let bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
    Ok(json!({ "path": path, "file": in_library.then(|| shelf::name_of(&path)), "title": name, "seconds": seconds, "megabytes": (bytes as f64 / 1e5).round() / 10.0 }))
}

fn unused(dir: &Path, base: &str) -> PathBuf {
    (1..).map(|n| dir.join(if n == 1 { format!("{base}.mp4") } else { format!("{base} ({n}).mp4") })).find(|p| !p.exists()).unwrap()
}

fn set_title(file: &str, title: &str, job: &Job) {
    if let Ok(mut live) = Live::open(job)
        && live.send(&Request::UpdateClip { file: file.into(), favorite: None, title: Some(Some(title.into())) }).is_ok()
    {
        let _ = live.wait(TITLE_SET, job, |_, e| matches!(e, Some(Event::LibraryChanged)).then_some(Ok(())));
    }
}

fn look(a: &Args) -> Result<VerticalClips> {
    let mut look = Settings::load().vertical_clips;
    if let Some(layout) = a.one_of("layout", &["gameplay", "whole_screen", "facecam"])? {
        look.layout = match layout.as_str() {
            "gameplay" => VerticalLayout::Gameplay,
            "whole_screen" => VerticalLayout::WholeScreen,
            _ => VerticalLayout::Facecam,
        };
    }
    if let Some(side) = a.number("position")? {
        look.side = side.clamp(0.0, 1.0);
    }
    if let Some(f) = a.object("facecam")? {
        f.only(&["x", "y", "width", "height", "share"])?;
        let was = look.facecam;
        let part = |name: &str, old: f64| Ok::<f64, anyhow::Error>(f.number(name)?.unwrap_or(old));
        look.facecam = Facecam { x: part("x", was.x)?, y: part("y", was.y)?, width: part("width", was.width)?, height: part("height", was.height)?, share: part("share", was.share)?.clamp(0.2, 0.6) };
    }
    if a.has("captions") {
        look.captions = caption_style(a)?;
    }
    Ok(look)
}

pub fn vertical_clips(a: &Args, job: &Job) -> Result<Value> {
    let path = shelf::path_of(&a.needed("file")?)?;
    let probed = shelf::probe(&path)?;
    let ranges = match a.objects("ranges")? {
        Some(ranges) if !ranges.is_empty() => ranges
            .iter()
            .map(|r| {
                r.only(&["start", "end"])?;
                range(r, probed.duration_ms).map(|(from, to)| (from, to, (from + to) / 2))
            })
            .collect::<Result<Vec<_>>>()?,
        _ => vec![(0, probed.duration_ms, probed.duration_ms / 2)],
    };
    if ranges.len() > MOST_CLIPS {
        bail!("Make {MOST_CLIPS} clips or fewer at a time.");
    }
    let mut look = look(a)?;
    let source = (probed.source.width.max(2), probed.source.height.max(2));
    let shape = switchboard_project::canvas_dimensions(source.0, source.1, Canvas::Vertical);
    vertical::camera_shape(&mut look.facecam, (source.0 as f64, source.1 as f64), (shape.0 as f64, shape.1 as f64));
    let order = vertical::Order {
        source: Segment::new(&probed.source.clip_id, probed.duration_ms, None),
        dir: shelf::clips_dir(),
        game: shelf::clip(&probed.source.clip_id)?.game,
        tracks: shelf::voices(&probed),
        language: language(a)?,
        path,
        ranges,
        look,
    };
    let finished = Mutex::new(Vec::new());
    let outcome = {
        let _turn = lock(&ONE_HEAVY_JOB);
        vertical::make(order, &finished, job)
    };
    let made = std::mem::take(&mut *lock(&finished));
    for f in &made {
        set_title(&f.file, &f.title, job);
    }
    let rows: Vec<Value> = made.iter().map(|f| json!({ "file": f.file, "title": f.title })).collect();
    match outcome {
        Err(e) if rows.is_empty() => Err(e),
        Err(e) => Ok(json!({ "made": rows, "stopped_early": format!("{e:#}") })),
        Ok(()) => Ok(json!({ "made": rows })),
    }
}
