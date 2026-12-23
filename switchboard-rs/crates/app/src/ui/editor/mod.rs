//! Clip and montage editor, matching the old app's editor: header with
//! project actions, preview, transport, timeline, and an inspector.

pub mod playback;
pub mod captions;
mod inspector;
mod moments;
pub mod preview;
pub mod state;
mod timeline;
mod waves;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use egui::{Align, CornerRadius, Frame, Layout, Margin, RichText, Sense, Stroke, Ui, vec2};
use switchboard_media::MediaInfo;
use switchboard_project::{Canvas, Project, now_ms};
use windows::Win32::Foundation::HWND;

use super::library::duration_label;
use super::theme::*;
use super::widgets::{Kind, button, combo, icon, icon_button};
use super::{App, Page};
use crate::protocol::Request;
use playback::Playback;
use state::EditState;

#[derive(Clone, Copy, PartialEq)]
pub enum Tab {
    Edit,
    Audio,
    Captions,
    Music,
    Moments,
}

#[derive(Clone, PartialEq)]
pub enum SaveState {
    Saved,
    Pending,
    Failed(String),
}

pub struct Editor {
    pub state: EditState,
    pub playback: Playback,
    /// Clip id (file name) to path, for every clip the project uses.
    pub paths: HashMap<String, PathBuf>,
    held: Vec<std::fs::File>,
    pub infos: HashMap<String, MediaInfo>,
    pub waveforms: HashMap<String, Arc<Vec<Vec<f32>>>>,
    waves: waves::Waves,
    /// Timeline zoom (1 = fit) and left edge of the visible range, in ms.
    pub zoom: f32,
    pub view_start: f64,
    pub inspector: bool,
    pub tab: Tab,
    pub show_audio: bool,
    pub save: SaveState,
    pub name_edit: Option<String>,
    pub confirm_discard: bool,
    pub confirm_leave: bool,
    pub discarded: bool,
    pub typing: bool,
    pub fullscreen: bool,
    pub selected_track: usize,
    pub selected_overlay: Option<String>,
    preview: preview::PreviewCache,
    pub drag: Option<timeline::Drag>,
    /// While trimming: grabbed edge x minus the press x, and the playhead
    /// position edges snap to.
    pub grab_dx: f32,
    pub trim_from: Option<(switchboard_project::Segment, f64)>,
    pub snap_at: f64,
    /// Library thumbnails and titles for the clips in the project (set each frame).
    pub thumbs: HashMap<String, egui::TextureId>,
    pub clip_titles: HashMap<String, String>,
    pub moments: moments::Moments,
    pub caption_panel: captions::CaptionPanel,
    /// "Add clips" dialog: search text and chosen clip files.
    pub adding: Option<(String, Vec<String>)>,
}

impl Editor {
    pub fn new(project: Project, paths: HashMap<String, PathBuf>, ctx: &egui::Context, window: Option<HWND>) -> Editor {
        let mut e = Editor {
            state: EditState::new(project),
            playback: Playback::new(ctx, window),
            paths,
            held: Vec::new(),
            infos: HashMap::new(),
            waveforms: HashMap::new(),
            waves: waves::Waves::new(ctx),
            zoom: 1.0,
            view_start: 0.0,
            inspector: true,
            tab: Tab::Audio,
            show_audio: true,
            save: SaveState::Saved,
            name_edit: None,
            confirm_discard: false,
            confirm_leave: false,
            discarded: false,
            typing: false,
            fullscreen: false,
            selected_track: 0,
            selected_overlay: None,
            preview: Default::default(),
            drag: None,
            grab_dx: 0.0,
            trim_from: None,
            snap_at: 0.0,
            thumbs: HashMap::new(),
            clip_titles: HashMap::new(),
            moments: Default::default(),
            caption_panel: Default::default(),
            adding: None,
        };
        let ids: Vec<String> = e.state.project.segments.iter().map(|s| s.clip_id.clone()).collect();
        for id in ids {
            if let Some(p) = e.paths.get(&id).cloned()
                && let Some(info) = e.playback.ensure_info(&id, &p)
            {
                e.infos.insert(id, info);
            }
        }
        let project = e.state.project.clone();
        let paths = e.paths.clone();
        e.playback.seek(&project, &paths, 0.0, true);
        e
    }

    pub fn preview_pixels(&self) -> [usize; 2] {
        self.preview.pixels()
    }

    pub fn project(&self) -> &Project {
        &self.state.project
    }

    /// The clip whose source facts the inspector shows: the selected segment's.
    pub fn selected_info(&self) -> Option<&MediaInfo> {
        let s = self.state.project.segments.get(self.state.selected)?;
        self.infos.get(&s.clip_id)
    }

    fn poll_waveforms(&mut self) {
        self.waves.poll(&self.state.project, &self.paths, self.state.selected, &mut self.waveforms);
    }

    pub fn seek(&mut self, t: f64, exact: bool) {
        let project = self.state.project.clone();
        self.playback.seek(&project, &self.paths, t, exact);
    }

    pub fn toggle_play(&mut self) {
        let project = self.state.project.clone();
        if self.playback.playing {
            self.playback.pause();
        } else {
            self.playback.play(&project, &self.paths);
        }
    }

    /// After an edit, keep the playhead inside the project and on the right frame.
    pub fn after_edit(&mut self) {
        let t = self.playback.out_ms.min(self.state.project.duration_ms as f64);
        self.seek(t, true);
    }
}

impl App {
    /// Opens a clip for editing, resuming its draft if there is one.
    pub(super) fn open_editor(&mut self, path: &std::path::Path) {
        let Some(clip) = self.lib.clips.iter().find(|c| c.path == path) else { return };
        let project = match self.store.find_for_clip(&clip.file_name) {
            Some(p) => p.clone(),
            None => {
                let levels = self.default_levels(clip);
                Project::for_clip(&clip.file_name, &clip.title, clip.duration_ms().max(100), levels, now_ms())
            }
        };
        self.open_project(project);
    }

    /// Track levels a new edit starts with, from Settings, by track role.
    pub(super) fn default_levels(&self, clip: &super::library::Clip) -> Option<Vec<u8>> {
        let d = self.state.as_ref()?.settings.default_levels;
        let tracks = clip.info.map(|i| i.audio_tracks).unwrap_or(0);
        if tracks == 0 || d == [100, 100, 100] {
            return None;
        }
        // Switchboard clips order tracks Game, Chat, Microphone.
        Some((0..tracks).map(|t| d.get(t).copied().unwrap_or(100)).collect())
    }

    /// Opens a draft, kept project or new montage in the editor.
    pub(super) fn open_project(&mut self, project: Project) {
        let paths: HashMap<String, PathBuf> = project
            .segments
            .iter()
            .filter_map(|s| self.lib.find(&s.clip_id).map(|c| (s.clip_id.clone(), c.path.clone())))
            .collect();
        // Opening creates the draft, as in the old app.
        let _ = self.store.save(project.clone(), now_ms());
        let mut ed = Editor::new(project, paths, &self.ctx, self.chrome.hwnd());
        ed.held = ed.paths.values().filter(|p| self.lib.clips.iter().any(|c| c.session && c.path == **p)).filter_map(|p| super::library::hold(p)).collect();
        self.load_moments(&mut ed);
        if ed.moments.session {
            ed.tab = Tab::Moments;
        }
        self.editor = Some(ed);
        self.page = Page::Editor;
        self.popover = false;
    }

    pub(super) fn close_editor(&mut self) {
        if let Some(e) = &mut self.editor {
            e.playback.pause();
            if !e.discarded {
                let _ = self.store.save(e.state.project.clone(), now_ms());
            }
        }
        self.editor = None;
        self.page = Page::Clips;
    }

    pub(super) fn editor_page(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let Some(mut ed) = self.editor.take() else {
            self.page = Page::Clips;
            return;
        };
        ed.poll_waveforms();
        ed.poll_captions();
        self.poll_search(&mut ed);
        // Library thumbnails and titles for the timeline and inspector.
        for s in ed.state.project.segments.clone() {
            if let Some(path) = ed.paths.get(&s.clip_id).cloned() {
                if let super::library::Thumb::Ready(tex) = self.lib.thumb(&path) {
                    ed.thumbs.insert(s.clip_id.clone(), tex.id());
                }
                if let Some(c) = self.lib.find(&s.clip_id) {
                    ed.clip_titles.insert(s.clip_id.clone(), c.title.clone());
                }
            }
        }
        let project = ed.state.project.clone();
        ed.playback.tick(&project, &ed.paths);
        self.editor_keys(&ctx, &mut ed);
        let mut close = std::mem::take(&mut self.close_requested);

        if !ed.fullscreen {
            Frame::new().inner_margin(Margin { left: 16, right: 16, top: 4, bottom: 6 }).show(ui, |ui| {
                close |= self.editor_header(ui, &mut ed);
            });
        }
        let inspector_w = if ed.inspector && !ed.fullscreen { 320.0 } else { 0.0 };
        let mut avail = ui.available_rect_before_wrap();
        if ed.fullscreen {
            avail.min.y += super::chrome::BAR_H;
        }
        let timeline_h = if ed.fullscreen { 0.0 } else { timeline::height(&ed) };
        let transport_h = 48.0;
        let main = egui::Rect::from_min_max(avail.min, egui::pos2(avail.max.x - inspector_w, avail.max.y));
        let preview_rect = egui::Rect::from_min_max(main.min + vec2(16.0, 0.0), egui::pos2(main.max.x - 16.0, main.max.y - timeline_h - transport_h));
        let transport_rect = egui::Rect::from_min_size(egui::pos2(main.min.x + 16.0, preview_rect.bottom()), vec2(main.width() - 32.0, transport_h));
        let timeline_rect = egui::Rect::from_min_max(egui::pos2(main.min.x + 16.0, transport_rect.bottom()), egui::pos2(main.max.x - 16.0, main.max.y - 12.0));

        let shown = ed.playback.frame_seq();
        ed.preview_ui(ui, preview_rect);
        if ed.playback.frame_seq() != shown
            && let (Some(b), Some(ms)) = (&mut self.bench, ed.playback.frame_ms())
        {
            b.frame_shown(ms);
        }
        ui.scope_builder(egui::UiBuilder::new().max_rect(transport_rect).layout(Layout::left_to_right(Align::Center)), |ui| {
            transport(ui, &mut ed);
        });
        if !ed.fullscreen {
            ed.timeline_ui(ui, timeline_rect);
        }
        if inspector_w > 0.0 {
            let r = egui::Rect::from_min_max(egui::pos2(avail.max.x - inspector_w, avail.min.y), avail.max);
            ui.painter().rect_filled(r, CornerRadius::ZERO, SURFACE_1);
            ui.scope_builder(egui::UiBuilder::new().max_rect(r.shrink2(vec2(16.0, 12.0))), |ui| {
                self.inspector_ui(ui, &mut ed);
            });
        }
        ui.allocate_rect(avail, Sense::hover());

        // Autosave shortly after edits.
        if ed.state.should_save() {
            ed.state.dirty_since = None;
            ed.save = match self.store.save(ed.state.project.clone(), now_ms()) {
                Ok(()) => SaveState::Saved,
                Err(e) => SaveState::Failed(format!("{e:#}")),
            };
        } else if ed.state.dirty_since.is_some() {
            ed.save = SaveState::Pending;
            ctx.request_repaint_after(state::AUTOSAVE_DELAY);
        }
        self.discard_dialog(&ctx, &mut ed, &mut close);
        self.add_clips_dialog(&ctx, &mut ed);
        self.vertical_dialog(&ctx, &mut ed);
        self.leave_dialog(&ctx, &mut ed, &mut close);
        let stay = ed.confirm_leave;
        self.editor = Some(ed);
        if stay {
            return;
        }
        if let Some(next) = self.open_next.take() {
            self.close_editor();
            self.open_project(next);
        } else if close {
            self.close_editor();
        }
    }

    /// Returns true when the editor should close.
    fn editor_header(&mut self, ui: &mut Ui, ed: &mut Editor) -> bool {
        let mut close = false;
        ui.horizontal(|ui| {
            ui.set_height(40.0);
            if button(ui, Kind::Ghost, Some(icon::BACK), "Back to clips", true).on_hover_text("Esc").clicked() {
                close = true;
            }
            ui.add_space(10.0);
            let compact = ui.available_width() < 1000.0;
            let row = ui.available_rect_before_wrap();
            let right = ui
                .with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(super::chrome::BUTTONS_W - 8.0);
                    if button(ui, Kind::Primary, Some(icon::SHARE), "Share", true).clicked() {
                        let mut p = ed.state.project.clone();
                        p.refresh();
                        self.open_share_project(p);
                    }
                    if icon_button(ui, icon::INSPECTOR, "Inspector", ed.inspector).clicked() {
                        ed.inspector = !ed.inspector;
                    }
                    let mut canvas = ed.state.project.canvas_size;
                    let canvas_r = combo("canvas", canvas.label(), if compact { 120.0 } else { 150.0 }).show_ui(ui, |ui| {
                        for c in Canvas::ALL {
                            ui.selectable_value(&mut canvas, c, c.label());
                        }
                    });
                    canvas_r.response.on_hover_text("Canvas");
                    if canvas != ed.state.project.canvas_size {
                        ed.state.set_canvas(canvas);
                    }
                    if !compact {
                        ui.label(RichText::new("Canvas").font(font(12.5)).color(TEXT_DESCRIPTION));
                    }
                    if let Some(src) = ed.state.project.source_clip_id.clone()
                        && let Some(clip) = self.lib.find(&src)
                    {
                        let fav = clip.favorite;
                        let glyph = if fav { icon::STAR_FILLED } else { icon::STAR };
                        if icon_button(ui, glyph, if fav { "Remove from favorites" } else { "Add to favorites" }, fav).clicked() {
                            self.link.send(Request::UpdateClip { file: src, favorite: Some(!fav), title: None });
                        }
                    }
                    let kept = ed.state.project.is_kept();
                    let hint = "Kept projects stay until you discard them. Drafts clear 3 hours after their last save.";
                    let r = if compact {
                        let name = if kept { "Kept until you discard it" } else { "Keep project. Drafts clear 3 hours after their last save." };
                        icon_button(ui, icon::KEEP, name, kept)
                    } else {
                        let label = if kept { "Kept" } else { "Keep project" };
                        button(ui, if kept { Kind::Secondary } else { Kind::Ghost }, Some(icon::KEEP), label, true).on_hover_text(hint)
                    };
                    if r.clicked() {
                        ed.state.change("keep", |p| p.kept = Some(!kept));
                    }
                    let (sep, _) = ui.allocate_exact_size(vec2(9.0, 22.0), Sense::hover());
                    ui.painter().vline(sep.center().x, sep.y_range(), Stroke::new(1.0, BORDER));
                    let what = if kept { "Discard project" } else { "Discard draft" };
                    if icon_button(ui, icon::DELETE, what, false).clicked() {
                        ed.confirm_discard = true;
                    }
                })
                .response
                .rect;
            let title_rect = egui::Rect::from_min_max(row.min, egui::pos2((right.left() - 16.0).max(row.left() + 80.0), row.max.y));
            ui.scope_builder(egui::UiBuilder::new().max_rect(title_rect).layout(Layout::top_down(Align::Min)), |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let w = title_rect.width();
                ui.add_space(((title_rect.height() - 36.0) / 2.0).max(0.0));
                match &mut ed.name_edit {
                    Some(text) => {
                        let r = ui.add(egui::TextEdit::singleline(text).font(font_strong(15.0)).desired_width(w.min(360.0)).char_limit(120));
                        if r.lost_focus() {
                            let t = text.clone();
                            if !ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                                ed.state.set_name(&t);
                            }
                            ed.name_edit = None;
                        } else if !r.has_focus() {
                            r.request_focus();
                        }
                    }
                    None => {
                        let name = ed.state.project.name.clone();
                        let r = ui.add(egui::Label::new(RichText::new(&name).font(font_strong(15.0)).color(TEXT)).truncate().sense(Sense::click()));
                        if r.on_hover_text(format!("{name}\nClick to rename")).clicked() {
                            ed.name_edit = Some(name);
                        }
                    }
                }
                let (text, color) = match &ed.save {
                    SaveState::Saved => ("Saved".to_string(), TEXT_MUTED),
                    SaveState::Pending => ("Saving\u{2026}".to_string(), TEXT_MUTED),
                    SaveState::Failed(e) => (format!("Not saved: {e}"), DANGER),
                };
                ui.add(egui::Label::new(RichText::new(text).font(font(11.5)).color(color)).truncate());
            });
        });
        close
    }

    fn editor_keys(&mut self, ctx: &egui::Context, ed: &mut Editor) {
        let typed = std::mem::replace(&mut ed.typing, ctx.text_edit_focused());
        let asking = ed.adding.is_some() || ed.confirm_discard || ed.confirm_leave || self.dialog_open();
        if typed || asking || ctx.egui_wants_keyboard_input() || egui::Popup::is_any_open(ctx) {
            return;
        }
        let fps = ed.selected_info().map(|i| i.fps).filter(|f| *f > 0.0).unwrap_or(60.0);
        let frame = 1000.0 / fps;
        let (alt_left, alt_right) = ctx.input_mut(|i| {
            (i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowLeft), i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowRight))
        });
        if alt_left || alt_right {
            ed.state.move_segment(ed.state.selected, if alt_left { -1 } else { 1 });
            ed.after_edit();
        }
        let (mark, before, after) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::M),
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::ArrowLeft),
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::ArrowRight),
            )
        });
        if mark {
            self.add_moment(ed);
        }
        if before || after {
            ed.step_moment(after);
        }
        let (set_in, set_out) = ctx.input_mut(|i| {
            (i.consume_key(egui::Modifiers::NONE, egui::Key::I), i.consume_key(egui::Modifiers::NONE, egui::Key::O))
        });
        if set_in || set_out {
            let (i, src) = (ed.playback.segment, ed.playback.source_ms);
            if i < ed.state.project.segments.len() {
                ed.state.selected = i;
                let starts = ed.state.project.segment_starts();
                if set_in {
                    ed.state.set_trim_start(i, src);
                    ed.seek(starts[i] as f64, true);
                } else {
                    ed.state.set_trim_end(i, src);
                    let s = &ed.state.project.segments[i];
                    let end = (starts[i] + s.duration_ms()) as f64;
                    ed.seek((end - frame).max(starts[i] as f64), true);
                }
            }
        }
        let (space, s, del, redo, undo, home, end, left, right, esc, shift) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::Space),
                i.consume_key(egui::Modifiers::NONE, egui::Key::S),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Delete),
                i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Z)
                    || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Y),
                i.consume_key(egui::Modifiers::COMMAND, egui::Key::Z),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Home),
                i.consume_key(egui::Modifiers::NONE, egui::Key::End),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                i.modifiers.shift,
            )
        });
        if space {
            ed.toggle_play();
        }
        if s {
            let (i, src) = (ed.playback.segment, ed.playback.source_ms);
            if ed.state.split(i, src) {
                ed.after_edit();
            }
        }
        if del {
            ed.state.remove(ed.state.selected);
            ed.after_edit();
        }
        if undo {
            ed.state.undo();
            ed.after_edit();
        }
        if redo {
            ed.state.redo();
            ed.after_edit();
        }
        if home {
            ed.seek(0.0, true);
        }
        if end {
            ed.seek(ed.state.project.duration_ms as f64, true);
        }
        let step = if shift { 1000.0 } else { frame };
        if left {
            ed.seek(ed.playback.out_ms - step, true);
        }
        if right {
            ed.seek(ed.playback.out_ms + step, true);
        }
        if esc {
            if ed.fullscreen {
                ed.fullscreen = false;
            } else {
                self.close_requested = true;
            }
        }
    }

    /// Searchable multi-select of library clips, inserted after the selected segment.
    fn add_clips_dialog(&mut self, ctx: &egui::Context, ed: &mut Editor) {
        let Some((mut query, mut chosen)) = ed.adding.take() else { return };
        let mut done = false;
        let mut insert = false;
        let today = self.lib.today;
        let modal = egui::Modal::new(egui::Id::new("add-clips"))
            .frame(
                Frame::new()
                    .fill(SURFACE_1)
                    .corner_radius(CornerRadius::same(R_OVERLAY))
                    .inner_margin(Margin::same(20))
                    .shadow(ctx.global_style().visuals.popup_shadow),
            )
            .show(ctx, |ui| {
                ui.set_width(520.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.label(RichText::new("Add clips").font(font_strong(15.0)).color(TEXT));
                ui.add_space(2.0);
                ui.label(RichText::new("They go after the selected segment.").font(font(12.5)).color(TEXT_DESCRIPTION));
                ui.add_space(14.0);
                let search = super::widgets::search_box(ui, egui::Id::new("add-clips-search"), &mut query, 520.0, "Search clips", INTERACTIVE);
                if ui.memory(|m| m.focused().is_none()) {
                    search.request_focus();
                }
                ui.add_space(10.0);
                let q = query.to_lowercase();
                let rows: Vec<(PathBuf, String, String, String)> = self
                    .lib
                    .clips
                    .iter()
                    .filter(|c| q.is_empty() || c.title.to_lowercase().contains(&q) || c.game.to_lowercase().contains(&q))
                    .map(|c| {
                        let dur = c.seconds().map(duration_label).unwrap_or_default();
                        (c.path.clone(), c.file_name.clone(), c.title.clone(), format!("{dur} \u{b7} {}", super::grid::meta_line(c, today, false)))
                    })
                    .collect();
                ui.spacing_mut().scroll = egui::style::ScrollStyle { bar_width: 6.0, ..egui::style::ScrollStyle::solid() };
                egui::ScrollArea::vertical()
                    .max_height(336.0)
                    .auto_shrink([false, true])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .show(ui, |ui| {
                    if rows.is_empty() {
                        ui.add_space(24.0);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new("No clips match your search.").font(font(13.0)).color(TEXT_DESCRIPTION));
                        });
                        ui.add_space(24.0);
                    }
                    for (path, file, title, meta) in &rows {
                        let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::click());
                        let on = chosen.contains(file);
                        let bg = if on {
                            ACCENT.linear_multiply(0.14)
                        } else if r.hovered() {
                            SURFACE_2
                        } else {
                            SURFACE_1
                        };
                        ui.painter().rect_filled(rect, CornerRadius::same(R_CONTROL), bg);
                        let thumb = egui::Rect::from_min_size(egui::pos2(rect.left() + 8.0, rect.center().y - 20.0), vec2(71.0, 40.0));
                        self.paint_thumb(ui, path, thumb, CornerRadius::same(R_CONTROL), bg);
                        let text_w = rect.right() - thumb.right() - 56.0;
                        let p = ui.painter();
                        let t = super::grid::elided(ui, title, font_strong(13.0), TEXT, text_w);
                        let m = super::grid::elided(ui, meta, font(12.0), TEXT_DESCRIPTION, text_w);
                        p.galley(egui::pos2(thumb.right() + 12.0, rect.center().y - 17.0), t, TEXT);
                        p.galley(egui::pos2(thumb.right() + 12.0, rect.center().y + 2.0), m, TEXT_DESCRIPTION);
                        super::widgets::check_circle(ui, egui::pos2(rect.right() - 22.0, rect.center().y), 9.0, on);
                        super::widgets::focus_ring(ui, &r, R_CONTROL);
                        let a11y = title.clone();
                        r.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, &a11y));
                        if r.clicked() {
                            if on {
                                chosen.retain(|f| f != file);
                            } else {
                                chosen.push(file.clone());
                            }
                        }
                        ui.add_space(2.0);
                    }
                });
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let label = match chosen.len() {
                        0 => "Add clips".to_string(),
                        1 => "Add 1 clip".to_string(),
                        n => format!("Add {n} clips"),
                    };
                    if button(ui, Kind::Primary, Some(icon::ADD), &label, !chosen.is_empty()).clicked() {
                        insert = true;
                        done = true;
                    }
                    if button(ui, Kind::Secondary, None, "Cancel", true).clicked() {
                        done = true;
                    }
                });
            });
        if insert {
            self.insert_clips(ed, &chosen);
        }
        if !(done || modal.should_close()) {
            ed.adding = Some((query, chosen));
        }
    }

    /// Inserts library clips (by file name) after the selected segment.
    pub(super) fn insert_clips(&self, ed: &mut Editor, files: &[String]) {
        let mut segs = Vec::new();
        for f in files {
            if let Some(c) = self.lib.find(f) {
                ed.paths.insert(f.clone(), c.path.clone());
                segs.push(switchboard_project::Segment::new(f, c.duration_ms().max(100), self.default_levels(c)));
            }
        }
        for f in files {
            if let Some(p) = ed.paths.get(f).cloned()
                && let Some(info) = ed.playback.ensure_info(f, &p)
            {
                ed.infos.insert(f.clone(), info);
            }
        }
        let at = ed.state.selected;
        ed.state.insert_segments(at, segs);
        ed.after_edit();
    }

    fn discard_dialog(&mut self, ctx: &egui::Context, ed: &mut Editor, close: &mut bool) {
        if !ed.confirm_discard {
            return;
        }
        let title = if ed.state.project.is_kept() { "Discard this kept project?" } else { "Discard this draft?" };
        let Some(discard) = confirm(ctx, "discard-draft", title, DISCARD_NOTE, "Discard", "Cancel") else { return };
        ed.confirm_discard = false;
        if !discard {
            return;
        }
        match self.store.delete(&ed.state.project.id) {
            Ok(()) => {
                ed.discarded = true;
                *close = true;
            }
            Err(e) => self.tell(false, format!("The project couldn't be discarded: {e:#}")),
        }
    }

    pub(super) fn discard_kept_dialog(&mut self, ctx: &egui::Context) {
        let Some(p) = &self.confirm_discard else { return };
        let title = format!("Discard \u{201c}{}\u{201d}?", super::sources::short(&p.name));
        let Some(discard) = confirm(ctx, "discard-kept", &title, DISCARD_NOTE, "Discard", "Cancel") else { return };
        let Some(p) = self.confirm_discard.take().filter(|_| discard) else { return };
        if let Err(e) = self.store.delete(&p.id) {
            self.tell(false, format!("The project couldn't be discarded: {e:#}"));
        }
    }

    fn leave_dialog(&mut self, ctx: &egui::Context, ed: &mut Editor, close: &mut bool) {
        if !ed.working() || ed.discarded {
            ed.confirm_leave = false;
            return;
        }
        if *close || self.open_next.is_some() {
            *close = false;
            ed.confirm_leave = true;
        }
        if !ed.confirm_leave {
            return;
        }
        let (title, note) = if ed.captioning() {
            ("Stop adding captions?", "Leaving now stops them, and none are added.")
        } else {
            ("Stop finding moments?", "Leaving now stops the search, and nothing it found is kept.")
        };
        let Some(leave) = confirm(ctx, "leave-editor", title, note, "Stop and leave", "Stay") else { return };
        ed.confirm_leave = false;
        if leave {
            ed.stop_work();
            *close = true;
        } else {
            self.open_next = None;
        }
    }
}

const DISCARD_NOTE: &str = "Your edits can't be recovered. The original clips aren't affected.";

fn confirm(ctx: &egui::Context, id: &str, title: &str, note: &str, yes: &str, no: &str) -> Option<bool> {
    let mut answer = None;
    let modal = egui::Modal::new(egui::Id::new(id))
        .frame(
            Frame::new()
                .fill(SURFACE_1)
                .corner_radius(CornerRadius::same(R_OVERLAY))
                .inner_margin(Margin::same(20))
                .shadow(ctx.global_style().visuals.popup_shadow),
        )
        .show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(RichText::new(title).font(font_strong(15.0)).color(TEXT));
            ui.label(RichText::new(note).font(font(12.5)).color(TEXT_DESCRIPTION));
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if button(ui, Kind::Danger, None, yes, true).clicked() {
                    answer = Some(true);
                }
                let stay = button(ui, Kind::Secondary, None, no, true);
                if stay.clicked() {
                    answer = Some(false);
                }
                if ui.memory(|m| m.focused().is_none()) {
                    stay.request_focus();
                }
            });
        });
    answer.or(modal.should_close().then_some(false))
}

/// Undo/redo and segment tools, play controls and time, preview volume and zoom.
fn transport(ui: &mut Ui, ed: &mut Editor) {
    let project = ed.state.project.clone();
    // Below this width (1080 x 720 windows) labels shorten and the volume
    // fader goes, so the centred play group never overlaps either side.
    let narrow = ui.max_rect().width() < 900.0;
    if super::widgets::icon_button_enabled(ui, icon::UNDO, "Undo (Ctrl+Z)", false, ed.state.can_undo()).clicked() {
        ed.state.undo();
        ed.after_edit();
    }
    if super::widgets::icon_button_enabled(ui, icon::REDO, "Redo (Ctrl+Y)", false, ed.state.can_redo()).clicked() {
        ed.state.redo();
        ed.after_edit();
    }
    let (sep, _) = ui.allocate_exact_size(vec2(9.0, 22.0), Sense::hover());
    ui.painter().vline(sep.center().x, sep.y_range(), Stroke::new(1.0, BORDER));
    if project.is_clip_edit() {
        let clicked = if narrow {
            icon_button(ui, icon::MIXER, "Audio channels", ed.show_audio).clicked()
        } else {
            let kind = if ed.show_audio { Kind::Secondary } else { Kind::Ghost };
            button(ui, kind, Some(icon::MIXER), "Audio channels", true).clicked()
        };
        if clicked {
            ed.show_audio = !ed.show_audio;
        }
    }
    if icon_button(ui, icon::SPLIT, "Split at playhead (S)", false).clicked() {
        let (i, src) = (ed.playback.segment, ed.playback.source_ms);
        if ed.state.split(i, src) {
            ed.after_edit();
        }
    }
    if icon_button(ui, icon::COPY, "Duplicate segment", false).clicked() {
        ed.state.duplicate(ed.state.selected);
        ed.after_edit();
    }
    if icon_button(ui, icon::DELETE, "Remove segment (Delete)", false).clicked() {
        ed.state.remove(ed.state.selected);
        ed.after_edit();
    }
    if !project.is_clip_edit() {
        let clicked = if narrow {
            icon_button(ui, icon::ADD, "Add clips", false).clicked()
        } else {
            button(ui, Kind::Ghost, Some(icon::ADD), "Add clips", true).clicked()
        };
        if clicked {
            ed.adding = Some((String::new(), Vec::new()));
        }
    }

    // Centre: back to start, play, time.
    let center = ui.max_rect().center().x;
    let play_w = 92.0;
    let used = ui.min_rect().right();
    ui.add_space((center - play_w / 2.0 - 40.0 - used).max(8.0));
    if icon_button(ui, icon::PREVIOUS, "Back to start (Home)", false).clicked() {
        ed.seek(0.0, true);
    }
    let label = if ed.playback.playing { "Pause" } else { "Play" };
    let glyph = if ed.playback.playing { icon::PAUSE } else { icon::PLAY };
    if button(ui, Kind::Primary, Some(glyph), label, true).on_hover_text("Space").clicked() {
        ed.toggle_play();
    }
    let time = if narrow {
        precise(ed.playback.out_ms)
    } else {
        format!("{} / {}", precise(ed.playback.out_ms), precise(project.duration_ms as f64))
    };
    ui.label(RichText::new(time).font(font_mono(12.5)).color(TEXT_SECONDARY));

    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if icon_button(ui, icon::ZOOM_IN, "Zoom in", false).clicked() {
            ed.zoom_to(ed.zoom * 1.5);
        }
        if button(ui, Kind::Ghost, None, "Fit", true).clicked() {
            ed.zoom = 1.0;
            ed.view_start = 0.0;
        }
        if icon_button(ui, icon::ZOOM_OUT, "Zoom out", false).clicked() {
            ed.zoom_to(ed.zoom / 1.5);
        }
        let (sep, _) = ui.allocate_exact_size(vec2(9.0, 22.0), Sense::hover());
        ui.painter().vline(sep.center().x, sep.y_range(), Stroke::new(1.0, BORDER));
        if icon_button(ui, icon::FULLSCREEN, "Fullscreen preview (Esc to exit)", ed.fullscreen).clicked() {
            ed.fullscreen = !ed.fullscreen;
        }
        let mut v = ed.playback.volume;
        let changed = !narrow && super::widgets::fader(ui, &mut v, ACCENT, 96.0, "Preview volume").changed();
        let mut muted = ed.playback.muted;
        if icon_button(ui, if muted { icon::MUTE } else { icon::VOLUME }, if muted { "Unmute preview" } else { "Mute preview" }, false).clicked() {
            muted = !muted;
        }
        if changed || muted != ed.playback.muted {
            ed.playback.set_volume(v, muted);
        }
    });
}

pub(super) fn precise(ms: f64) -> String {
    let ms = ms.max(0.0).round() as u64;
    let (h, m, s, ms) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    if h > 0 { format!("{h}:{m:02}:{s:02}.{ms:03}") } else { format!("{m}:{s:02}.{ms:03}") }
}
