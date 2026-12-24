use serde_json::{Value, json};

use super::live::Live;
use super::tools::Args;
use super::{Failure, render, shelf, tools};
use crate::ui::task::Job;

const STATUS: &str = "switchboard://status";
const CLIPS: &str = "switchboard://clips";
const SETTINGS: &str = "switchboard://settings";
const FRAME: &str = "/frame";
const FRAME_WIDTH: i64 = 1280;

pub fn list() -> Value {
    json!([
        { "uri": STATUS, "name": "status", "title": "Status", "description": "What Switchboard is doing right now", "mimeType": "application/json" },
        { "uri": CLIPS, "name": "clips", "title": "Newest clips", "description": "The newest clips in the library", "mimeType": "application/json" },
        { "uri": SETTINGS, "name": "settings", "title": "Settings", "description": "Switchboard's current settings", "mimeType": "application/json" },
    ])
}

pub fn templates() -> Value {
    json!([
        { "uriTemplate": "switchboard://clips/{file}", "name": "clip", "title": "Clip details", "description": "Details and marked moments of one clip", "mimeType": "application/json" },
        { "uriTemplate": "switchboard://clips/{file}/frame", "name": "clip_frame", "title": "Picture from a clip", "description": "A picture from the middle of a clip", "mimeType": "image/jpeg" },
    ])
}

pub fn read(params: &Value, job: &Job) -> Result<Value, Failure> {
    let uri = params["uri"].as_str().unwrap_or_default();
    let failed = |e: anyhow::Error| Failure::new(-32603, format!("{e:#}"));
    let missing = |e: anyhow::Error| Failure { data: Some(json!({ "uri": uri })), ..Failure::params(format!("{e:#}")) };
    let found = match uri {
        STATUS => tools::status(&Live::open(job).map_err(failed)?.state),
        CLIPS => shelf::list(&Args::none()).map_err(failed)?,
        SETTINGS => tools::settings_of(&tools::current_settings(job)),
        _ => {
            let Some(rest) = uri.strip_prefix(CLIPS).and_then(|r| r.strip_prefix('/')) else {
                return Err(missing(anyhow::anyhow!("There is no resource at {uri}")));
            };
            let (file, frame) = rest.strip_suffix(FRAME).map_or((rest, false), |f| (f, true));
            let file = decoded(file);
            let clip = shelf::clip(&file).map_err(missing)?;
            if frame {
                let (ffmpeg, _) = shelf::tools_ready().map_err(failed)?;
                let jpeg = render::picture(&ffmpeg, &clip.path, clip.seconds().unwrap_or(0.0) / 2.0, FRAME_WIDTH).map_err(failed)?;
                return Ok(json!({ "contents": [{ "uri": uri, "mimeType": "image/jpeg", "blob": base64(&jpeg) }] }));
            }
            shelf::details(&file).map_err(failed)?
        }
    };
    Ok(json!({ "contents": [{ "uri": uri, "mimeType": "application/json", "text": found.to_string() }] }))
}

fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let pair = bytes.get(at + 1..at + 3).filter(|p| bytes[at] == b'%' && p.iter().all(u8::is_ascii_hexdigit));
        match pair.and_then(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok()) {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let packed = group.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - group.len()));
        for i in 0..4 {
            out.push(if i <= group.len() { LETTERS[(packed >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}
