use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use switchboard_export::ProbedClip;
use switchboard_media::{TrackRole, role_for_title};
use switchboard_project::store::{Store, clips_in_use};
use switchboard_project::{Project, Speaker};

use super::{lock, tools::Args};
use crate::library_index::{CaptureSource, LibraryIndex};
use crate::settings::{Settings, data_dir};
use crate::ui::library::{self, Clip, Known};

static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
const MOST_LISTED: usize = 200;
const USUALLY_LISTED: usize = 25;
const DAY: Duration = Duration::from_secs(86_400);

pub fn clips_dir() -> PathBuf {
    Settings::load().clips_dir()
}

pub fn projects_dir() -> PathBuf {
    data_dir().join("projects")
}

pub fn clips() -> Vec<Clip> {
    let mut known = lock(&KNOWN);
    let (clips, fresh) = library::scan(&clips_dir(), &LibraryIndex::load(), &known.take().unwrap_or_default());
    *known = Some(fresh);
    clips
}

pub fn path_of(file: &str) -> Result<PathBuf> {
    let dir = clips_dir();
    let given = Path::new(file);
    let name = match given.parent() {
        Some(parent) if !parent.as_os_str().is_empty() && parent == dir => given.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        _ => file.to_string(),
    };
    if name.is_empty() || name.contains(['/', '\\', ':']) || !name.to_lowercase().ends_with(".mp4") {
        bail!("\u{201c}{file}\u{201d} isn't a clip. Use a file name from list_clips.");
    }
    let path = dir.join(&name);
    if !path.is_file() {
        bail!("There is no clip named \u{201c}{name}\u{201d}. list_clips shows what's there.");
    }
    Ok(path)
}

pub fn name_of(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

pub fn clip(file: &str) -> Result<Clip> {
    let name = name_of(&path_of(file)?);
    clips().into_iter().find(|c| c.file_name.eq_ignore_ascii_case(&name)).with_context(|| format!("\u{201c}{name}\u{201d} couldn't be read"))
}

fn seconds(ms: i64) -> f64 {
    ms as f64 / 1000.0
}

fn summary(c: &Clip) -> Value {
    let t = c.local;
    json!({
        "file": c.file_name,
        "title": c.title,
        "game": c.game,
        "kind": kind(c),
        "favorite": c.favorite,
        "recorded": format!("{:04}-{:02}-{:02} {:02}:{:02}", t.year, t.month, t.day, t.hour, t.minute),
        "seconds": c.seconds().map(|s| (s * 10.0).round() / 10.0),
        "megabytes": (c.bytes as f64 / 1e5).round() / 10.0,
        "moments": c.events,
    })
}

fn kind(c: &Clip) -> &'static str {
    match c.source {
        _ if c.session => "session",
        CaptureSource::Auto => "auto",
        CaptureSource::Manual => "manual",
    }
}

pub fn list(a: &Args) -> Result<Value> {
    let all = clips();
    let query = a.text("query")?.unwrap_or_default().to_lowercase();
    let game = a.text("game")?.map(|g| g.to_lowercase());
    let wanted = a.one_of("kind", &["manual", "auto", "session"])?;
    let favorites = a.flag("favorites_only")?.unwrap_or(false);
    let after = a.number("within_days")?.map(|d| SystemTime::now() - DAY.mul_f64(d.clamp(0.0, 36_500.0)));
    let mut found: Vec<&Clip> = all
        .iter()
        .filter(|c| query.split_whitespace().all(|w| [&c.title, &c.game, &c.file_name].iter().any(|t| t.to_lowercase().contains(w))))
        .filter(|c| game.as_ref().is_none_or(|g| c.game.to_lowercase().contains(g)))
        .filter(|c| wanted.as_ref().is_none_or(|k| kind(c) == k))
        .filter(|c| !favorites || c.favorite)
        .filter(|c| after.is_none_or(|t| c.modified >= t))
        .collect();
    let length = |c: &Clip| c.seconds().unwrap_or(0.0);
    match a.one_of("sort", &["newest", "oldest", "longest", "shortest", "largest", "smallest"])?.as_deref() {
        Some("oldest") => found.reverse(),
        Some("longest") => found.sort_by(|x, y| length(y).total_cmp(&length(x))),
        Some("shortest") => found.sort_by(|x, y| length(x).total_cmp(&length(y))),
        Some("largest") => found.sort_by_key(|c| std::cmp::Reverse(c.bytes)),
        Some("smallest") => found.sort_by_key(|c| c.bytes),
        _ => {}
    }
    let skip = a.whole("offset")?.unwrap_or(0).max(0) as usize;
    let limit = a.whole("limit")?.map_or(USUALLY_LISTED, |n| n.clamp(1, MOST_LISTED as i64) as usize);
    let page: Vec<Value> = found.iter().skip(skip).take(limit).map(|c| summary(c)).collect();
    let next = (skip + page.len() < found.len()).then_some(skip + page.len());
    Ok(json!({ "folder": clips_dir(), "matching": found.len(), "in_library": all.len(), "clips": page, "next_offset": next }))
}

pub fn details(file: &str) -> Result<Value> {
    let c = clip(file)?;
    let index = LibraryIndex::load();
    let moments: Vec<Value> = index
        .get(&c.file_name)
        .map(|m| m.events.iter().map(|e| json!({ "at": seconds(e.offset_ms), "label": e.label, "kind": e.kind })).collect())
        .unwrap_or_default();
    let mut found = summary(&c);
    found["path"] = json!(c.path);
    found["moments"] = json!(moments);
    found["saved_edit"] = json!(projects().iter().any(|p| p.source_clip_id.as_deref() == Some(c.file_name.as_str())));
    found["used_by_projects"] = json!(clips_in_use(&projects_dir()).is_ok_and(|used| used.contains(&c.file_name)));
    if let Some(info) = c.info {
        found["video"] = json!({ "width": info.width, "height": info.height, "fps": (info.fps * 100.0).round() / 100.0 });
        found["audio_tracks"] = json!(info.audio_tracks);
    }
    if let Ok(p) = probe(&c.path) {
        found["audio_tracks"] = json!(p.track_titles);
        found["video"]["codec"] = json!(p.source.video_codec);
    }
    Ok(found)
}

pub fn tools_ready() -> Result<(PathBuf, PathBuf)> {
    switchboard_export::locate_ffmpeg().context("FFmpeg isn't on this PC yet. Switchboard downloads it in the background while it runs, so try again in a minute.")
}

pub fn probe(path: &Path) -> Result<ProbedClip> {
    let (_, ffprobe) = tools_ready()?;
    switchboard_export::probe_clip(&ffprobe, &name_of(path), path).with_context(|| format!("\u{201c}{}\u{201d} couldn't be read", name_of(path)))
}

pub fn roles(p: &ProbedClip) -> Vec<Option<TrackRole>> {
    p.track_titles.iter().map(|t| role_for_title(t)).collect()
}

pub fn voices(p: &ProbedClip) -> Vec<(usize, Option<Speaker>)> {
    let speakers: Vec<Option<Speaker>> = roles(p).into_iter().map(crate::transcribe::speaker).collect();
    let talk = speakers.iter().any(Option::is_some);
    speakers.into_iter().enumerate().filter(|(_, s)| !talk || s.is_some()).collect()
}

pub fn projects() -> Vec<Project> {
    Store::open(&projects_dir()).projects().to_vec()
}

pub fn list_projects() -> Value {
    let mut all = projects();
    all.sort_by_key(|p| std::cmp::Reverse(p.updated_at));
    let edited = |ms: i64| UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64);
    let rows: Vec<Value> = all
        .iter()
        .map(|p| {
            let files: Vec<&str> = p.segments.iter().map(|s| s.clip_id.as_str()).collect();
            json!({
                "id": p.id,
                "name": p.name,
                "kind": if p.is_clip_edit() { "clip edit" } else { "montage" },
                "seconds": seconds(p.duration_ms),
                "canvas": p.canvas_size,
                "clips": files,
                "music": p.music.as_ref().map(|m| m.asset.name.clone()),
                "kept": p.is_kept(),
                "edited_hours_ago": edited(p.updated_at).elapsed().map_or(0.0, |d| (d.as_secs_f64() / 360.0).round() / 10.0),
            })
        })
        .collect();
    json!({ "projects": rows })
}
