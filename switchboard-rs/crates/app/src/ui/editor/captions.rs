use egui::{CornerRadius, Sense, Ui, Vec2, pos2, vec2};
use switchboard_media::{MediaInfo, TrackRole};
use switchboard_project::{CaptionLine, CaptionStyle, CaptionWord, Captions, Segment, Speaker, TextSize, source_to_edited_ms, uuid};

use super::Editor;
use super::inspector::{heading, note};
use super::timeline::role_label;
use crate::transcribe::{self, LANGUAGES, Part, Transcript};
use crate::ui::App;
use crate::ui::grid::elided;
use crate::ui::library::duration_label;
use crate::ui::task::Task;
use crate::ui::theme::*;
use crate::ui::widgets::{self, Kind, button, combo, icon, segmented, toggle};

const ROW_H: f32 = 32.0;
const LONG_MS: i64 = 15 * 60_000;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Voice {
    Microphone,
    Chat,
    Other,
}

fn voice(role: Option<TrackRole>) -> Voice {
    match role {
        Some(TrackRole::Microphone) => Voice::Microphone,
        Some(TrackRole::Chat) => Voice::Chat,
        _ => Voice::Other,
    }
}

#[derive(Default)]
pub struct CaptionPanel {
    task: Option<Task<Vec<Transcript>>>,
    asking: bool,
    outcome: Option<String>,
    chosen: Option<Vec<Voice>>,
    editing: Option<(String, String)>,
}

pub fn heard_tracks(segment: &Segment, info: &MediaInfo) -> Vec<(usize, Option<Speaker>)> {
    let voices: Vec<Voice> = info.tracks.iter().map(|t| voice(t.role)).collect();
    let talk = voices.iter().any(|v| *v != Voice::Other);
    chosen_tracks(segment, info, &|v| if talk { v != Voice::Other } else { true })
}

fn chosen_tracks(segment: &Segment, info: &MediaInfo, wanted: &dyn Fn(Voice) -> bool) -> Vec<(usize, Option<Speaker>)> {
    let audible = |t: usize| !segment.muted && segment.level(t) > 0.0;
    info.tracks
        .iter()
        .enumerate()
        .filter(|(i, t)| audible(*i) && wanted(voice(t.role)))
        .map(|(i, t)| (i, transcribe::speaker(t.role)))
        .collect()
}

impl Editor {
    pub fn working(&self) -> bool {
        self.caption_panel.task.is_some() || self.moments.searching()
    }

    pub(super) fn captioning(&self) -> bool {
        self.caption_panel.task.is_some()
    }

    pub(super) fn stop_work(&mut self) {
        self.caption_panel.task = None;
        self.moments.stop_search();
    }

    fn captions(&self) -> Option<&Captions> {
        self.project().segments.iter().filter_map(|s| s.edits()?.captions.as_ref()).find(|c| !c.lines.is_empty())
    }

    fn change_captions(&mut self, key: &'static str, f: impl Fn(&mut Captions)) {
        self.state.change(key, |p| {
            for e in p.segments.iter_mut().filter_map(|s| s.video_edits.as_mut()) {
                if let Some(c) = &mut e.captions {
                    f(c);
                    if c.lines.is_empty() {
                        e.captions = None;
                    }
                }
            }
            for s in &mut p.segments {
                if s.video_edits.as_ref().is_some_and(|e| e.is_empty()) {
                    s.video_edits = None;
                }
            }
        });
    }

    fn voices(&self) -> Vec<(Voice, String)> {
        let mut found: Vec<(Voice, String)> = Vec::new();
        for s in &self.project().segments {
            for (i, t) in self.infos.get(&s.clip_id).iter().flat_map(|i| i.tracks.iter().enumerate()) {
                let v = voice(t.role);
                if found.iter().all(|(k, _)| *k != v) {
                    found.push((v, role_label(t.role, &t.title, i)));
                }
            }
        }
        found.sort_by_key(|(v, _)| match v {
            Voice::Microphone => 0,
            Voice::Chat => 1,
            Voice::Other => 2,
        });
        found
    }

    fn caption_parts(&self, chosen: &[Voice]) -> Vec<Part> {
        self.project()
            .segments
            .iter()
            .filter_map(|s| {
                let tracks = chosen_tracks(s, self.infos.get(&s.clip_id)?, &|v| chosen.contains(&v));
                let path = self.paths.get(&s.clip_id)?.clone();
                (!tracks.is_empty()).then(|| Part { id: s.id.clone(), path, from_ms: s.trim_start_ms, to_ms: s.trim_end_ms, tracks })
            })
            .collect()
    }

    fn take_transcripts(&mut self, transcripts: Vec<Transcript>) {
        let lines: usize = transcripts.iter().map(|t| t.lines.len()).sum();
        self.caption_panel.asking = false;
        if lines == 0 {
            self.caption_panel.outcome = Some("No speech was heard.".into());
            return;
        }
        let template = self.captions().map(|c| Captions { lines: Vec::new(), ..c.clone() }).unwrap_or_default();
        self.state.change("captions", |p| {
            for t in transcripts {
                let Some(s) = p.segments.iter_mut().find(|s| s.id == t.id) else { continue };
                let captions = s.video_edits.get_or_insert_default().captions.get_or_insert_with(|| template.clone());
                captions.replace(t.from_ms, t.to_ms, t.lines);
            }
        });
    }

    pub fn sample_captions(&mut self, filled: bool) {
        self.tab = super::Tab::Captions;
        if !filled {
            return;
        }
        let lines = [
            (Speaker::Friends, 400, "Okay wait, who has the keys?"),
            (Speaker::You, 2_300, "I thought you had them!"),
            (Speaker::Friends, 4_100, "No no no, he's right behind us"),
            (Speaker::You, 6_000, "Drive, drive, just drive"),
            (Speaker::Friends, 8_200, "We forgot him at the store"),
            (Speaker::You, 11_000, "He's going to be so mad"),
        ];
        let Some(s) = self.project().segments.first() else { return };
        let transcript = Transcript {
            id: s.id.clone(),
            from_ms: s.trim_start_ms,
            to_ms: s.trim_end_ms,
            lines: lines
                .into_iter()
                .map(|(speaker, at, text)| {
                    let word = CaptionWord { start_ms: at, end_ms: at + 1_700, text: "-".into() };
                    let mut line = CaptionLine { id: uuid(), speaker: Some(speaker), words: vec![word] };
                    line.set_text(text);
                    line
                })
                .collect(),
        };
        self.take_transcripts(vec![transcript]);
    }

    pub(super) fn poll_captions(&mut self) {
        let Some(result) = self.caption_panel.task.as_ref().and_then(Task::poll) else { return };
        self.caption_panel.task = None;
        match result {
            Ok(transcripts) => self.take_transcripts(transcripts),
            Err(e) => self.caption_panel.outcome = Some(format!("Captions weren't added: {e:#}.")),
        }
    }
}

impl App {
    pub(super) fn captions_tab(&mut self, ui: &mut Ui, ed: &mut Editor) {
        let total: usize = ed.project().segments.iter().filter_map(|s| Some(s.edits()?.captions.as_ref()?.lines.len())).sum();
        heading(ui, "Captions", &if total == 0 { String::new() } else { format!("{total} lines") });
        if let Some(task) = &ed.caption_panel.task {
            let (stage, fraction) = task.stage();
            if widgets::progress_row(ui, &stage, fraction) {
                ed.caption_panel.task = None;
            }
            return;
        }
        if let Some(text) = &ed.caption_panel.outcome {
            note(ui, text);
            ui.add_space(6.0);
        }
        if total == 0 || ed.caption_panel.asking {
            self.caption_request(ui, ed, total > 0);
        } else {
            caption_look(ui, ed);
            caption_list(ui, ed);
        }
    }

    fn caption_request(&mut self, ui: &mut Ui, ed: &mut Editor, again: bool) {
        let voices = ed.voices();
        if voices.is_empty() {
            note(ui, "This clip has no sound.");
            return;
        }
        let talk = voices.iter().any(|(v, _)| *v != Voice::Other);
        let mut chosen = ed.caption_panel.chosen.clone().unwrap_or_else(|| {
            voices.iter().map(|(v, _)| *v).filter(|v| !talk || *v != Voice::Other).collect()
        });
        if voices.len() > 1 {
            for (v, name) in &voices {
                let mut on = chosen.contains(v);
                let name = if *v == Voice::Other { "Game voices" } else { name };
                if widgets::labeled_row(ui, name, |ui| toggle(ui, &mut on, name)).changed() {
                    if on { chosen.push(*v) } else { chosen.retain(|c| c != v) }
                }
            }
        }
        if let Some(mut s) = self.draft.clone() {
            let name = |code: &str| LANGUAGES.iter().find(|l| l.0 == code).map_or("Detect automatically", |l| l.1);
            let before = s.caption_language.clone();
            widgets::labeled_row(ui, "Language", |ui| {
                combo("caption-language", name(&before), 170.0).show_ui(ui, |ui| {
                    for (code, label) in LANGUAGES {
                        ui.selectable_value(&mut s.caption_language, code.to_string(), label);
                    }
                });
            });
            if s.caption_language != before {
                self.apply(s);
            }
        }
        ui.add_space(8.0);
        let parts = ed.caption_parts(&chosen);
        let mut start = false;
        ui.horizontal(|ui| {
            let label = if again { "Replace captions" } else { "Add captions" };
            start = button(ui, Kind::Primary, None, label, !parts.is_empty()).clicked();
            if again && button(ui, Kind::Ghost, None, "Cancel", true).clicked() {
                ed.caption_panel.asking = false;
            }
        });
        ui.add_space(6.0);
        if chosen.is_empty() {
            note(ui, "Turn on at least one voice to caption.");
        }
        match crate::packs::caption_download_mb() {
            Some(mb) => note(ui, &format!("Speech is recognized on this PC. The first time downloads {mb} MB.")),
            None => note(ui, "Speech is recognized on this PC."),
        }
        if ed.project().duration_ms > LONG_MS {
            ui.add_space(4.0);
            note(ui, "This is a long recording, so it takes a while. Captions on finished clips are much quicker.");
        }
        ed.caption_panel.chosen = Some(chosen);
        if start {
            let language = self.draft.as_ref().map_or_else(|| "auto".into(), |s| s.caption_language.clone());
            ed.caption_panel.outcome = None;
            ed.caption_panel.task = Some(Task::start(ui.ctx(), "captions", move |job| transcribe::run(&parts, &language, job)));
        }
    }
}

fn caption_look(ui: &mut Ui, ed: &mut Editor) {
    let Some(current) = ed.captions().cloned() else { return };
    let mut style = current.style;
    widgets::labeled_row(ui, "Style", |ui| {
        segmented(ui, &mut style, &[(CaptionStyle::Highlight, "Highlight"), (CaptionStyle::Outline, "Plain"), (CaptionStyle::Box, "Box")], "Caption style")
    });
    let mut size = current.size;
    widgets::labeled_row(ui, "Size", |ui| {
        segmented(ui, &mut size, &[(TextSize::Small, "Small"), (TextSize::Medium, "Medium"), (TextSize::Large, "Large")], "Caption size")
    });
    let mut height = (1.0 - current.y) as f32;
    let moved = widgets::fader_row(ui, "Height", &format!("{:.0}%", height * 100.0), &mut height, 0.05..=0.95, ACCENT).changed();
    let mut capitals = current.uppercase;
    widgets::labeled_row(ui, "All caps", |ui| toggle(ui, &mut capitals, "All caps"));
    if style != current.style || size != current.size || capitals != current.uppercase {
        ed.change_captions("caption-look", |c| {
            c.style = style;
            c.size = size;
            c.uppercase = capitals;
        });
    }
    if moved {
        ed.change_captions("caption-height", |c| c.y = 1.0 - height as f64);
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if button(ui, Kind::Ghost, None, "Redo\u{2026}", true).on_hover_text("Listen again and replace every line").clicked() {
            ed.caption_panel.asking = true;
        }
        if button(ui, Kind::Ghost, Some(icon::DELETE), "Remove all", true).clicked() {
            ed.change_captions("captions-clear", |c| c.lines.clear());
        }
    });
}

fn caption_list(ui: &mut Ui, ed: &mut Editor) {
    ui.add_space(6.0);
    ui.spacing_mut().item_spacing.y = 2.0;
    let project = ed.state.project.clone();
    let starts = project.segment_starts();
    let (playing_segment, now) = (ed.playback.segment, ed.playback.source_ms);
    let mut seek = None;
    let mut remove: Option<String> = None;
    let mut commit: Option<(String, String)> = None;
    for (i, s) in project.segments.iter().enumerate() {
        let Some(c) = s.edits().and_then(|e| e.captions.as_ref()) else { continue };
        for line in c.lines.iter().filter(|l| l.end_ms() > s.trim_start_ms && l.start_ms() < s.trim_end_ms) {
            let (row, r) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
            let editing = ed.caption_panel.editing.as_ref().is_some_and(|(id, _)| *id == line.id);
            if !editing && !ui.is_rect_visible(row) {
                continue;
            }
            let text = line.text();
            if editing && let Some((_, draft)) = &mut ed.caption_panel.editing {
                let id = egui::Id::new(("caption-line", &line.id));
                let field = ui.scope_builder(egui::UiBuilder::new().max_rect(row), |ui| widgets::text_field(ui, id, draft, "Caption", 1, 200)).inner;
                if field.lost_focus() {
                    if !ui.input(|i| i.key_pressed(egui::Key::Escape)) && *draft != text {
                        commit = Some((line.id.clone(), draft.clone()));
                    }
                    ed.caption_panel.editing = None;
                }
                continue;
            }
            let at = starts[i] as f64 + source_to_edited_ms(s.trim_start_ms as f64, line.start_ms().max(s.trim_start_ms) as f64, s.edits());
            let current = i == playing_segment && now >= line.start_ms() as f64 && now < line.end_ms() as f64;
            let hot = ui.rect_contains_pointer(row);
            let fill = if current { INTERACTIVE } else if hot { SURFACE_2 } else { SURFACE_1 };
            ui.painter().rect_filled(row, CornerRadius::same(R_CONTROL), fill);
            let time = duration_label(at / 1000.0);
            ui.painter().text(pos2(row.left() + 10.0, row.center().y), egui::Align2::LEFT_CENTER, &time, font_mono(11.0), TEXT_DESCRIPTION);
            let left = row.left() + 58.0;
            let ink = match line.speaker {
                Some(Speaker::Friends) => super::timeline::role_color(Some(TrackRole::Chat), 1),
                Some(Speaker::You) => super::timeline::role_color(Some(TrackRole::Microphone), 2),
                None => TEXT_DESCRIPTION,
            };
            ui.painter().circle_filled(pos2(left, row.center().y), 3.0, ink);
            let galley = elided(ui, &text, font(12.5), TEXT, row.right() - left - 40.0);
            ui.painter().galley(pos2(left + 10.0, row.center().y - galley.size().y / 2.0), galley, TEXT);
            r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, format!("{time} {text}")));
            widgets::focus_ring(ui, &r, R_CONTROL);
            let mut removed = false;
            if hot {
                let rect = egui::Rect::from_center_size(pos2(row.right() - 16.0, row.center().y), Vec2::splat(26.0));
                let b = ui.interact(rect, r.id.with("remove"), Sense::click());
                b.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Remove line"));
                if b.hovered() {
                    ui.painter().rect_filled(rect, CornerRadius::same(R_CONTROL), HOVER);
                }
                let fg = if b.hovered() { TEXT } else { TEXT_SECONDARY };
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, icon::DELETE, font_icon(12.0), fg);
                removed = b.on_hover_text("Remove").clicked();
            }
            if removed {
                remove = Some(line.id.clone());
            } else if r.clicked() {
                seek = Some(at);
                ui.memory_mut(|m| m.request_focus(egui::Id::new(("caption-line", &line.id))));
                ed.caption_panel.editing = Some((line.id.clone(), text));
            }
        }
    }
    if let Some((id, text)) = commit {
        ed.change_captions("caption-text", |c| {
            if let Some(l) = c.lines.iter_mut().find(|l| l.id == id) {
                l.set_text(&text);
            }
            c.lines.retain(|l| !l.words.is_empty());
        });
    }
    if let Some(id) = remove {
        ed.change_captions("caption-remove", |c| c.lines.retain(|l| l.id != id));
    }
    if let Some(at) = seek {
        ed.playback.pause();
        ed.seek(at, true);
    }
}
