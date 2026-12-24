//! Drafts and imported music, persisted as one manifest written atomically.
//! Unkept drafts expire `DRAFT_RETENTION_MS` after their last save.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{AudioAsset, DRAFT_RETENTION_MS, Project, files};

const MAX_DRAFTS: usize = 500;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema_version: u32,
    #[serde(default)]
    assets: Vec<AudioAsset>,
    #[serde(default)]
    drafts: Vec<Project>,
}

pub struct Store {
    dir: PathBuf,
    manifest: Manifest,
    unread: bool,
}

const SET_ASIDE: &str = "manifest.invalid-";

pub struct ClipsInUse(Vec<String>);

impl ClipsInUse {
    pub fn contains(&self, file: &str) -> bool {
        let file = file.to_lowercase();
        self.0.iter().any(|manifest| manifest.contains(&file))
    }
}

pub fn clips_in_use(dir: &Path) -> Result<ClipsInUse> {
    let mut manifests = Vec::new();
    if let Some(bytes) = files::read(&dir.join("manifest.json"))? {
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        manifests.push(serde_json::to_string(&manifest.drafts)?.to_lowercase());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ClipsInUse(manifests)),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(SET_ASIDE)
            && let Some(bytes) = files::read(&entry.path())?
        {
            manifests.push(String::from_utf8_lossy(&bytes).to_lowercase());
        }
    }
    Ok(ClipsInUse(manifests))
}

fn load(dir: &Path) -> std::io::Result<Manifest> {
    let path = dir.join("manifest.json");
    let Some(bytes) = files::read(&path)? else { return Ok(Manifest::default()) };
    match serde_json::from_slice::<Manifest>(&bytes) {
        Ok(mut m) => {
            m.drafts = m.drafts.into_iter().map(Project::sanitized).collect();
            Ok(m)
        }
        Err(_) => std::fs::rename(&path, dir.join(format!("{SET_ASIDE}{}.json", crate::now_ms()))).map(|()| Manifest::default()),
    }
}

impl Store {
    /// Opens `dir/manifest.json`. A corrupt manifest is set aside, not lost.
    pub fn open(dir: &Path) -> Store {
        let loaded = load(dir);
        Store { dir: dir.to_path_buf(), unread: loaded.is_err(), manifest: loaded.unwrap_or_default() }
    }

    pub fn audio_dir(&self) -> PathBuf {
        self.dir.join("audio")
    }

    /// Drafts newest first, after dropping expired unkept ones.
    pub fn drafts(&mut self, now: i64) -> &[Project] {
        let before = self.manifest.drafts.len();
        self.manifest.drafts.retain(|d| d.is_kept() || now - d.updated_at < DRAFT_RETENTION_MS);
        if self.manifest.drafts.len() != before {
            let _ = self.flush();
        }
        self.manifest.drafts.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        &self.manifest.drafts
    }

    pub fn projects(&self) -> &[Project] {
        &self.manifest.drafts
    }

    pub fn find_for_clip(&self, clip_id: &str) -> Option<&Project> {
        self.manifest.drafts.iter().find(|d| d.source_clip_id.as_deref() == Some(clip_id))
    }

    pub fn save(&mut self, mut project: Project, now: i64) -> Result<()> {
        project.updated_at = now;
        project.refresh();
        match self.manifest.drafts.iter_mut().find(|d| d.id == project.id) {
            Some(d) => *d = project,
            None => self.manifest.drafts.push(project),
        }
        if self.manifest.drafts.len() > MAX_DRAFTS {
            // Drop the oldest unkept drafts first.
            self.manifest.drafts.sort_by_key(|d| (d.is_kept(), d.updated_at));
            let unkept = self.manifest.drafts.iter().filter(|d| !d.is_kept()).count();
            let excess = (self.manifest.drafts.len() - MAX_DRAFTS).min(unkept.saturating_sub(1));
            self.manifest.drafts.drain(..excess);
        }
        self.flush()
    }

    pub fn delete(&mut self, id: &str) -> Result<()> {
        self.manifest.drafts.retain(|d| d.id != id);
        self.flush()
    }

    pub fn add_asset(&mut self, asset: AudioAsset) -> Result<()> {
        self.manifest.assets.retain(|a| a.id != asset.id);
        self.manifest.assets.push(asset);
        self.flush()
    }

    fn flush(&mut self) -> Result<()> {
        if self.unread {
            let Manifest { assets, drafts, .. } = load(&self.dir).context("your projects file is in use by another app")?;
            let new = |id: &str, ids: &[String]| !ids.iter().any(|i| i == id);
            let (known_assets, known): (Vec<_>, Vec<_>) = (
                self.manifest.assets.iter().map(|a| a.id.clone()).collect(),
                self.manifest.drafts.iter().map(|d| d.id.clone()).collect(),
            );
            self.manifest.assets.extend(assets.into_iter().filter(|a| new(&a.id, &known_assets)));
            self.manifest.drafts.extend(drafts.into_iter().filter(|d| new(&d.id, &known)));
            self.unread = false;
        }
        let mut m = self.manifest.clone();
        m.schema_version = 1;
        Ok(files::write(&self.dir.join("manifest.json"), &serde_json::to_vec(&m)?)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_persist_and_unkept_ones_expire() {
        let dir = std::env::temp_dir().join(format!("sb-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Store::open(&dir);
        let mut kept = Project::for_clip("a", "A", 10_000, None, 0);
        kept.kept = Some(true);
        let loose = Project::for_clip("b", "B", 10_000, None, 0);
        s.save(kept, 1_000).unwrap();
        s.save(loose, 1_000).unwrap();
        let mut s = Store::open(&dir);
        assert_eq!(s.drafts(2_000).len(), 2);
        assert_eq!(s.drafts(1_000 + DRAFT_RETENTION_MS + 1).len(), 1);
        assert!(s.find_for_clip("a").is_some());
        std::fs::write(dir.join("manifest.json"), b"{broken").unwrap();
        let mut s = Store::open(&dir);
        assert!(s.drafts(0).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
