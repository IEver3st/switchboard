use serde_json::{Value, json};

use super::Failure;

const LOOKS: Effect = Effect { reads: true, destroys: false, repeats: true };
const ADDS: Effect = Effect { reads: false, destroys: false, repeats: false };
const SETS: Effect = Effect { reads: false, destroys: false, repeats: true };
const REPLACES: Effect = Effect { reads: false, destroys: true, repeats: true };

struct Effect {
    reads: bool,
    destroys: bool,
    repeats: bool,
}

fn tool(name: &str, title: &str, description: &str, effect: Effect, options: Value, required: &[&str]) -> Value {
    let mut input = json!({ "type": "object", "properties": options, "additionalProperties": false });
    if !required.is_empty() {
        input["required"] = json!(required);
    }
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": input,
        "annotations": {
            "title": title,
            "readOnlyHint": effect.reads,
            "destructiveHint": effect.destroys,
            "idempotentHint": effect.repeats,
            "openWorldHint": false,
        },
    })
}

fn file() -> Value {
    json!({ "type": "string", "description": "The clip's file name, as list_clips gives it." })
}

fn seconds(about: &str) -> Value {
    json!({ "type": "number", "minimum": 0, "description": format!("{about}, in seconds from the start of the clip.") })
}

fn flag(about: &str) -> Value {
    json!({ "type": "boolean", "description": about })
}

fn text(about: &str) -> Value {
    json!({ "type": "string", "description": about })
}

fn whole(about: &str, from: i64, to: i64) -> Value {
    json!({ "type": "integer", "minimum": from, "maximum": to, "description": about })
}

fn choice(about: &str, choices: &[&str]) -> Value {
    json!({ "type": "string", "enum": choices, "description": about })
}

fn captions() -> Value {
    choice("Write what people say on the picture. highlight colors the word being said.", &["off", "highlight", "plain", "box"])
}

fn language() -> Value {
    let codes: Vec<&str> = crate::transcribe::LANGUAGES.iter().map(|l| l.0).collect();
    choice("The spoken language. Leave it out to use the caption language from the settings.", &codes)
}

fn fraction(about: &str) -> Value {
    json!({ "type": "number", "minimum": 0, "maximum": 1, "description": about })
}

fn level(about: &str) -> Value {
    whole(about, 0, 100)
}

pub fn tools() -> Value {
    let none = || json!({});
    json!([
        tool("get_status", "Get status", "What Switchboard is doing right now: Instant Replay, how many seconds are ready to save, the source being recorded, a running session, save by voice, and any problems.", LOOKS, none(), &[]),
        tool("save_clip", "Save clip", "Save the last seconds of gameplay from Instant Replay as a clip. Returns the new file once it is on disk.", ADDS, none(), &[]),
        tool("set_instant_replay", "Turn Instant Replay on or off", "Turn the rolling recording of the last seconds on or off. Turning it off drops what is in the buffer.", REPLACES, json!({ "enabled": flag("true turns it on.") }), &["enabled"]),
        tool("record_session", "Record a session", "Start or stop recording a whole session to one file. Stopping returns the finished file.", SETS, json!({ "recording": flag("true starts a session, false stops it.") }), &["recording"]),
        tool("mark_moment", "Mark this moment", "Mark the current spot in the session that is recording, so it is easy to find later.", ADDS, none(), &[]),
        tool("list_clips", "List clips", "Search the clip library. Newest first unless sort says otherwise. When next_offset is set, pass it as offset for the next page.", LOOKS, json!({
            "query": text("Words that need to be in the title, game or file name."),
            "game": text("Part of the game's name."),
            "kind": choice("manual clips were saved by the user, auto clips by Auto Capture, session files by session recording.", &["manual", "auto", "session"]),
            "favorites_only": flag("Only favorites."),
            "within_days": json!({ "type": "number", "minimum": 0, "description": "Only clips from the last this many days." }),
            "sort": choice("Order of the results.", &["newest", "oldest", "longest", "shortest", "largest", "smallest"]),
            "offset": json!({ "type": "integer", "minimum": 0, "description": "How many results to skip." }),
            "limit": whole("How many to return. 25 unless given.", 1, 200),
        }), &[]),
        tool("get_clip", "Get clip details", "Everything known about one clip: length, size, video, sound tracks, marked moments, and whether a saved project uses it.", LOOKS, json!({ "file": file() }), &["file"]),
        tool("view_clip", "Look at a clip", "See pictures from a clip. Give exact times, or a range that is covered evenly. Start wide, then look closer at the interesting part.", LOOKS, json!({
            "file": file(),
            "times": json!({ "type": "array", "items": { "type": "number", "minimum": 0 }, "maxItems": 12, "description": "Exact times in seconds. Replaces start, end and count." }),
            "start": seconds("Start of the range"),
            "end": seconds("End of the range"),
            "count": whole("How many pictures to take from the range. 6 unless given.", 1, 12),
            "width": whole("Picture width in pixels. 640 unless given; use more to read small text.", 160, 1920),
        }), &["file"]),
        tool("transcribe_clip", "Transcribe a clip", "Write down what is said in a clip, with times and who spoke: the user or their friends. Runs on this PC and can take a while for long recordings, so give a range when you can.", LOOKS, json!({
            "file": file(), "start": seconds("Start of the range"), "end": seconds("End of the range"), "language": language(),
        }), &["file"]),
        tool("find_moments", "Find moments", "Listen through a clip for laughing, shouting and loud parts. Returns times worth looking at. It saves nothing; use set_moments to keep them.", LOOKS, json!({ "file": file() }), &["file"]),
        tool("update_clip", "Rename or favorite a clip", "Change a clip's title or favorite mark. The file keeps its name.", SETS, json!({
            "file": file(), "title": text("The new title. An empty title brings back the automatic one."), "favorite": flag("Whether it is a favorite."),
        }), &["file"]),
        tool("set_moments", "Mark moments in a clip", "Add marked moments to a clip's timeline.", REPLACES, json!({
            "file": file(),
            "moments": json!({ "type": "array", "items": { "type": "object", "properties": { "at": seconds("Where it happens"), "label": text("A short name.") }, "required": ["at"], "additionalProperties": false } }),
            "keep_existing": flag("false replaces the moments the clip already has. true unless given."),
        }), &["file", "moments"]),
        tool("cut_clip", "Save part of a clip", "Save one part of a clip or session as a new clip, without losing quality. The original stays. The start can move slightly earlier to the nearest key frame.", ADDS, json!({
            "file": file(), "start": seconds("Start of the part"), "end": seconds("End of the part"), "title": text("Title of the new clip."),
        }), &["file", "start", "end"]),
        tool("export_video", "Export a video", "Make a new MP4 from parts of one or more clips in order, or from a saved project. Can fit a file size, change the shape, and add captions. Never changes the originals.", ADDS, json!({
            "clips": json!({ "type": "array", "minItems": 1, "maxItems": 100, "description": "The parts, in order. Use this or project_id.", "items": { "type": "object", "required": ["file"], "additionalProperties": false, "properties": {
                "file": file(),
                "start": seconds("Start of the part"),
                "end": seconds("End of the part"),
                "speed": json!({ "type": "number", "minimum": 0.25, "maximum": 4, "description": "1 is normal speed." }),
                "mute": flag("Leave out this part's sound."),
                "levels": json!({ "type": "object", "additionalProperties": false, "description": "Loudness of each track in percent.", "properties": { "game": level("Game sound."), "chat": level("Friends' voices."), "microphone": level("The user's voice.") } }),
            } } }),
            "project_id": text("A saved project from list_projects. Use this or clips."),
            "name": text("Name of the video."),
            "canvas": choice("Shape of the video.", &["original", "16:9", "9:16", "1:1", "4:5"]),
            "max_megabytes": json!({ "type": "integer", "minimum": 1, "description": "Keep the file below this size, for example 10 for Discord." }),
            "captions": captions(),
            "language": language(),
            "save_to": text("Full path of an existing folder. Leave it out to add the video to the clip library."),
        }), &[]),
        tool("make_vertical_clips", "Make vertical clips", "Turn a clip, or parts of it, into 9:16 videos for TikTok, Shorts and Reels.", ADDS, json!({
            "file": file(),
            "ranges": json!({ "type": "array", "maxItems": 100, "description": "One video per range. The whole clip unless given.", "items": { "type": "object", "properties": { "start": seconds("Start"), "end": seconds("End") }, "additionalProperties": false } }),
            "layout": choice("gameplay fills the frame with part of the picture, whole_screen shows all of it, facecam puts the camera above the gameplay.", &["gameplay", "whole_screen", "facecam"]),
            "position": fraction("Which part of the picture gameplay shows: 0 is the left edge, 0.5 the middle, 1 the right edge."),
            "facecam": json!({ "type": "object", "additionalProperties": false, "description": "Where the camera is in the picture, as fractions of its size. view_clip shows where it sits.", "properties": {
                "x": fraction("Left edge."), "y": fraction("Top edge."), "width": fraction("Width."), "height": fraction("Height."),
                "share": json!({ "type": "number", "minimum": 0.2, "maximum": 0.6, "description": "How much of the video's height the camera takes." }),
            } }),
            "captions": captions(),
            "language": language(),
        }), &["file"]),
        tool("delete_clips", "Delete clips", "Move clips to the Windows Recycle Bin. Only do this when the user asked for these clips to go. Clips that saved projects use are kept unless even_if_used is true.", REPLACES, json!({
            "files": json!({ "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 100, "description": "File names from list_clips." }),
            "even_if_used": flag("Also delete clips that saved projects use. Those projects lose their footage."),
        }), &["files"]),
        tool("list_projects", "List projects", "Saved montages and clip edits, newest first. export_video can export them.", LOOKS, none(), &[]),
        tool("get_settings", "Get settings", "All of Switchboard's settings with their current values.", LOOKS, none(), &[]),
        tool("update_settings", "Change settings", "Change settings. Pass only what should change, with the names and shapes get_settings returns. Changing the source, video or sound restarts Instant Replay and empties its buffer.", REPLACES, json!({
            "changes": json!({ "type": "object", "description": "For example {\"replay_seconds\": 60, \"voice_phrase\": \"save that\"}." }),
        }), &["changes"]),
        tool("list_sources", "List sources", "The displays, open apps, sound devices and video codecs this PC can record with. Use these values with update_settings.", LOOKS, none(), &[]),
        tool("open_switchboard", "Open Switchboard", "Open Switchboard's window, starting it first if it isn't running. The window can appear over a game, so only use it when the user wants it or Switchboard isn't running.", SETS, none(), &[]),
        tool("restart_switchboard", "Restart Switchboard", "Restart the recorder when it reports a problem. The replay buffer is lost.", REPLACES, none(), &[]),
        tool("get_diagnostics", "Get diagnostics", "A technical report with versions, hardware and recent log lines, for working out a problem.", LOOKS, none(), &[]),
    ])
}

pub fn options(name: &str) -> Option<Vec<String>> {
    let all = tools();
    let found = all.as_array()?.iter().find(|t| t["name"] == name)?;
    Some(found["inputSchema"]["properties"].as_object()?.keys().cloned().collect())
}

struct Prompt {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    argument: (&'static str, &'static str, bool),
    text: fn(&str) -> String,
}

const PROMPTS: [Prompt; 4] = [
    Prompt {
        name: "best_moments",
        title: "Find the best moments",
        description: "Go through a recording and save its best parts as clips",
        argument: ("file", "The recording to go through. The newest one unless given.", false),
        text: |file| {
            let which = if file.is_empty() { "my newest recording (list_clips)".into() } else { format!("\u{201c}{file}\u{201d}") };
            format!("Find the best moments in {which}. Use find_moments and its marked moments first, then check each candidate with view_clip and transcribe_clip on a short range around it. Show me the ones worth keeping with times and one line on why, and ask before you save them with cut_clip.")
        },
    },
    Prompt {
        name: "vertical_clip",
        title: "Make a vertical clip",
        description: "Turn a clip into a captioned 9:16 video",
        argument: ("file", "The clip to use.", true),
        text: |file| format!("Make a vertical video from \u{201c}{file}\u{201d}. Look at it with view_clip to find the action and see whether there is a facecam, pick the strongest part, and use make_vertical_clips with captions. Look at the result before you call it done."),
    },
    Prompt {
        name: "montage",
        title: "Make a montage",
        description: "Put recent clips together in one video",
        argument: ("about", "What the montage is about, such as a game or a week.", false),
        text: |about| {
            let about = if about.is_empty() { "my best clips from the last week".into() } else { about.to_string() };
            format!("Make a montage of {about}. Find candidates with list_clips, look at them with view_clip, trim each to its strongest part, and tell me the order you plan. Once I agree, export it with export_video.")
        },
    },
    Prompt {
        name: "name_clips",
        title: "Name my clips",
        description: "Give untitled clips short, clear titles",
        argument: ("game", "Only clips from this game.", false),
        text: |game| {
            let which = if game.is_empty() { "recent clips".into() } else { format!("recent {game} clips") };
            format!("Give my {which} short titles that say what happens in them. Use list_clips, look at each with view_clip and transcribe_clip where speech matters, show me the list, and set the titles with update_clip once I agree. Leave titles I wrote myself alone.")
        },
    },
];

pub fn prompts() -> Value {
    PROMPTS
        .iter()
        .map(|p| {
            let (name, about, required) = p.argument;
            json!({ "name": p.name, "title": p.title, "description": p.description, "arguments": [{ "name": name, "description": about, "required": required }] })
        })
        .collect()
}

pub fn prompt(name: &str, arguments: &Value) -> Result<Value, Failure> {
    let p = PROMPTS.iter().find(|p| p.name == name).ok_or_else(|| Failure::params(format!("Unknown prompt: {name}")))?;
    let (argument, _, required) = p.argument;
    let given = arguments[argument].as_str().unwrap_or_default().trim();
    if required && given.is_empty() {
        return Err(Failure::params(format!("{argument} is missing.")));
    }
    Ok(json!({ "description": p.description, "messages": [{ "role": "user", "content": { "type": "text", "text": (p.text)(given) } }] }))
}
