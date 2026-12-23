//! Per-clip metadata the files can't carry: favorite, custom title, how it
//! was captured, and game events. Owned and written by the background
//! service; the window reads it and asks the service to change it.
//! Keyed by file name so the clips folder can move.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use switchboard_project::files;

use crate::settings::{data_dir, keep_damaged};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureSource {
    #[default]
    Manual,
    Auto,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventMarker {
    /// kill, headshot, multi-kill, assist, death, round-win, match-win, objective, highlight ...
    pub kind: String,
    pub label: String,
    /// Offset from the start of the clip.
    pub offset_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub source: CaptureSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<EventMarker>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LibraryIndex {
    #[serde(default)]
    pub clips: BTreeMap<String, ClipMeta>,
    #[serde(skip)]
    unread: bool,
}

pub fn index_path() -> PathBuf {
    data_dir().join("library.json")
}

impl LibraryIndex {
    pub fn load() -> LibraryIndex {
        let read = files::read(&index_path());
        let unread = read.is_err();
        let Ok(Some(bytes)) = read else { return LibraryIndex { unread, ..Default::default() } };
        serde_json::from_slice(&bytes).unwrap_or_else(|_| LibraryIndex::readable_part(&bytes))
    }

    fn readable_part(bytes: &[u8]) -> LibraryIndex {
        let Ok(mut raw) = serde_json::from_slice::<serde_json::Value>(bytes) else { return LibraryIndex::default() };
        let Some(clips) = raw.get_mut("clips").and_then(|c| c.as_object_mut()).map(std::mem::take) else { return LibraryIndex::default() };
        LibraryIndex { clips: clips.into_iter().filter_map(|(file, meta)| Some((file, serde_json::from_value(meta).ok()?))).collect(), unread: false }
    }

    pub fn repair() {
        let path = index_path();
        let Ok(Some(bytes)) = files::read(&path) else { return };
        if serde_json::from_slice::<LibraryIndex>(&bytes).is_err() && keep_damaged(&path).is_ok() {
            let _ = LibraryIndex::readable_part(&bytes).save();
        }
    }

    pub fn save(&mut self) -> std::io::Result<()> {
        if self.unread {
            let known = LibraryIndex::load();
            if known.unread {
                return Err(std::io::Error::other("the clip index is in use by another app"));
            }
            for (file, meta) in known.clips {
                self.clips.entry(file).or_insert(meta);
            }
            self.unread = false;
        }
        files::write(&index_path(), &serde_json::to_vec(self).map_err(std::io::Error::other)?)
    }

    pub fn get(&self, file: &str) -> Option<&ClipMeta> {
        self.clips.get(file)
    }

    pub fn entry(&mut self, file: &str) -> &mut ClipMeta {
        self.clips.entry(file.to_string()).or_default()
    }

    /// Drops entries whose files no longer exist in `dir`.
    pub fn prune(&mut self, dir: &std::path::Path) -> bool {
        let before = self.clips.len();
        self.clips.retain(|name, _| dir.join(name).exists());
        self.clips.len() != before
    }
}

/// Validated title: trimmed, printable, 1..=120 characters.
pub fn clean_title(t: &str) -> Option<String> {
    let t: String = t.trim().chars().filter(|c| !c.is_control()).take(120).collect();
    (!t.is_empty()).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_trimmed_and_bounded() {
        assert_eq!(clean_title("  Ace  ").as_deref(), Some("Ace"));
        assert_eq!(clean_title("   "), None);
        assert_eq!(clean_title(&"x".repeat(500)).map(|s| s.len()), Some(120));
    }

    #[test]
    fn missing_fields_default() {
        let m: ClipMeta = serde_json::from_str(r#"{"favorite":true}"#).unwrap();
        assert!(m.favorite && m.source == CaptureSource::Manual && m.events.is_empty());
    }
}
