use std::collections::HashSet;

use egui::{Align, Align2, CornerRadius, Layout, Sense, Ui, Vec2, pos2, vec2};
use switchboard_media::TrackRole;
use switchboard_project::{Project, Segment, now_ms, source_to_edited_ms};

use super::Editor;
use super::inspector::{heading, note};
use crate::library_index::EventMarker;
use crate::listen::{self, Found};
use crate::protocol::Request;
use crate::ui::App;
use crate::ui::grid::elided;
use crate::ui::library::duration_label;
use crate::ui::task::Task;
use crate::ui::theme::*;
use crate::ui::widgets::{self, Kind, button, check_circle, combo, icon};

const LEADS: [i64; 7] = [5, 10, 15, 20, 30, 45, 60];
const TAILS: [i64; 7] = [0, 3, 5, 10, 15, 20, 30];
const ROW_H: f32 = 34.0;
const LOUD_WINDOW_S: f64 = 1.5;
const LOUD_APART_S: f64 = 25.0;
const LOUD_LIMIT: usize = 30;
const LOUD_DEVIATIONS: f32 = 2.5;

pub struct Moments {
    pub list: Vec<EventMarker>,
    pub session: bool,
    pub game: String,
    skipped: HashSet<i64>,
    lead_s: i64,
    tail_s: i64,
    outcome: Option<String>,
    search: Option<Task<Vec<Found>>>,
}

impl Default for Moments {
    fn default() -> Self {
        Moments { list: Vec::new(), session: false, game: String::new(), skipped: HashSet::new(), lead_s: 20, tail_s: 5, outcome: None, search: None }
    }
}

impl Moments {
    pub fn stop_search(&mut self) {
        self.search = None;
    }

    pub fn searching(&self) -> bool {
        self.search.is_some()
    }

    fn picked(&self) -> impl Iterator<Item = &EventMarker> {
        self.list.iter().filter(|m| !self.skipped.contains(&m.offset_ms))
    }

    fn range(&self, at: i64, duration_ms: i64) -> (i64, i64) {
        let end = (at + self.tail_s * 1000).min(duration_ms);
        ((at - self.lead_s * 1000).clamp(0, (end - 100).max(0)), end)
    }

    fn separate_ranges(&self, duration_ms: i64) -> Vec<(i64, i64, i64)> {
        let mut ranges: Vec<(i64, i64, i64)> = Vec::new();
        for m in self.picked() {
            let (from, to) = self.range(m.offset_ms, duration_ms);
            match ranges.last_mut() {
                Some(last) if m.offset_ms <= last.1 => last.1 = last.1.max(to),
                _ => ranges.push((from, to, m.offset_ms)),
            }
        }
        ranges
    }

    fn joined_ranges(&self, duration_ms: i64) -> Vec<(i64, i64)> {
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for m in self.picked() {
            let (from, to) = self.range(m.offset_ms, duration_ms);
            match ranges.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => ranges.push((from, to)),
            }
        }
        ranges
    }
}

impl Editor {
    pub(super) fn has_moments(&self) -> bool {
        self.project().is_clip_edit() && (self.moments.session || !self.moments.list.is_empty())
    }

    pub(super) fn source_axis(&self, ms: i64) -> Option<f64> {
        let p = self.project();
        if p.is_clip_edit() && p.segments.len() == 1 {
            return Some(ms as f64);
        }
        let i = p.segments.iter().position(|s| (s.trim_start_ms..=s.trim_end_ms).contains(&ms))?;
        let s = &p.segments[i];
        Some(p.segment_starts()[i] as f64 + source_to_edited_ms(s.trim_start_ms as f64, ms as f64, s.edits()))
    }

    pub(in crate::ui) fn seek_source(&mut self, ms: i64) -> bool {
        let p = self.project();
        let Some(i) = p.segments.iter().position(|s| (s.trim_start_ms..=s.trim_end_ms).contains(&ms)) else { return false };
        let s = &p.segments[i];
        let out = p.segment_starts()[i] as f64 + source_to_edited_ms(s.trim_start_ms as f64, ms as f64, s.edits());
        self.seek(out, true);
        true
    }

    pub(super) fn step_moment(&mut self, forward: bool) {
        let now = self.playback.source_ms;
        let near = |m: &&EventMarker| (m.offset_ms as f64 - now).abs() > 1.0;
        let target = if forward {
            self.moments.list.iter().filter(near).find(|m| m.offset_ms as f64 > now)
        } else {
            self.moments.list.iter().rev().filter(near).find(|m| (m.offset_ms as f64) < now)
        };
        if let Some(at) = target.map(|m| m.offset_ms) {
            self.seek_source(at);
        }
    }

    fn duration_of_source(&self) -> i64 {
        self.project().segments.first().map_or(0, |s| s.source_duration_ms)
    }

    fn loud_moments(&self) -> Option<Vec<i64>> {
        let clip = &self.project().segments.first()?.clip_id;
        let waves = self.waveforms.get(clip)?;
        let tracks = &self.infos.get(clip)?.tracks;
        let voice = |t: usize| matches!(tracks.get(t).and_then(|t| t.role), Some(TrackRole::Microphone | TrackRole::Chat));
        let any_voice = (0..waves.len()).any(voice);
        let chosen: Vec<&Vec<f32>> = waves.iter().enumerate().filter(|(i, w)| !w.is_empty() && (voice(*i) || !any_voice)).map(|(_, w)| w).collect();
        let n = chosen.iter().map(|w| w.len()).min()?;
        let seconds = self.duration_of_source() as f64 / 1000.0;
        let per_second = n as f64 / seconds.max(1.0);
        let half = ((LOUD_WINDOW_S * per_second / 2.0).round() as usize).max(1);
        let mut sums = Vec::with_capacity(n + 1);
        sums.push(0.0f64);
        for i in 0..n {
            let energy: f32 = chosen.iter().map(|w| w[i].powf(1.0 / switchboard_media::SHAPE_EXPONENT)).sum();
            sums.push(sums[i] + energy as f64);
        }
        let level: Vec<f32> = (0..n)
            .map(|i| {
                let (a, b) = (i.saturating_sub(half), (i + half + 1).min(n));
                ((sums[b] - sums[a]) / (b - a) as f64) as f32
            })
            .collect();
        let heard: Vec<f32> = level.iter().copied().filter(|v| *v > 0.002).collect();
        if heard.is_empty() {
            return Some(Vec::new());
        }
        let mean = heard.iter().sum::<f32>() / heard.len() as f32;
        let deviation = (heard.iter().map(|v| (v - mean).powi(2)).sum::<f32>() / heard.len() as f32).sqrt();
        let threshold = mean + LOUD_DEVIATIONS * deviation;
        let mut order: Vec<usize> = (0..n).filter(|&i| level[i] > threshold).collect();
        order.sort_by(|a, b| level[*b].total_cmp(&level[*a]));
        let mut found: Vec<f64> = Vec::new();
        for i in order {
            let at = i as f64 / per_second;
            if found.iter().all(|f| (f - at).abs() >= LOUD_APART_S) {
                found.push(at);
                if found.len() == LOUD_LIMIT {
                    break;
                }
            }
        }
        Some(found.into_iter().map(|s| (s * 1000.0) as i64).collect())
    }
}

impl App {
    pub(in crate::ui) fn load_moments(&self, ed: &mut Editor) {
        let Some(file) = ed.project().source_clip_id.clone() else { return };
        ed.moments.list = self.lib.markers(&file);
        if let Some(c) = self.lib.find(&file) {
            ed.moments.session = c.session;
            ed.moments.game = c.game.clone();
        }
    }

    pub(in crate::ui) fn sample_moments(&self, ed: &mut Editor, filled: bool) {
        ed.moments.session = true;
        ed.tab = super::Tab::Moments;
        let length = ed.duration_of_source();
        ed.moments.list = [(8, "Moment"), (21, "Loud moment"), (24, "Moment"), (47, "Moment"), (63, "Loud moment"), (90, "Moment")]
            .into_iter()
            .filter(|_| filled)
            .map(|(at, label)| EventMarker { kind: "moment".into(), label: label.into(), offset_ms: length * at / 100 })
            .collect();
        ed.moments.skipped.extend(ed.moments.list.get(2).map(|m| m.offset_ms));
    }

    fn store_moments(&mut self, ed: &mut Editor) {
        ed.moments.list.sort_by_key(|m| m.offset_ms);
        let Some(file) = ed.project().source_clip_id.clone() else { return };
        if self.review_state.is_none() && !self.link.send(Request::SetMoments { file, events: ed.moments.list.clone() }) {
            ed.moments.outcome = Some("Not saved: Switchboard isn't running in the background.".into());
        }
    }

    pub(super) fn add_moment(&mut self, ed: &mut Editor) {
        if !ed.project().is_clip_edit() {
            return;
        }
        let at = ed.playback.source_ms.round() as i64;
        if ed.moments.list.iter().any(|m| (m.offset_ms - at).abs() < 250) {
            return;
        }
        ed.moments.outcome = None;
        ed.moments.list.push(EventMarker { kind: "moment".into(), label: "Moment".into(), offset_ms: at });
        self.store_moments(ed);
    }

    fn search_moments(&self, ed: &mut Editor) {
        let Some(clip) = ed.project().segments.first().map(|s| s.clip_id.clone()) else { return };
        let (Some(path), Some(info)) = (ed.paths.get(&clip).cloned(), ed.infos.get(&clip)) else { return };
        let roles: Vec<Option<TrackRole>> = info.tracks.iter().map(|t| t.role).collect();
        ed.moments.outcome = None;
        ed.moments.search = Some(Task::start(&self.ctx, "find-moments", move |job| listen::find(&path, &roles, job)));
    }

    pub(super) fn poll_search(&mut self, ed: &mut Editor) {
        let Some(result) = ed.moments.search.as_ref().and_then(Task::poll) else { return };
        ed.moments.search = None;
        match result {
            Ok(found) => self.add_found(ed, found, ""),
            Err(e) => {
                switchboard_log::log!("moments: listening failed: {e:#}");
                match ed.loud_moments() {
                    Some(loud) => {
                        let found = loud.into_iter().map(|at_ms| Found { at_ms, label: "Loud moment" }).collect();
                        self.add_found(ed, found, " Only loudness was checked, because the listening model couldn't be used.");
                    }
                    None => ed.moments.outcome = Some(format!("Couldn't listen to this recording: {e:#}.")),
                }
            }
        }
    }

    fn add_found(&mut self, ed: &mut Editor, found: Vec<Found>, aside: &str) {
        let apart = (LOUD_APART_S * 1000.0) as i64 / 2;
        let fresh: Vec<Found> = found.into_iter().filter(|f| ed.moments.list.iter().all(|m| (m.offset_ms - f.at_ms).abs() >= apart)).collect();
        let outcome = match fresh.len() {
            0 => "Nothing new stood out.".into(),
            1 => "Added 1 moment.".into(),
            n => format!("Added {n} moments."),
        };
        ed.moments.outcome = Some(outcome + aside);
        if fresh.is_empty() {
            return;
        }
        ed.moments.list.extend(fresh.into_iter().map(|f| EventMarker { kind: "loud".into(), label: f.label.into(), offset_ms: f.at_ms }));
        self.store_moments(ed);
    }

    fn cut_moments(&mut self, ed: &mut Editor, at: &[i64]) {
        let sent = at.iter().take_while(|at| self.cut_range(ed, **at)).count();
        ed.moments.outcome = Some(match sent {
            n if n == at.len() => "Saving to your clips.".into(),
            0 => "Switchboard isn't running in the background, so nothing was saved.".into(),
            n => format!("Switchboard stopped running in the background. {n} of {} were sent to save.", at.len()),
        });
    }

    fn cut_range(&mut self, ed: &Editor, at: i64) -> bool {
        let Some(file) = ed.project().source_clip_id.clone() else { return false };
        let (from_ms, to_ms) = ed.moments.range(at, ed.duration_of_source());
        let title = Some(format!("{} \u{b7} {}", ed.moments.game, duration_label(at as f64 / 1000.0)));
        self.review_state.is_some() || self.link.send(Request::CutClip { file, from_ms, to_ms, title })
    }

    pub(in crate::ui) fn montage_of_moments(&mut self, ed: &Editor) -> Option<Project> {
        let first = ed.project().segments.first()?.clone();
        let duration = first.source_duration_ms;
        let ranges = ed.moments.joined_ranges(duration);
        if ranges.is_empty() {
            return None;
        }
        let name = format!("{} \u{b7} best moments", ed.moments.game);
        let mut p = Project::montage(&name, &[], now_ms());
        p.segments = ranges
            .into_iter()
            .take(switchboard_project::MAX_SEGMENTS)
            .map(|(from, to)| {
                let mut s = Segment::new(&first.clip_id, duration, first.audio_track_levels.clone());
                s.trim_start_ms = from;
                s.trim_end_ms = to;
                s
            })
            .collect();
        p.refresh();
        Some(p)
    }

    pub(super) fn moments_tab(&mut self, ui: &mut Ui, ed: &mut Editor) {
        let duration = ed.duration_of_source();
        let total = ed.moments.list.len();
        heading(ui, "Moments", &if total == 0 { String::new() } else { total.to_string() });
        ui.horizontal_wrapped(|ui| {
            if button(ui, Kind::Secondary, Some(icon::ADD), "Add here", true).on_hover_text("Mark the playhead (M)").clicked() {
                self.add_moment(ed);
            }
            let ready = ed.moments.search.is_none() && ed.selected_info().is_some_and(|i| !i.tracks.is_empty());
            let hint = "Listens for laughing, shouting and everyone talking at once";
            if button(ui, Kind::Ghost, Some(icon::SEARCH), "Find moments", ready).on_hover_text(hint).clicked() {
                self.search_moments(ed);
            }
        });
        if let Some(search) = &ed.moments.search {
            ui.add_space(6.0);
            let (stage, fraction) = search.stage();
            if widgets::progress_row(ui, &stage, fraction) {
                ed.moments.search = None;
            }
            ui.add_space(4.0);
        }
        if let Some(file) = ed.project().source_clip_id.clone()
            && let Some((stage, fraction)) = self.vertical_busy(&file)
        {
            ui.add_space(6.0);
            if widgets::progress_row(ui, &stage, fraction) {
                self.cancel_vertical();
            }
            ui.add_space(4.0);
        }
        if let Some(text) = &ed.moments.outcome {
            ui.add_space(4.0);
            note(ui, text);
        }
        if total == 0 {
            ui.add_space(6.0);
            let key = self.state.as_ref().map(|s| s.settings.hotkey.clone()).filter(|k| !k.is_empty()).unwrap_or_else(|| "the save shortcut".into());
            note(ui, &format!("Press {key} while you record to mark a moment as it happens."));
            return;
        }
        ui.add_space(8.0);
        widgets::labeled_row(ui, "Keep", |ui| {
            combo("moment-lead", format!("{} s before", ed.moments.lead_s), 78.0).show_ui(ui, |ui| {
                for s in LEADS {
                    ui.selectable_value(&mut ed.moments.lead_s, s, format!("{s} s before"));
                }
            });
            combo("moment-tail", format!("{} s after", ed.moments.tail_s), 72.0).show_ui(ui, |ui| {
                for s in TAILS {
                    ui.selectable_value(&mut ed.moments.tail_s, s, format!("{s} s after"));
                }
            });
        });
        ui.add_space(8.0);

        let picked = ed.moments.picked().count();
        let ranges = ed.moments.joined_ranges(duration);
        let length: i64 = ranges.iter().map(|r| r.1 - r.0).sum();
        ui.horizontal(|ui| {
            if button(ui, Kind::Primary, Some(icon::MONTAGE), "Make montage", picked > 0).clicked() {
                self.open_next = self.montage_of_moments(ed);
            }
            let label = if picked == 1 { "Save 1 clip".to_string() } else { format!("Save {picked} clips") };
            if button(ui, Kind::Ghost, None, &label, picked > 0).on_hover_text("Saves each moment as its own clip, at full quality").clicked() {
                let at: Vec<i64> = ed.moments.picked().map(|m| m.offset_ms).collect();
                self.cut_moments(ed, &at);
            }
        });
        let vertical = button(ui, Kind::Ghost, None, "Vertical clips\u{2026}", picked > 0 && self.vertical_work.is_none());
        if vertical.on_hover_text("Makes 9:16 clips for TikTok, Shorts and Reels").clicked() {
            let ranges = ed.moments.separate_ranges(duration);
            self.ask_vertical(ed, ranges);
        }
        ui.add_space(4.0);
        let summary = if picked == 0 {
            "Pick at least one moment.".to_string()
        } else {
            format!("{picked} of {total} picked \u{b7} {}", duration_label(length as f64 / 1000.0))
        };
        ui.horizontal(|ui| {
            ui.set_min_height(30.0);
            note(ui, &summary);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let all = picked == total;
                if button(ui, Kind::Ghost, None, if all { "Pick none" } else { "Pick all" }, true).clicked() {
                    ed.moments.skipped = if all { ed.moments.list.iter().map(|m| m.offset_ms).collect() } else { HashSet::new() };
                }
            });
        });
        ui.add_space(4.0);

        let now = ed.playback.source_ms as i64;
        let mut remove = None;
        ui.spacing_mut().item_spacing.y = 2.0;
        for (i, m) in ed.moments.list.clone().into_iter().enumerate() {
            let (from, to) = ed.moments.range(m.offset_ms, duration);
            let (row, r) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
            if !ui.is_rect_visible(row) {
                continue;
            }
            let on = !ed.moments.skipped.contains(&m.offset_ms);
            let hot = ui.rect_contains_pointer(row);
            let current = (from..to).contains(&now);
            let fill = if current { INTERACTIVE } else if hot { SURFACE_2 } else { SURFACE_1 };
            ui.painter().rect_filled(row, CornerRadius::same(R_CONTROL), fill);
            let pick_rect = egui::Rect::from_center_size(pos2(row.left() + 16.0, row.center().y), Vec2::splat(28.0));
            let pick = ui.interact(pick_rect, r.id.with("pick"), Sense::click());
            pick.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, format!("Use moment {}", i + 1)));
            check_circle(ui, pick_rect.center(), 8.0, on);
            let name = if m.kind == "moment" && m.label == "Moment" { format!("Moment {}", i + 1) } else { m.label.clone() };
            let time = duration_label(m.offset_ms as f64 / 1000.0);
            let color = if on { TEXT } else { TEXT_DESCRIPTION };
            let text = elided(ui, &name, font(12.5), color, row.width() - 34.0 - 72.0);
            ui.painter().galley(pos2(row.left() + 34.0, row.center().y - text.size().y / 2.0), text, color);
            if hot {
                for (k, glyph, hint) in [(0, icon::DELETE, "Remove"), (1, icon::SAVE, "Save as a clip")] {
                    let rect = egui::Rect::from_center_size(pos2(row.right() - 16.0 - k as f32 * 28.0, row.center().y), Vec2::splat(26.0));
                    let b = ui.interact(rect, r.id.with(hint), Sense::click());
                    b.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, hint));
                    if b.hovered() {
                        ui.painter().rect_filled(rect, CornerRadius::same(R_CONTROL), HOVER);
                    }
                    let fg = if b.hovered() { TEXT } else { TEXT_SECONDARY };
                    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, font_icon(12.0), fg);
                    if b.on_hover_text(hint).clicked() {
                        if k == 0 {
                            remove = Some(i);
                        } else {
                            self.cut_moments(ed, &[m.offset_ms]);
                        }
                    }
                }
            } else {
                ui.painter().text(pos2(row.right() - 10.0, row.center().y), Align2::RIGHT_CENTER, time, font_mono(11.5), TEXT_DESCRIPTION);
            }
            r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &name));
            widgets::focus_ring(ui, &r, R_CONTROL);
            if pick.clicked() {
                if on {
                    ed.moments.skipped.insert(m.offset_ms);
                } else {
                    ed.moments.skipped.remove(&m.offset_ms);
                }
            } else if r.clicked() {
                if ed.seek_source(from) || ed.seek_source(m.offset_ms) {
                    if !ed.playback.playing {
                        ed.toggle_play();
                    }
                } else {
                    ed.moments.outcome = Some("That moment is outside the part you kept.".into());
                }
            }
        }
        if ed.moments.session {
            ui.add_space(12.0);
            let label = "Delete session, keep moments\u{2026}";
            if button(ui, Kind::Ghost, Some(icon::DELETE), label, picked > 0 && !ed.working()).on_hover_text("Saves the picked moments as clips, then deletes the long recording").clicked()
                && let Some(file) = ed.project().source_clip_id.clone()
            {
                let at = ed.moments.picked().map(|m| m.offset_ms).collect();
                self.ask_condense(&file, Some((ed.moments.lead_s * 1000, ed.moments.tail_s * 1000, at)));
            }
        }
        if let Some(i) = remove {
            let gone = ed.moments.list.remove(i);
            ed.moments.skipped.remove(&gone.offset_ms);
            ed.moments.outcome = None;
            self.store_moments(ed);
        }
    }
}
