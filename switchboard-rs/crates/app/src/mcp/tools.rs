use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use switchboard_project::store::clips_in_use;

use super::live::{Live, ONE_SAVE_AT_A_TIME};
use super::{Failure, lock, render, resources, schema, shelf};
use crate::library_index::EventMarker;
use crate::protocol::{Event, ReplayState, Request, ServiceState};
use crate::settings::Settings;
use crate::ui::task::Job;

const SAVE: Duration = Duration::from_secs(120);
const SWITCH: Duration = Duration::from_secs(25);
const SETTLE: Duration = Duration::from_secs(4);
const FINISH_SESSION: Duration = Duration::from_secs(60);
const START: Duration = Duration::from_secs(20);
const MOST_MOMENTS: usize = 2000;
const MOST_DELETED: usize = 100;
const OPEN_KEYS: [&str; 2] = ["games", "dismissedAvailability"];

pub struct Args(Map<String, Value>);

impl Args {
    pub fn none() -> Args {
        Args(Map::new())
    }

    fn from(v: &Value) -> Result<Args> {
        match v {
            Value::Null => Ok(Args(Map::new())),
            Value::Object(m) => Ok(Args(m.clone())),
            _ => bail!("The arguments need to be an object."),
        }
    }

    fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|v| !v.is_null())
    }

    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    fn typed<'a, T>(&'a self, key: &str, kind: &str, read: impl Fn(&'a Value) -> Option<T>) -> Result<Option<T>> {
        self.get(key).map(|v| read(v).with_context(|| format!("{key} needs to be {kind}."))).transpose()
    }

    pub fn text(&self, key: &str) -> Result<Option<String>> {
        Ok(self.typed(key, "text", Value::as_str)?.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()))
    }

    pub fn needed(&self, key: &str) -> Result<String> {
        self.text(key)?.with_context(|| format!("{key} is missing."))
    }

    pub fn number(&self, key: &str) -> Result<Option<f64>> {
        self.typed(key, "a number", |v| v.as_f64().filter(|n| n.is_finite()))
    }

    pub fn whole(&self, key: &str) -> Result<Option<i64>> {
        self.typed(key, "a whole number", |v| v.as_i64().or_else(|| v.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as i64)))
    }

    pub fn flag(&self, key: &str) -> Result<Option<bool>> {
        self.typed(key, "true or false", Value::as_bool)
    }

    fn needed_flag(&self, key: &str) -> Result<bool> {
        self.flag(key)?.with_context(|| format!("{key} is missing."))
    }

    pub fn numbers(&self, key: &str) -> Result<Option<Vec<f64>>> {
        self.typed(key, "a list of numbers", |v| v.as_array()?.iter().map(Value::as_f64).collect())
    }

    pub fn object(&self, key: &str) -> Result<Option<Args>> {
        self.typed(key, "an object", |v| Some(Args(v.as_object()?.clone())))
    }

    pub fn objects(&self, key: &str) -> Result<Option<Vec<Args>>> {
        self.typed(key, "a list of objects", |v| v.as_array()?.iter().map(|o| Some(Args(o.as_object()?.clone()))).collect())
    }

    fn texts(&self, key: &str) -> Result<Vec<String>> {
        self.typed(key, "a list of text", |v| v.as_array()?.iter().map(|t| t.as_str().map(str::to_string)).collect::<Option<Vec<_>>>())?.with_context(|| format!("{key} is missing."))
    }

    pub fn one_of(&self, key: &str, choices: &[&str]) -> Result<Option<String>> {
        match self.text(key)? {
            Some(t) if !choices.contains(&t.as_str()) => bail!("{key} can be {}.", choices.join(", ")),
            other => Ok(other),
        }
    }

    pub fn only(&self, known: &[&str]) -> Result<()> {
        match self.0.keys().find(|k| !known.contains(&k.as_str())) {
            Some(extra) if known.is_empty() => bail!("{extra} isn't an option here."),
            Some(extra) => bail!("{extra} isn't an option here. The options are {}.", known.join(", ")),
            None => Ok(()),
        }
    }
}

pub fn call(params: &Value, job: &Job) -> Result<Value, Failure> {
    let name = params["name"].as_str().unwrap_or_default();
    let Some(known) = schema::options(name) else { return Err(Failure::params(format!("Unknown tool: {name}"))) };
    let outcome = Args::from(&params["arguments"]).and_then(|a| {
        a.only(&known.iter().map(String::as_str).collect::<Vec<_>>())?;
        run(name, &a, job)
    });
    Ok(match outcome {
        Ok(result) => result,
        Err(e) => {
            switchboard_log::log!("mcp: {name} failed: {e:#}");
            json!({ "content": [{ "type": "text", "text": format!("{e:#}") }], "isError": true })
        }
    })
}

fn told(value: Value) -> Value {
    json!({ "content": [{ "type": "text", "text": value.to_string() }], "structuredContent": value, "isError": false })
}

fn run(name: &str, a: &Args, job: &Job) -> Result<Value> {
    if name == "view_clip" {
        let (file, pictures) = render::pictures(a, job)?;
        let mut content = Vec::new();
        for p in pictures {
            content.push(json!({ "type": "text", "text": format!("{file} at {:.1} s", p.at) }));
            content.push(json!({ "type": "image", "mimeType": "image/jpeg", "data": resources::base64(&p.jpeg) }));
        }
        return Ok(json!({ "content": content, "isError": false }));
    }
    let value = match name {
        "get_status" => status(&Live::open(job)?.state),
        "save_clip" => save_clip(job)?,
        "set_instant_replay" => set_replay(a.needed_flag("enabled")?, job)?,
        "record_session" => record_session(a.needed_flag("recording")?, job)?,
        "mark_moment" => mark_moment(job)?,
        "list_clips" => shelf::list(a)?,
        "get_clip" => shelf::details(&a.needed("file")?)?,
        "transcribe_clip" => render::transcript(a, job)?,
        "find_moments" => render::moments(a, job)?,
        "update_clip" => update_clip(a, job)?,
        "set_moments" => set_moments(a, job)?,
        "cut_clip" => cut_clip(a, job)?,
        "export_video" => render::export(a, job)?,
        "make_vertical_clips" => render::vertical_clips(a, job)?,
        "delete_clips" => delete_clips(a, job)?,
        "list_projects" => shelf::list_projects(),
        "get_settings" => settings_of(&current_settings(job)),
        "update_settings" => update_settings(a, job)?,
        "list_sources" => list_sources(job)?,
        "open_switchboard" => open_switchboard(job)?,
        "restart_switchboard" => restart(job)?,
        "get_diagnostics" => json!({ "report": crate::diagnostics::report(Live::open(job).ok().map(|l| *l.state).as_ref(), 0) }),
        _ => bail!("{name} isn't available."),
    };
    Ok(told(value))
}

pub fn status(s: &ServiceState) -> Value {
    let replay = match &s.replay {
        ReplayState::Failed { message, needs_restart, restarting } => json!({ "state": "failed", "problem": message, "needs_restart": needs_restart, "restarting": restarting }),
        ReplayState::Off => json!({ "state": "off" }),
        ReplayState::Starting => json!({ "state": "starting" }),
        ReplayState::Running => json!({ "state": "running" }),
    };
    let mut found = json!({
        "version": crate::update::CURRENT,
        "instant_replay": replay,
        "clip_seconds": s.settings.replay_seconds,
        "save_shortcut": s.settings.hotkey,
        "saving_now": s.saving,
        "session": s.session.as_ref().map(|x| json!({
            "seconds": x.seconds.round(),
            "megabytes": x.bytes / 1_000_000,
            "moments": x.moments,
            "free_gigabytes": x.free_bytes / 1_000_000_000,
            "finishing": x.finishing,
            "waiting": x.waiting,
        })),
        "save_by_voice": { "on": s.settings.voice_save, "phrase": s.settings.voice_phrase, "downloading_percent": s.voice_downloading, "problem": s.voice_problem },
        "auto_capture": s.auto.as_ref().map(|x| json!({ "state": x.state, "game": x.active_game, "problem": x.last_error })),
        "sharing_tools": s.ffmpeg,
        "update": s.update.phase,
        "clips_folder": s.settings.clips_dir(),
    });
    if let Some(i) = &s.info {
        found["recording"] = json!({ "source": s.settings.capture_app.as_ref().map_or(&i.display, |a| &a.name), "width": i.width, "height": i.height, "fps": i.fps, "codec": i.codec, "note": i.codec_note });
    }
    if let Some(st) = &s.status {
        found["ready_seconds"] = json!(st.buffered_seconds.round());
        found["sound"] = json!(st.tracks.iter().map(|t| json!({ "track": t.kind, "problem": t.error })).collect::<Vec<_>>());
    }
    found
}

fn saved(event: Option<&Event>) -> Option<Result<Value>> {
    match event? {
        Event::ClipSaved { clip } => Some(Ok(json!({ "file": shelf::name_of(&clip.path), "path": clip.path, "seconds": clip.seconds, "megabytes": clip.bytes / 1_000_000 }))),
        Event::ClipFailed { message } => Some(Err(anyhow::anyhow!("{message}"))),
        _ => None,
    }
}

fn save_clip(job: &Job) -> Result<Value> {
    let _turn = lock(&ONE_SAVE_AT_A_TIME);
    let mut live = Live::open(job)?;
    if !live.state.settings.replay_enabled && live.state.session.as_ref().is_some_and(|s| !s.finishing) {
        bail!("Instant Replay is off and a session is recording, so there is nothing to save yet. Use mark_moment to mark this spot in the session.");
    }
    live.send(&Request::SaveClip)?;
    live.wait(SAVE, job, |_, e| saved(e))?.context("The clip is still being saved. It will show up in list_clips.")
}

fn set_replay(enabled: bool, job: &Job) -> Result<Value> {
    let mut live = Live::open(job)?;
    live.send(&Request::SetReplay { enabled })?;
    live.wait(SWITCH, job, |s, _| (s.settings.replay_enabled == enabled && s.replay != ReplayState::Starting).then_some(Ok(())))?;
    Ok(status(&live.state))
}

fn record_session(recording: bool, job: &Job) -> Result<Value> {
    let _turn = lock(&ONE_SAVE_AT_A_TIME);
    let mut live = Live::open(job)?;
    let now = live.state.session.as_ref().is_some_and(|s| !s.finishing);
    if now == recording {
        return Ok(status(&live.state));
    }
    live.send(&Request::SetSession { enabled: recording })?;
    if recording {
        live.wait(SWITCH, job, |s, e| match e {
            Some(Event::ClipFailed { message }) => Some(Err(anyhow::anyhow!("{message}"))),
            _ => s.session.as_ref().is_some_and(|x| !x.finishing).then_some(Ok(())),
        })?
        .context("The session didn't start.")?;
        return Ok(status(&live.state));
    }
    live.wait(FINISH_SESSION, job, |_, e| saved(e))?.context("The session is still being finished. It will show up in list_clips.")
}

fn mark_moment(job: &Job) -> Result<Value> {
    let mut live = Live::open(job)?;
    let Some(before) = live.state.session.as_ref().filter(|s| !s.finishing).map(|s| s.moments) else {
        bail!("No session is recording. Start one with record_session, or use save_clip.");
    };
    live.send(&Request::MarkMoment)?;
    live.wait(SETTLE, job, |s, _| s.session.as_ref().filter(|x| x.moments > before).map(|x| Ok(json!({ "moments": x.moments, "seconds": x.seconds.round() }))))?
        .context("The moment wasn't marked.")
}

fn change_library(request: Request, job: &Job) -> Result<()> {
    let mut live = Live::open(job)?;
    live.send(&request)?;
    live.wait(SETTLE, job, |_, e| matches!(e, Some(Event::LibraryChanged)).then_some(Ok(())))?.context("Switchboard didn't confirm the change.")
}

fn update_clip(a: &Args, job: &Job) -> Result<Value> {
    let file = shelf::name_of(&shelf::path_of(&a.needed("file")?)?);
    let title = a.typed("title", "text", Value::as_str)?.map(|t| Some(t.to_string()).filter(|t| !t.trim().is_empty()));
    let favorite = a.flag("favorite")?;
    if title.is_none() && favorite.is_none() {
        bail!("Give a title, favorite, or both.");
    }
    change_library(Request::UpdateClip { file: file.clone(), favorite, title }, job)?;
    shelf::details(&file)
}

fn set_moments(a: &Args, job: &Job) -> Result<Value> {
    let clip = shelf::clip(&a.needed("file")?)?;
    let index = crate::library_index::LibraryIndex::load();
    let mut events = match a.flag("keep_existing")?.unwrap_or(true) {
        true => index.get(&clip.file_name).map(|m| m.events.clone()).unwrap_or_default(),
        false => Vec::new(),
    };
    for m in a.objects("moments")?.context("moments is missing.")? {
        m.only(&["at", "label"])?;
        let at = m.number("at")?.context("Every moment needs at, in seconds.")?;
        if at < 0.0 || at > clip.seconds().unwrap_or(f64::MAX) {
            bail!("{at} is outside the clip, which is {:.1} seconds long.", clip.seconds().unwrap_or(0.0));
        }
        events.push(EventMarker { kind: "moment".into(), label: m.text("label")?.unwrap_or_else(|| "Moment".into()), offset_ms: (at * 1000.0) as i64 });
    }
    if events.len() > MOST_MOMENTS {
        bail!("A clip holds up to {MOST_MOMENTS} moments.");
    }
    change_library(Request::SetMoments { file: clip.file_name.clone(), events }, job)?;
    shelf::details(&clip.file_name)
}

fn cut_clip(a: &Args, job: &Job) -> Result<Value> {
    let clip = shelf::clip(&a.needed("file")?)?;
    let length = clip.seconds().context("The clip's length couldn't be read.")?;
    let (from, to) = (a.number("start")?.context("start is missing.")?, a.number("end")?.context("end is missing.")?.min(length));
    if from < 0.0 || to - from < 0.1 {
        bail!("start and end need to be inside the clip, which is {length:.1} seconds long, with start before end.");
    }
    let _turn = lock(&ONE_SAVE_AT_A_TIME);
    let mut live = Live::open(job)?;
    let title = a.text("title")?;
    live.send(&Request::CutClip { file: clip.file_name, from_ms: (from * 1000.0) as i64, to_ms: (to * 1000.0) as i64, title })?;
    live.wait(SAVE, job, |_, e| saved(e))?.context("The part is still being saved. It will show up in list_clips.")
}

fn delete_clips(a: &Args, job: &Job) -> Result<Value> {
    let files = a.texts("files")?;
    if files.is_empty() || files.len() > MOST_DELETED {
        bail!("Give 1 to {MOST_DELETED} files.");
    }
    let paths: Vec<PathBuf> = files.iter().map(|f| shelf::path_of(f)).collect::<Result<_>>()?;
    let used = clips_in_use(&shelf::projects_dir()).context("The saved projects couldn't be read, so nothing was deleted.")?;
    let anyway = a.flag("even_if_used")?.unwrap_or(false);
    let (mut moved, mut kept) = (Vec::new(), Vec::new());
    for path in paths {
        job.check()?;
        let file = shelf::name_of(&path);
        if !anyway && used.contains(&file) {
            kept.push(json!({ "file": file, "reason": "A saved project or edit uses it" }));
            continue;
        }
        match crate::shell::recycle(&path) {
            Ok(()) => moved.push(file),
            Err(e) => kept.push(json!({ "file": file, "reason": format!("{e:#}") })),
        }
    }
    Ok(json!({ "moved_to_recycle_bin": moved, "kept": kept }))
}

pub fn current_settings(job: &Job) -> Settings {
    Live::open(job).map(|l| l.state.settings).unwrap_or_else(|_| Settings::load())
}

pub fn settings_of(s: &Settings) -> Value {
    serde_json::to_value(s).unwrap_or_default()
}

fn merge(into: &mut Value, changes: &Map<String, Value>, at: &str) -> Result<()> {
    let Some(target) = into.as_object_mut() else { bail!("{at} can't be changed part by part.") };
    let open = at.rsplit('.').any(|k| OPEN_KEYS.contains(&k));
    for (key, value) in changes {
        let name = if at.is_empty() { key.clone() } else { format!("{at}.{key}") };
        if !open && !target.contains_key(key) {
            let known: Vec<&str> = target.keys().map(String::as_str).collect();
            bail!("There is no setting named {name}. Known here: {}.", known.join(", "));
        }
        match (target.get_mut(key), value) {
            (Some(old @ Value::Object(_)), Value::Object(inner)) => merge(old, inner, &name)?,
            _ => drop(target.insert(key.clone(), value.clone())),
        }
    }
    Ok(())
}

fn update_settings(a: &Args, job: &Job) -> Result<Value> {
    let changes = a.object("changes")?.filter(|c| !c.0.is_empty()).context("changes is missing.")?;
    let mut live = Live::open(job)?;
    let before = settings_of(&live.state.settings);
    let mut after = before.clone();
    merge(&mut after, &changes.0, "")?;
    let settings: Settings = serde_json::from_value(after).context("One of the values doesn't fit its setting")?;
    if !settings.clips_dir().is_absolute() {
        bail!("clips_dir needs to be a full path.");
    }
    if changes.has("voice_phrase") && crate::voice::too_short(&settings.voice_phrase) {
        bail!("The voice phrase is too short.");
    }
    let wanted = settings_of(&settings.clone().sanitized());
    if wanted == before {
        return Ok(json!({ "changed": {}, "note": "These settings were already in place." }));
    }
    live.send(&Request::ApplySettings { settings })?;
    live.wait(SWITCH, job, |s, _| (settings_of(&s.settings) != before && s.replay != ReplayState::Starting).then_some(Ok(())))?.context("Switchboard didn't confirm the change.")?;
    let now = settings_of(&live.state.settings);
    let changed: Map<String, Value> = now.as_object().into_iter().flatten().filter(|(k, v)| before.get(k.as_str()) != Some(v)).map(|(k, v)| (k.clone(), v.clone())).collect();
    Ok(json!({ "changed": changed, "instant_replay": status(&live.state)["instant_replay"] }))
}

fn list_sources(job: &Job) -> Result<Value> {
    let mut live = Live::open(job)?;
    live.send(&Request::RefreshDevices)?;
    live.wait(SETTLE, job, |s, _| (!s.codecs.is_empty() && !s.audio_devices.outputs.is_empty()).then_some(Ok(())))?;
    let s = &live.state;
    let apps: Vec<Value> = switchboard_capture::app_windows().iter().map(|w| json!({ "key": w.key, "name": w.title })).collect();
    let displays: Vec<Value> = s.displays.iter().map(|d| json!({ "display_index": d.index, "name": d.label(), "width": d.width, "height": d.height, "primary": d.primary })).collect();
    Ok(json!({ "displays": displays, "open_apps": apps, "sound": s.audio_devices, "codecs": s.codecs }))
}

fn launch(args: &[&str]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let exe = std::env::current_exe()?;
    let start = |flags: u32| Command::new(&exe).args(args).creation_flags(flags).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    start(DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| start(DETACHED_PROCESS)).context("Switchboard couldn't start")?;
    Ok(())
}

fn open_switchboard(job: &Job) -> Result<Value> {
    launch(&[])?;
    let deadline = std::time::Instant::now() + START;
    loop {
        match Live::open(job) {
            Ok(live) => return Ok(status(&live.state)),
            Err(e) if std::time::Instant::now() >= deadline => return Err(e),
            Err(_) => job.check()?,
        }
    }
}

fn restart(job: &Job) -> Result<Value> {
    let mut live = Live::open(job)?;
    if live.state.saving {
        bail!("A clip is being saved. Try again in a moment.");
    }
    live.send(&Request::RestartService)?;
    while live.wait(SETTLE, job, |_, _| None::<Result<()>>).is_ok_and(|_| false) {}
    drop(live);
    let deadline = std::time::Instant::now() + START;
    loop {
        match Live::open(job) {
            Ok(live) => return Ok(status(&live.state)),
            Err(e) if std::time::Instant::now() >= deadline => return Err(e),
            Err(_) => job.check()?,
        }
    }
}
