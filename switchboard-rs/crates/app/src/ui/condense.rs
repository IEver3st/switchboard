use std::path::PathBuf;
use std::time::Instant;

use egui::{CornerRadius, Frame, Margin, RichText};
use switchboard_project::now_ms;

use super::library::{bytes_label, duration_label};
use super::theme::*;
use super::widgets::{Kind, button, icon};
use super::{App, Notice};
use crate::protocol::{CondensedPart, Request, SessionPart};

const LEAD_MS: i64 = 20_000;
const TAIL_MS: i64 = 5_000;
const ONE_FRAME_MS: i64 = 40;

pub(super) struct Condense {
    path: PathBuf,
    file: String,
    parts: Vec<SessionPart>,
    moments: usize,
    in_montages: usize,
    kept_edit: bool,
    pub(super) working: bool,
}

impl App {
    pub(in crate::ui) fn ask_condense(&mut self, file: &str, picked: Option<(i64, i64, Vec<i64>)>) {
        if self.vertical_busy(file).is_some() {
            self.tell(false, "Vertical clips are still being made from this session. Delete it when they're done.".into());
            return;
        }
        let Some(clip) = self.lib.find(file) else { return };
        let (lead, tail, mut picked) = picked.unwrap_or_else(|| (LEAD_MS, TAIL_MS, self.lib.markers(file).iter().map(|m| m.offset_ms).collect()));
        picked.sort_unstable();
        let duration = clip.seconds().map_or(i64::MAX, |s| (s * 1000.0) as i64);
        let mut ranges: Vec<(i64, i64, i64)> = Vec::new();
        for at in picked {
            let (from, to) = ((at - lead).max(0), (at + tail).min(duration));
            if from >= to {
                continue;
            }
            match ranges.last_mut() {
                Some(r) if from <= r.1 => r.1 = r.1.max(to),
                _ => ranges.push((from, to, at)),
            }
        }
        let game = clip.game.clone();
        let mut parts: Vec<SessionPart> = ranges
            .into_iter()
            .map(|(from_ms, to_ms, at)| SessionPart {
                from_ms,
                to_ms,
                title: Some(format!("{game} \u{b7} {}", duration_label(at as f64 / 1000.0))),
            })
            .collect();
        let moments = parts.len();
        let (mut in_montages, mut kept_edit) = (0, false);
        for p in self.store.drafts(now_ms()) {
            if p.source_clip_id.as_deref() == Some(file) {
                kept_edit |= p.is_kept();
                continue;
            }
            for s in p.segments.iter().filter(|s| s.clip_id == file) {
                in_montages += 1;
                parts.push(SessionPart { from_ms: s.trim_start_ms, to_ms: s.trim_end_ms, title: Some(format!("{} \u{b7} part {in_montages}", p.name)) });
            }
        }
        let path = clip.path.clone();
        self.condense = Some(Condense { path, file: file.to_string(), parts, moments, in_montages, kept_edit, working: false });
    }

    pub(super) fn condense_dialog(&mut self, ctx: &egui::Context) {
        let Some(c) = &self.condense else { return };
        let bytes = self.lib.find(&c.file).map_or(0, |f| f.bytes);
        let (mut close, mut go) = (false, false);
        let modal = egui::Modal::new(egui::Id::new("condense"))
            .frame(
                Frame::new()
                    .fill(SURFACE_1)
                    .corner_radius(CornerRadius::same(R_OVERLAY))
                    .inner_margin(Margin::same(20))
                    .shadow(ctx.global_style().visuals.popup_shadow),
            )
            .show(ctx, |ui| {
                ui.set_width(400.0);
                let line = |ui: &mut egui::Ui, text: &str, color| {
                    ui.label(RichText::new(text).font(font(12.5)).color(color));
                    ui.add_space(4.0);
                };
                ui.label(RichText::new("Delete this session and keep its moments?").font(font_strong(15.0)).color(TEXT));
                ui.add_space(6.0);
                let saved = if c.moments == 1 { "1 clip is saved first, at full quality.".into() } else { format!("{} clips are saved first, at full quality.", c.moments) };
                line(ui, &saved, TEXT_SECONDARY);
                if c.in_montages > 0 {
                    line(ui, "Montages that use this session keep working. The parts they use are saved as clips too.", TEXT_SECONDARY);
                }
                if c.kept_edit {
                    line(ui, "Your kept edit of the whole session goes with it.", WARNING);
                }
                line(ui, &format!("This frees {} and can't be undone.", bytes_label(bytes)), TEXT_SECONDARY);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let label = if c.working { "Saving clips\u{2026}" } else { "Delete session" };
                    go = button(ui, Kind::Danger, Some(icon::DELETE), label, !c.working).clicked();
                    let cancel = button(ui, Kind::Secondary, None, "Cancel", !c.working);
                    close = cancel.clicked();
                    if ui.memory(|m| m.focused().is_none()) {
                        cancel.request_focus();
                    }
                });
            });
        if go && self.review_state.is_none() {
            let sent = self.link.send(Request::CondenseSession { file: c.file.clone(), parts: c.parts.clone() });
            if sent {
                self.condense.as_mut().unwrap().working = true;
            } else {
                self.condense = None;
                self.tell(false, "Switchboard isn't running in the background, so nothing was deleted.".into());
            }
        } else if (close || modal.should_close()) && !self.condense.as_ref().is_some_and(|c| c.working) {
            self.condense = None;
        }
    }

    pub(super) fn condensed(&mut self, file: &str, saved: &[CondensedPart], problem: Option<String>) {
        let Some(c) = self.condense.take_if(|c| c.file == file && c.working) else { return };
        self.lib.refresh();
        if let Some(problem) = problem {
            self.tell(false, format!("The session wasn't deleted. {problem}"));
            return;
        }
        if self.editor.as_ref().is_some_and(|e| e.project().segments.iter().any(|s| s.clip_id == file)) {
            self.close_editor();
        }
        let now = now_ms();
        let mut own = Vec::new();
        let projects: Vec<_> = self.store.drafts(now).iter().filter(|p| p.segments.iter().any(|s| s.clip_id == file)).cloned().collect();
        for mut p in projects {
            if p.source_clip_id.as_deref() == Some(file) {
                own.push(p.id);
                continue;
            }
            for s in p.segments.iter_mut().filter(|s| s.clip_id == file) {
                let covering = |part: &&CondensedPart| {
                    let end = part.from_ms - part.lead_ms + (part.seconds as f64 * 1000.0) as i64;
                    part.from_ms <= s.trim_start_ms && end >= s.trim_end_ms - ONE_FRAME_MS
                };
                let exact = saved.iter().find(|part| part.from_ms == s.trim_start_ms && covering(part));
                let Some(part) = exact.or_else(|| saved.iter().find(covering)) else {
                    self.tell(false, format!("The session wasn't deleted because \u{201c}{}\u{201d} still uses it.", p.name));
                    return;
                };
                s.moved_to(&part.file, part.from_ms - part.lead_ms, (part.seconds as f64 * 1000.0).round() as i64);
            }
            if let Err(e) = self.store.save(p, now) {
                self.tell(false, format!("The session wasn't deleted: {e:#}"));
                return;
            }
        }
        let bytes = self.lib.find(file).map_or(0, |f| f.bytes);
        let removed = match std::fs::remove_file(&c.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
        match removed {
            Ok(()) => {
                for id in own {
                    let _ = self.store.delete(&id);
                }
                self.lib.remove(&[c.path]);
                self.link.send(Request::PruneLibrary);
                self.tell(true, format!("Session deleted \u{b7} {} freed", bytes_label(bytes)));
            }
            Err(e) => self.tell(false, format!("The clips are saved, but the session couldn't be deleted: {e}")),
        }
    }

    pub(super) fn condense_interrupted(&mut self) {
        if self.condense.take_if(|c| c.working).is_some() {
            self.tell(false, "Switchboard restarted before the clips were saved, so the session wasn't deleted.".into());
        }
    }

    pub(in crate::ui) fn tell(&mut self, ok: bool, text: String) {
        self.notice = Some(Notice { ok, text, path: None, undo: None, at: Instant::now() });
    }
}
