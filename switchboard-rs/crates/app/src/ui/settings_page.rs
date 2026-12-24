//! Settings: a centered column of grouped sections. Every control writes
//! through the service; the page shows what the service confirmed.

use std::str::FromStr;

use egui::{Align, Align2, CornerRadius, Frame, Layout, Margin, Rect, RichText, ScrollArea, Sense, Ui, UiBuilder, pos2, vec2};
use switchboard_autocapture::{AutoCaptureSettings, Sensitivity};
use switchboard_capture::{AudioDevice, Quality, TrackKind, VideoCodec};

use super::library::{bytes_label, duration_label};
use super::theme::*;
use super::widgets::{Kind, button, combo, fader, icon, icon_button, keycaps, segmented, text_field, toggle};
use super::{App, Page, pick_folder, shortcut_text};
use crate::auto::{AutoStatus, ProviderRow};
use crate::protocol::{ReplayState, Request, ServiceState};
use crate::settings::{SessionVideo, Settings};
use crate::shell;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Shortcut {
    Save,
    Record,
}

const COLUMN: f32 = 720.0;
const CONTROL_W: f32 = 340.0;
const MENU_W: f32 = 300.0;

const LENGTHS: [(u32, &str); 7] = [
    (15, "15 seconds"),
    (30, "30 seconds"),
    (60, "1 minute"),
    (120, "2 minutes"),
    (180, "3 minutes"),
    (300, "5 minutes"),
    (600, "10 minutes"),
];

/// Left offset and width of the centered column.
fn column(ui: &Ui) -> (f32, f32) {
    let avail = ui.available_width();
    let w = (avail - GUTTER * 2.0).min(COLUMN);
    ((avail - w) / 2.0, w)
}

/// A titled group: heading, optional note, then rows on one quiet surface.
fn section(ui: &mut Ui, title: &str, note: &str, rows: impl FnOnce(&mut Ui)) {
    ui.add_space(22.0);
    ui.label(RichText::new(title).font(font_strong(14.0)).color(TEXT));
    if !note.is_empty() {
        ui.add_space(1.0);
        ui.label(RichText::new(note).font(font(12.0)).color(TEXT_MUTED));
    }
    ui.add_space(8.0);
    Frame::new()
        .fill(SURFACE_1)
        .corner_radius(CornerRadius::same(R_OVERLAY))
        .inner_margin(Margin::symmetric(16, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            rows(ui);
        });
}

/// One setting: title and description left, control right-aligned.
fn row(ui: &mut Ui, title: &str, description: &str, warning: Option<&str>, control: impl FnOnce(&mut Ui)) {
    let width = ui.available_width();
    let top = ui.cursor().min + vec2(0.0, 10.0);
    let memo = ui.id().with(("row-control", title));
    let control_w = ui.data(|d| d.get_temp::<f32>(memo)).unwrap_or(CONTROL_W).clamp(0.0, width * 0.6);
    let text_w = width - control_w - 24.0;
    let plain = description.is_empty() && warning.is_none();
    let title_h = ui.fonts_mut(|f| f.row_height(&font(13.0)));
    let text_top = if plain { top + vec2(0.0, (32.0 - title_h) / 2.0) } else { top };
    let text = ui
        .scope_builder(
            UiBuilder::new().max_rect(Rect::from_min_size(text_top, vec2(text_w, 400.0))).layout(Layout::top_down(Align::Min)),
            |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new(title).font(font(13.0)).color(TEXT));
                if !description.is_empty() {
                    ui.label(RichText::new(description).font(font(12.0)).color(TEXT_DESCRIPTION));
                }
                if let Some(w) = warning {
                    ui.label(RichText::new(w).font(font(12.0)).color(DANGER));
                }
            },
        )
        .response
        .rect;
    let height = (text.bottom() - top.y).max(32.0);
    let control_rect = Rect::from_min_size(pos2(top.x + text_w + 24.0, top.y), vec2(width - text_w - 24.0, height));
    let used = ui.scope_builder(UiBuilder::new().max_rect(control_rect).layout(Layout::right_to_left(Align::Center)), control).response.rect;
    let used_w = if used.width() > 0.0 { (top.x + width - used.left()).min(width * 0.6) } else { 0.0 };
    if (used_w - control_w).abs() > 0.5 {
        ui.data_mut(|d| d.insert_temp(memo, used_w));
        ui.ctx().request_discard("settings row width");
    }
    ui.advance_cursor_after_rect(Rect::from_min_size(top, vec2(width, height + 10.0)));
}

fn event_chip(ui: &mut Ui, on: bool, label: &str) -> egui::Response {
    let g = ui.painter().layout_no_wrap(label.to_string(), font(12.5), egui::Color32::PLACEHOLDER);
    let (rect, r) = ui.allocate_exact_size(vec2(g.size().x + 40.0, 28.0), Sense::click());
    r.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, label));
    let p = ui.painter();
    let fill = if on {
        HOVER
    } else if r.hovered() {
        INTERACTIVE
    } else {
        egui::Color32::TRANSPARENT
    };
    p.rect_filled(rect, CornerRadius::same(R_CONTROL), fill);
    let (glyph, glyph_color, text_color) = if on { (icon::CHECK, ACCENT_HOVER, TEXT) } else { (icon::ADD, TEXT_MUTED, TEXT_DESCRIPTION) };
    p.text(pos2(rect.left() + 16.0, rect.center().y), Align2::CENTER_CENTER, glyph, font_icon(11.0), glyph_color);
    p.galley(pos2(rect.left() + 28.0, rect.center().y - g.size().y / 2.0), g, text_color);
    super::widgets::focus_ring(ui, &r, R_CONTROL);
    r
}

/// Seconds menu, e.g. "20 s before".
fn seconds_combo(ui: &mut Ui, id: &str, value: &mut u32, options: &[u32], suffix: &str) {
    combo(id, format!("{} s {suffix}", *value), 112.0).show_ui(ui, |ui| {
        for &v in options {
            ui.selectable_value(value, v, format!("{v} s {suffix}"));
        }
    });
}

/// What a game's integration is doing, in plain words.
fn provider_text(p: &ProviderRow, active: Option<&str>) -> String {
    let mut text = if p.support == "unavailable" {
        p.reason.clone().unwrap_or_else(|| "No safe way to read events from this game yet.".into())
    } else if p.availability == "setup-required" {
        p.reason.clone().unwrap_or_else(|| "Needs a one-time setup.".into())
    } else if p.availability == "unavailable" {
        p.reason.clone().unwrap_or_else(|| "Not found on this PC.".into())
    } else {
        match p.status.as_str() {
            "listening" if active == Some(p.game_id.as_str()) => "Running. Listening for events.".to_string(),
            "listening" | "starting" => "Listening for events.".to_string(),
            "degraded" | "error" => p.message.clone().unwrap_or_else(|| "Not receiving events.".into()),
            _ => "Starts when the game does.".to_string(),
        }
    };
    if p.support == "experimental" {
        text.push_str(" Experimental: not every event is confirmed in retail builds.");
    }
    text
}

fn quality_label(q: Quality) -> &'static str {
    match q {
        Quality::Standard => "Standard",
        Quality::High => "High",
        Quality::Ultra => "Ultra",
    }
}

fn device_label(devices: &[AudioDevice], id: &Option<String>, none_label: &str) -> String {
    match id {
        None => none_label.to_string(),
        Some(id) => match devices.iter().find(|d| &d.id == id) {
            Some(d) if d.is_default => format!("{} (default)", d.name),
            Some(d) => d.name.clone(),
            None => "Disconnected device".to_string(),
        },
    }
}

/// A fixed-width menu, so stacked device and display menus share both edges.
fn wide_combo(ui: &mut Ui, id: &str, current: String, items: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(vec2(MENU_W, 30.0), Layout::right_to_left(Align::Center), |ui| {
        let r = combo(id, current.clone(), MENU_W).truncate().show_ui(ui, items);
        r.response.on_hover_text(current);
    });
}

/// Device menu: the app-level choice first, then each device.
fn device_combo(ui: &mut Ui, id: &str, value: &mut Option<String>, devices: &[AudioDevice], none_label: &str, enabled: bool) {
    let current = device_label(devices, value, none_label);
    super::widgets::enabled_ui(ui, enabled, |ui| {
        wide_combo(ui, id, current, |ui| {
            ui.selectable_value(value, None, none_label);
            ui.separator();
            if devices.is_empty() {
                ui.label(RichText::new("No other devices found").font(font(12.5)).color(TEXT_MUTED));
            }
            for d in devices {
                let label = if d.is_default { format!("{} (default)", d.name) } else { d.name.clone() };
                ui.selectable_value(value, Some(d.id.clone()), label);
            }
        });
    });
}

const SESSION_LIMITS_GB: [Option<u32>; 7] = [None, Some(50), Some(100), Some(250), Some(500), Some(1000), Some(2000)];

impl App {
    pub(super) fn open_settings(&mut self) {
        self.page = Page::Settings;
        self.popover = false;
        self.link.send(Request::RefreshDevices);
    }

    pub(super) fn settings_page(&mut self, ui: &mut Ui) {
        // Fixed header, aligned with the centered column.
        let (x, w) = column(ui);
        let header = ui.allocate_space(vec2(ui.available_width(), 52.0)).1;
        let head = Rect::from_min_size(header.min + vec2(x - 8.0, 7.0), vec2(w + 8.0, 34.0));
        ui.scope_builder(UiBuilder::new().max_rect(head).layout(Layout::left_to_right(Align::Center)), |ui| {
            if icon_button(ui, icon::BACK, "Back to clips (Esc)", false).clicked() {
                self.page = Page::Clips;
                self.recording_hotkey = None;
                self.hotkey_hint = None;
            }
            ui.label(RichText::new("Settings").font(font_strong(20.0)).color(TEXT));
        });

        let Some(mut s) = self.draft.clone() else {
            ui.add_space(20.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("Settings are available while Switchboard runs in the background.")
                        .font(font(13.0))
                        .color(TEXT_DESCRIPTION),
                );
                ui.add_space(10.0);
                if button(ui, Kind::Primary, None, "Start Switchboard", true).clicked() {
                    self.start_service();
                }
            });
            return;
        };
        let before = s.clone();
        let state = self.state.clone();
        ui.visuals_mut().clip_rect_margin = 0.0;
        let scrolled = ScrollArea::vertical().id_salt("settings").auto_shrink([false, false]).show(ui, |ui| {
            let (x, w) = column(ui);
            let top = ui.cursor().min + vec2(x, 0.0);
            // scope_builder reserves the content's height in the scroll area.
            ui.scope_builder(
                UiBuilder::new().max_rect(Rect::from_min_size(top, vec2(w, f32::INFINITY))).layout(Layout::top_down(Align::Min)),
                |ui| {
                    ui.set_width(w);
                    self.stale_service_strip(ui);
                    self.settings_sections(ui, &mut s, &before, state.as_deref());
                    ui.add_space(40.0);
                },
            );
        });
        if scrolled.state.offset.y > 0.5 {
            let r = scrolled.inner_rect;
            ui.painter().hline(r.left()..=r.right(), r.top() + 0.5, egui::Stroke::new(1.0, BORDER_STRONG));
        }
        if s != before {
            self.apply(s);
        }
    }

    fn hint_for(&self, which: Shortcut) -> Option<String> {
        self.hotkey_hint.clone().filter(|_| self.recording_hotkey == Some(which))
    }

    fn session_section(&mut self, ui: &mut Ui, s: &mut Settings, state: Option<&ServiceState>) {
        let sessions = self.lib.clips.iter().filter(|c| c.session);
        let (count, bytes) = sessions.fold((0, 0), |(n, b), c| (n + 1, b + c.bytes));
        section(ui, "Sessions", "A session records everything from start to stop, so you can pick the best moments later.", |ui| {
            let error = state.and_then(|st| st.record_hotkey_error.clone()).map(|e| format!("Unavailable: {e}"));
            let warn = self.hint_for(Shortcut::Record).or(error);
            let desc = "Starts and stops a session. While one runs, the save shortcut also marks the moment.";
            row(ui, "Session shortcut", desc, warn.as_deref(), |ui| self.hotkey_recorder(ui, s, Shortcut::Record));

            let hourly = state.and_then(|st| st.session_hourly).map(|b| format!("About {} an hour. ", bytes_label(b))).unwrap_or_default();
            let desc = match s.session_video {
                SessionVideo::SameAsReplay => format!("{hourly}Uses the video settings above."),
                SessionVideo::Smaller => format!("{hourly}Up to 1080p at 60 fps. Clips you save with the shortcut keep full quality."),
            };
            row(ui, "Session video", &desc, None, |ui| {
                let options = [(SessionVideo::SameAsReplay, "Same as clips"), (SessionVideo::Smaller, "Smaller files")];
                segmented(ui, &mut s.session_video, &options, "Session video");
            });

            row(ui, "Record automatically", "Starts a session when one of these opens and stops when it closes.", None, |ui| {
                combo("record-apps", "Add a game\u{2026}", 150.0).show_ui(ui, |ui| {
                    ui.set_min_width(240.0);
                    let chosen = super::sources::pick_app(ui, &mut self.apps, &s.record_apps);
                    s.record_apps.extend(chosen);
                });
            });
            let mut remove = None;
            for (i, app) in s.record_apps.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.set_min_height(32.0);
                    ui.label(RichText::new(super::sources::short(&app.name)).font(font(12.5)).color(TEXT_SECONDARY)).on_hover_text(&app.name);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, icon::CLOSE, &format!("Stop recording {}", app.name), false).clicked() {
                            remove = Some(i);
                        }
                    });
                });
            }
            if let Some(i) = remove {
                s.record_apps.remove(i);
            }

            let using = match count {
                0 => String::new(),
                1 => format!("1 session uses {}. ", bytes_label(bytes)),
                n => format!("{n} sessions use {}. ", bytes_label(bytes)),
            };
            let desc = match s.session_limit_gb {
                None => format!("{using}Nothing is deleted on its own."),
                Some(_) => format!("{using}When a session ends over the limit, the oldest are deleted for good. Favorites and sessions used in a project stay."),
            };
            row(ui, "Storage limit", &desc, None, |ui| {
                let label = |gb: Option<u32>| match gb {
                    None => "No limit".to_string(),
                    Some(gb) if gb % 1000 == 0 => format!("{} TB", gb / 1000),
                    Some(gb) => format!("{gb} GB"),
                };
                combo("session-limit", label(s.session_limit_gb), 150.0).show_ui(ui, |ui| {
                    for gb in SESSION_LIMITS_GB {
                        ui.selectable_value(&mut s.session_limit_gb, gb, label(gb));
                    }
                });
            });
        });
    }

    fn settings_sections(&mut self, ui: &mut Ui, s: &mut Settings, before: &Settings, state: Option<&ServiceState>) {
        let track_error = |kind: TrackKind| -> Option<String> {
            state?.status.as_ref()?.tracks.iter().find(|t| t.kind == kind)?.error.as_ref()?;
            Some("Couldn't record this track. Details are in Diagnostics.".to_string())
        };

        section(ui, "Recording", "", |ui| {
            row(ui, "Instant Replay", "Keeps recent gameplay ready to save, using your graphics card's video encoder.", None, |ui| {
                toggle(ui, &mut s.replay_enabled, "Instant Replay");
            });
            row(ui, "Clip length", "How much is saved when you press the shortcut.", None, |ui| {
                let current = LENGTHS
                    .iter()
                    .find(|l| l.0 == s.replay_seconds)
                    .map(|l| l.1.to_string())
                    .unwrap_or_else(|| duration_label(s.replay_seconds as f64));
                combo("length", current, 150.0).show_ui(ui, |ui| {
                    for (v, label) in LENGTHS {
                        ui.selectable_value(&mut s.replay_seconds, v, label);
                    }
                });
            });
            let hotkey_error = state.and_then(|st| st.hotkey_error.clone()).map(|e| format!("Unavailable: {e}"));
            let warn = self.hint_for(Shortcut::Save).or(hotkey_error);
            row(ui, "Save shortcut", "Works while games are focused.", warn.as_deref(), |ui| self.hotkey_recorder(ui, s, Shortcut::Save));
            let problem = state.and_then(|st| st.voice_problem.as_deref());
            let desc = match state.and_then(|st| st.voice_downloading) {
                Some(percent) => format!("Downloading voice recognition\u{2026} {percent}%"),
                None => {
                    let download = crate::packs::voice_download_mb().map(|mb| format!(" The first time downloads {mb} MB.")).unwrap_or_default();
                    format!("Say \u{201c}{}\u{201d} instead of pressing the shortcut. Speech stays on this PC.{download}", s.voice_phrase)
                }
            };
            row(ui, "Save by voice", &desc, problem, |ui| {
                toggle(ui, &mut s.voice_save, "Save by voice");
            });
            if s.voice_save {
                let id = egui::Id::new("voice-phrase");
                let typed = ui.data(|d| d.get_temp::<String>(id));
                let warn = typed.filter(|t| crate::voice::too_short(t)).map(|_| format!("Too short, so \u{201c}{}\u{201d} is used instead.", crate::voice::DEFAULT_PHRASE));
                row(ui, "Phrase", "Two or more words you wouldn't say by accident.", warn.as_deref(), |ui| {
                    let mut text = ui.data_mut(|d| d.get_temp::<String>(id)).unwrap_or_else(|| s.voice_phrase.clone());
                    ui.set_max_width(220.0);
                    let field = text_field(ui, id, &mut text, crate::voice::DEFAULT_PHRASE, 1, 40);
                    if field.lost_focus() {
                        s.voice_phrase = crate::voice::clean_phrase(&text);
                    }
                    let typing = field.has_focus();
                    ui.data_mut(|d| {
                        if typing {
                            d.insert_temp(id, text);
                        } else {
                            d.remove_temp::<String>(id);
                        }
                    });
                });
            }
            row(ui, "Notices", "A small notice in the corner when a clip saves or a session starts. It never takes focus from your game.", None, |ui| {
                toggle(ui, &mut s.show_toast, "Notices");
            });
            row(ui, "Save glow", "A soft teal light along the top edge when a save finishes. It never appears in clips or takes focus.", None, |ui| {
                toggle(ui, &mut s.save_glow, "Save glow");
            });
        });

        section(ui, "Video", "Changing these restarts Instant Replay and clears what it has kept so far.", |ui| {
            if let Some(st) = state.filter(|st| !st.displays.is_empty()) {
                let app = st.status.as_ref().and_then(|x| x.app.clone()).filter(|_| s.capture_app.is_some() && s.capture_app == before.capture_app);
                let desc = match &s.capture_app {
                    None => "The screen that's recorded.".to_string(),
                    Some(_) => "Records only this app's window and sound. Clips start once it's open.".to_string(),
                };
                let warn = app.and_then(|a| a.problem);
                row(ui, "Record", &desc, warn.as_deref(), |ui| {
                    let current = match &s.capture_app {
                        Some(a) => super::sources::short(&a.name),
                        None => st.displays.get(s.display_index).map(|d| d.label()).unwrap_or_else(|| "Primary display".into()),
                    };
                    let apps = &mut self.apps;
                    wide_combo(ui, "display", current, |ui| super::sources::menu(ui, s, st, apps));
                });
            }
            row(ui, "Resolution", "Never upscaled past your display.", None, |ui| {
                segmented(ui, &mut s.resolution, &[(720, "720p"), (1080, "1080p"), (1440, "1440p"), (2160, "4K")], "Resolution");
            });
            row(ui, "Frame rate", "", None, |ui| {
                segmented(ui, &mut s.fps, &[(30, "30"), (60, "60"), (120, "120"), (144, "144")], "Frame rate");
            });
            let per_min = state.and_then(|st| st.info.as_ref()).map(|i| i.bitrate as f64 / 8.0 * 60.0);
            let quality_desc = match per_min {
                Some(b) if before.quality == s.quality => {
                    format!("About {} per minute at the current settings.", bytes_label(b as u64))
                }
                _ => "Higher quality makes larger files.".into(),
            };
            row(ui, "Quality", &quality_desc, None, |ui| {
                segmented(
                    ui,
                    &mut s.quality,
                    &[
                        (Quality::Standard, quality_label(Quality::Standard)),
                        (Quality::High, quality_label(Quality::High)),
                        (Quality::Ultra, quality_label(Quality::Ultra)),
                    ],
                    "Quality",
                );
            });
            let codecs = state.map(|st| st.codecs.clone()).unwrap_or_default();
            if codecs.len() > 1 || s.codec != VideoCodec::H264 {
                let note = state.and_then(|st| st.info.as_ref()).and_then(|i| i.codec_note.clone());
                let smaller: Vec<&str> = codecs.iter().filter(|c| **c != VideoCodec::H264).map(|c| c.label()).collect();
                let h264 = match smaller.as_slice() {
                    [one] => format!("H.264 plays everywhere. {one} makes smaller files at the same quality."),
                    more => format!("H.264 plays everywhere. {} make smaller files at the same quality.", more.join(" and ")),
                };
                let desc = match s.codec {
                    VideoCodec::H264 => h264.as_str(),
                    _ => "Smaller files at the same quality. Sharing converts clips to H.264 so they play everywhere.",
                };
                let mut options: Vec<(VideoCodec, &str)> = codecs.iter().map(|&c| (c, c.label())).collect();
                if !codecs.contains(&s.codec) {
                    options.push((s.codec, s.codec.label()));
                }
                row(ui, "Video format", desc, note.as_deref(), |ui| {
                    segmented(ui, &mut s.codec, &options, "Video format");
                });
            }
            row(ui, "Show cursor", "", None, |ui| {
                toggle(ui, &mut s.cursor, "Show cursor");
            });
            row(ui, "Record cursor track", "Saves pointer moves and clicks beside each clip.", None, |ui| {
                toggle(ui, &mut s.cursor_track, "Record cursor track");
            });
        });

        self.session_section(ui, s, state);

        let empty = Default::default();
        let devices = state.map(|st| &st.audio_devices).unwrap_or(&empty);
        section(
            ui,
            "Audio tracks",
            "Each source is saved on its own track. Choose a device to record only what plays there.",
            |ui| {
                let running_chat = state.and_then(|st| st.info.as_ref()).and_then(|i| i.chat_app.clone());
                let game_desc = match (&s.game_device, s.chat_audio && s.chat_device.is_none()) {
                    (None, _) if s.capture_app.is_some() => "Only the recorded app's sound.".into(),
                    (None, true) => format!("Every app except {}.", running_chat.as_deref().unwrap_or("your voice chat app")),
                    (None, false) => "Every app.".into(),
                    (Some(_), _) => "Everything that plays on this device.".into(),
                };
                let missing = |id: &Option<String>, list: &[AudioDevice]| {
                    (!list.is_empty() && id.as_ref().is_some_and(|id| !list.iter().any(|d| &d.id == id)))
                        .then(|| "This device isn't connected right now.".to_string())
                };
                let err = missing(&s.game_device, &devices.outputs).or_else(|| track_error(TrackKind::Game));
                let game_default = s.capture_app.as_ref().map_or_else(|| "All apps".to_string(), |a| super::sources::short(&a.name));
                row(ui, "Game", &game_desc, err.as_deref(), |ui| {
                    toggle(ui, &mut s.game_audio, "Game audio");
                    ui.add_space(10.0);
                    device_combo(ui, "game-device", &mut s.game_device, &devices.outputs, &game_default, s.game_audio);
                });
                let chat_desc = match (&s.chat_device, state.and_then(|st| st.info.as_ref())) {
                    (Some(_), _) => "Everything that plays on this device.".to_string(),
                    (None, Some(i)) if s.chat_audio => match &i.chat_app {
                        Some(app) => format!("{app} is on its own track."),
                        None => "Discord, Vesktop, TeamSpeak or Mumble go on their own track as soon as one is running.".into(),
                    },
                    _ => "Your voice chat app (Discord, Vesktop, TeamSpeak or Mumble), on its own track.".into(),
                };
                let err = missing(&s.chat_device, &devices.outputs).or_else(|| track_error(TrackKind::Chat));
                row(ui, "Chat", &chat_desc, err.as_deref(), |ui| {
                    toggle(ui, &mut s.chat_audio, "Chat audio");
                    ui.add_space(10.0);
                    device_combo(ui, "chat-device", &mut s.chat_device, &devices.outputs, "Voice chat app", s.chat_audio);
                });
                let mic_desc =
                    if s.mic_device.is_none() { "Follows the Windows default microphone." } else { "Always this microphone." };
                let err = missing(&s.mic_device, &devices.inputs).or_else(|| track_error(TrackKind::Microphone));
                row(ui, "Microphone", mic_desc, err.as_deref(), |ui| {
                    toggle(ui, &mut s.microphone, "Microphone");
                    ui.add_space(10.0);
                    device_combo(ui, "mic-device", &mut s.mic_device, &devices.inputs, "Windows default", s.microphone);
                });
            },
        );

        section(ui, "Editing", "", |ui| {
            row(ui, "Starting levels", "Track volumes a new edit or montage starts with.", None, |ui| {
                for (i, name, color) in [(2, "Microphone", MIC), (1, "Chat", CHAT), (0, "Game", GAME)] {
                    ui.allocate_ui_with_layout(vec2(104.0, 36.0), Layout::top_down(Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let level = s.default_levels[i];
                        ui.label(RichText::new(format!("{name} {level}%")).font(font(11.5)).color(TEXT_DESCRIPTION));
                        let mut v = level as f32 / 100.0;
                        if fader(ui, &mut v, color, 100.0, name).changed() {
                            s.default_levels[i] = (v * 100.0).round() as u8;
                        }
                    });
                }
            });
        });

        let auto = state.and_then(|st| st.auto.as_ref());
        let (mic_on, replay_on) = (s.microphone, s.replay_enabled);
        self.auto_capture_section(ui, &mut s.auto_capture, auto, mic_on, replay_on);

        let dir = s.clips_dir();
        let count = self.lib.clips.len();
        section(ui, "Storage", "", |ui| {
            let desc = format!(
                "{}\n{} {} \u{b7} {}",
                dir.display(),
                count,
                if count == 1 { "clip" } else { "clips" },
                bytes_label(self.lib.total_bytes)
            );
            row(ui, "Clips folder", &desc, None, |ui| {
                let picking = self.folder_pick.is_some();
                let label = if picking { "Choosing\u{2026}" } else { "Change\u{2026}" };
                if button(ui, Kind::Secondary, None, label, !picking).clicked() {
                    self.folder_pick = Some(pick_folder());
                }
                if button(ui, Kind::Ghost, Some(icon::FOLDER), "Open", true).clicked() {
                    shell::open_folder(&dir);
                }
            });
        });

        self.ai_apps_section(ui);

        let update = state.map(|st| st.update.clone()).unwrap_or_default();
        section(ui, "Updates", "", |ui| {
            use crate::update::UpdatePhase as P;
            let current = if update.current.is_empty() { crate::update::CURRENT.to_string() } else { update.current.clone() };
            let (desc, warn) = match &update.phase {
                P::Checking => ("Checking for updates\u{2026}".to_string(), None),
                P::Downloading { version, fraction } => (format!("Downloading {version}\u{2026} {:.0}%", fraction * 100.0), None),
                P::Ready { version } => (format!("Version {version} is downloaded. It installs when Switchboard restarts."), None),
                P::UpToDate => ("You have the latest version.".to_string(), None),
                P::Failed { message } => (String::new(), Some(format!("Couldn't update: {message}"))),
                P::Idle if s.auto_update => (String::new(), None),
                P::Idle => ("Automatic updates are off.".to_string(), None),
            };
            row(ui, &format!("Version {current}"), &desc, warn.as_deref(), |ui| match &update.phase {
                P::Ready { .. } => {
                    if button(ui, Kind::Primary, None, "Restart to update", true).clicked() {
                        self.link.send(Request::InstallUpdate);
                    }
                }
                P::Checking | P::Downloading { .. } => {
                    button(ui, Kind::Secondary, None, "Check now", false);
                }
                _ => {
                    if button(ui, Kind::Secondary, None, "Check now", true).clicked() {
                        self.link.send(Request::CheckForUpdates);
                    }
                }
            });
            row(
                ui,
                "Automatic updates",
                "Downloads new versions in the background. They install the next time Switchboard starts.",
                None,
                |ui| {
                    toggle(ui, &mut s.auto_update, "Automatic updates");
                },
            );
        });

        section(ui, "General", "", |ui| {
            row(ui, "Start with Windows", "Starts in the tray when you sign in.", None, |ui| {
                toggle(ui, &mut s.start_with_windows, "Start with Windows");
            });
            let copied_id = ui.make_persistent_id("diagnostics-copied");
            let now = ui.input(|i| i.time);
            let copied = ui.data(|d| d.get_temp::<f64>(copied_id)).is_some_and(|t| now - t < 4.0);
            let report_desc = if copied {
                "Diagnostics are on your clipboard. Paste them into the issue."
            } else {
                "Opens a GitHub issue and copies diagnostics to paste into it. Issues are public."
            };
            row(ui, "Report a problem", report_desc, None, |ui| {
                if button(ui, Kind::Secondary, Some(icon::OPEN_EXTERNAL), "Report", true).clicked() {
                    let text = crate::diagnostics::report(state, self.ui_memory.0);
                    if shell::copy_text(&text).is_ok() {
                        ui.data_mut(|d| d.insert_temp(copied_id, now));
                    } else {
                        self.tell(false, "The diagnostics couldn't be copied. Use Copy diagnostics below, then paste them into the issue.".into());
                    }
                    shell::open_url(&crate::diagnostics::issue_url(state));
                }
            });
            if copied {
                ui.ctx().request_repaint_after(std::time::Duration::from_secs(4));
            }
            row(ui, "Quit Switchboard", "Stops Instant Replay, saves any session being recorded and removes the tray icon.", None, |ui| {
                if button(ui, Kind::Secondary, None, "Quit", true).clicked() {
                    self.link.send(Request::Quit);
                }
            });
        });

        self.diagnostics(ui);
    }

    fn ai_apps_section(&mut self, ui: &mut Ui) {
        const COPIED_FOR: f64 = 2.0;
        let note = "Connect an AI app through MCP so you can ask it to save clips, search your library, look at clips, export videos, and change settings.";
        section(ui, "AI apps", note, |ui| {
            for (app, description, label, setup) in [
                ("Claude Code", "Copies a command you run once in a terminal to add Switchboard.", "Copy command", crate::mcp::claude_code as fn() -> String),
                ("Codex", "Paste the copied command into a terminal and run it once.", "Copy command", crate::mcp::codex),
                ("Other apps", "A JSON entry that goes in your app\u{2019}s MCP settings file.", "Copy JSON", crate::mcp::json_entry),
            ] {
                row(ui, app, description, None, |ui| {
                    let copied_id = egui::Id::new(("ai-app-copied", app));
                    let now = ui.input(|i| i.time);
                    let copied = ui.data(|d| d.get_temp::<f64>(copied_id)).is_some_and(|t| now - t < COPIED_FOR);
                    if button(ui, Kind::Secondary, Some(icon::COPY), if copied { "Copied" } else { label }, true).clicked() {
                        if shell::copy_text(&setup()).is_ok() {
                            ui.data_mut(|d| d.insert_temp(copied_id, now));
                            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(COPIED_FOR));
                        } else {
                            self.tell(false, "Couldn\u{2019}t copy to the clipboard. Please try again.".into());
                        }
                    }
                });
            }
        });
    }

    fn auto_capture_section(&mut self, ui: &mut Ui, a: &mut AutoCaptureSettings, status: Option<&AutoStatus>, mic_on: bool, replay_on: bool) {
        let note = if replay_on {
            "Saves clips from Instant Replay without the shortcut."
        } else {
            "Saves clips from Instant Replay without the shortcut. Turn on Instant Replay to use it."
        };
        section(ui, "Auto Capture", note, |ui| {
            row(ui, "Game events", "Saves a clip when a supported game reports a kill, a round win or another highlight.", None, |ui| {
                toggle(ui, &mut a.enabled, "Game events");
            });
            if a.enabled {
                row(ui, "Clip timing", "Kept before and after each event.", None, |ui| {
                    seconds_combo(ui, "auto-post", &mut a.post_roll_seconds, &[0, 5, 10, 15, 20, 30, 45, 60], "after");
                    ui.add_space(8.0);
                    seconds_combo(ui, "auto-pre", &mut a.pre_roll_seconds, &[5, 10, 15, 20, 30, 45, 60, 90, 120], "before");
                });
                let merge_desc = format!("Events less than {} s apart are saved as one clip.", a.merge_threshold_seconds);
                row(ui, "Combine nearby events", &merge_desc, None, |ui| {
                    toggle(ui, &mut a.merge_nearby_events, "Combine nearby events");
                    if a.merge_nearby_events {
                        ui.add_space(8.0);
                        seconds_combo(ui, "auto-merge", &mut a.merge_threshold_seconds, &[5, 10, 15, 20, 30, 45, 60], "apart");
                    }
                });
                row(ui, "Notify when saved", "Shows the saved-clip notice for Auto Capture clips.", None, |ui| {
                    toggle(ui, &mut a.notify_when_saved, "Notify when saved");
                });
                match status {
                    None if !replay_on => row(ui, "Games", "Supported games show here while Instant Replay is on.", None, |_| {}),
                    None => row(ui, "Games", "Checking for supported games\u{2026}", None, |_| {}),
                    Some(st) => {
                        for p in &st.providers {
                            self.game_row(ui, a, p, st.active_game.as_deref());
                        }
                    }
                }
            }

            let r = &mut a.reaction_clipping;
            let reactions_desc = if r.enabled && !mic_on {
                "Saves a clip when you shout or laugh into your microphone. Turn on the Microphone track to use this."
            } else {
                "Saves a clip when you shout or laugh into your microphone."
            };
            row(ui, "Reactions", reactions_desc, None, |ui| {
                toggle(ui, &mut r.enabled, "Reactions");
            });
            if r.enabled {
                row(ui, "Sensitivity", "Higher catches quieter reactions, and more false ones.", None, |ui| {
                    segmented(
                        ui,
                        &mut r.sensitivity,
                        &[(Sensitivity::Low, "Low"), (Sensitivity::Balanced, "Balanced"), (Sensitivity::High, "High")],
                        "Sensitivity",
                    );
                });
                row(ui, "Reaction timing", "Kept before and after each reaction.", None, |ui| {
                    seconds_combo(ui, "react-post", &mut r.post_roll_seconds, &[0, 5, 10, 15, 20, 30], "after");
                    ui.add_space(8.0);
                    seconds_combo(ui, "react-pre", &mut r.pre_roll_seconds, &[5, 10, 15, 20, 30, 45, 60], "before");
                });
                row(ui, "Cooldown", "Waits this long before saving another reaction.", None, |ui| {
                    seconds_combo(ui, "react-cooldown", &mut r.cooldown_seconds, &[5, 10, 15, 30, 45, 60, 90, 120], "wait");
                });
            }
        });
    }

    /// One supported game: status, on/off, setup, and which events save clips.
    fn game_row(&mut self, ui: &mut Ui, a: &mut AutoCaptureSettings, p: &ProviderRow, active: Option<&str>) {
        let usable = p.support != "unavailable";
        let mut on = a.game(&p.game_id).map(|g| g.enabled).unwrap_or(true);
        let before = on;
        row(ui, &p.name, &provider_text(p, active), None, |ui| {
            if !usable {
                ui.label(RichText::new("Unavailable").font(font(12.5)).color(TEXT_MUTED));
                return;
            }
            toggle(ui, &mut on, &p.name);
            if p.availability == "setup-required" {
                ui.add_space(8.0);
                if button(ui, Kind::Secondary, None, "Set up", true).clicked() {
                    self.link.send(Request::SetupProvider { id: p.id.clone() });
                }
            }
        });
        if on != before {
            a.games.entry(p.game_id.clone()).or_default().enabled = on;
        }
        if !(usable && on) || p.events.is_empty() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            for &e in &p.events {
                let enabled = a.game(&p.game_id).map(|g| g.event_enabled(e)).unwrap_or(e.enabled_by_default());
                let chip = event_chip(ui, enabled, e.settings_label());
                if chip.clicked() {
                    a.games.entry(p.game_id.clone()).or_default().events.insert(e, !enabled);
                }
            }
        });
        ui.add_space(10.0);
    }

    fn diagnostics(&mut self, ui: &mut Ui) {
        ui.add_space(22.0);
        let id = ui.make_persistent_id("diagnostics-open");
        let open = ui.data(|d| d.get_temp::<bool>(id).unwrap_or(false));
        let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click());
        r.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::CollapsingHeader, true, open, "Diagnostics"));
        let p = ui.painter();
        let chevron = if open { icon::CHEVRON_DOWN } else { icon::CHEVRON_RIGHT };
        let color = if r.hovered() { TEXT } else { TEXT_SECONDARY };
        let g = p.layout_no_wrap("Diagnostics".into(), font_strong(14.0), color);
        let gw = g.size().x;
        p.galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, color);
        p.text(pos2(rect.left() + gw + 12.0, rect.center().y + 1.0), Align2::CENTER_CENTER, chevron, font_icon(10.0), TEXT_DESCRIPTION);
        super::widgets::focus_ring(ui, &r, R_CONTROL);
        if r.clicked() {
            ui.data_mut(|d| d.insert_temp(id, !open));
        }
        if !open {
            return;
        }
        let Some(st) = self.state.clone() else {
            ui.add_space(6.0);
            ui.label(RichText::new("Switchboard isn't running in the background, so there's nothing to show.").font(font(12.5)).color(TEXT_DESCRIPTION));
            return;
        };
        let mut rows: Vec<(&str, String)> = Vec::new();
        rows.push((
            "Replay",
            match &st.replay {
                ReplayState::Off => "off".into(),
                ReplayState::Starting => "starting".into(),
                ReplayState::Running => "running".into(),
                ReplayState::Failed { message, .. } => format!("failed: {message}"),
            },
        ));
        if let Some(i) = &st.info {
            rows.push(("Encoder", format!("{} on {}", i.encoder, i.adapter)));
            rows.push((
                "Output",
                format!("{}\u{d7}{} \u{b7} {} fps \u{b7} {:.1} Mbps", i.width, i.height, i.fps, i.bitrate as f64 / 1e6),
            ));
            rows.push(("Display", i.display.clone()));
        }
        if let Some(s) = &st.status {
            rows.push(("Frames", format!("{} encoded \u{b7} {} skipped", s.frames_encoded, s.frames_skipped)));
            rows.push(("Capture reconnects", s.capture_reopens.to_string()));
            rows.push(("Replay cache", bytes_label(s.cache_bytes)));
            for t in &s.tracks {
                let v = match &t.error {
                    Some(e) => format!("error: {e}"),
                    None => format!("level {:.2}", t.level),
                };
                rows.push((t.kind.label(), v));
            }
        }
        rows.push(("Background memory", format!("{:.0} MB private", st.service_memory as f64 / 1e6)));
        rows.push(("Window memory", format!("{:.0} MB private", self.ui_memory.0 as f64 / 1e6)));
        ui.add_space(6.0);
        Frame::new().fill(SURFACE_1).corner_radius(CornerRadius::same(R_OVERLAY)).inner_margin(Margin::same(16)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("diagnostics").num_columns(2).spacing([28.0, 0.0]).min_row_height(24.0).show(ui, |ui| {
                for (k, v) in rows {
                    ui.label(RichText::new(k).font(font(12.5)).color(TEXT_DESCRIPTION));
                    ui.label(RichText::new(v).font(font_mono(12.0)).color(TEXT_SECONDARY));
                    ui.end_row();
                }
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let copied_id = ui.make_persistent_id("diagnostics-panel-copied");
                let now = ui.input(|i| i.time);
                let copied = ui.data(|d| d.get_temp::<f64>(copied_id)).is_some_and(|t| now - t < 2.0);
                let label = if copied { "Copied" } else { "Copy diagnostics" };
                if button(ui, Kind::Secondary, Some(icon::COPY), label, true).clicked() {
                    let text = crate::diagnostics::report(Some(&st), self.ui_memory.0);
                    if shell::copy_text(&text).is_ok() {
                        ui.data_mut(|d| d.insert_temp(copied_id, now));
                        ui.ctx().request_repaint_after(std::time::Duration::from_secs(2));
                    }
                }
                if button(ui, Kind::Ghost, Some(icon::FOLDER), "Open logs folder", true).clicked() {
                    let dir = switchboard_log::logs_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    shell::open_folder(&dir);
                }
            });
        });
    }

    fn hotkey_recorder(&mut self, ui: &mut Ui, s: &mut Settings, which: Shortcut) {
        if self.recording_hotkey == Some(which) {
            let captured = ui.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key { key, pressed: true, modifiers, .. } => Some((*key, *modifiers)),
                    _ => None,
                })
            });
            let r = button(ui, Kind::Secondary, None, "Press a shortcut\u{2026}", true);
            ui.painter().rect_stroke(
                r.rect,
                CornerRadius::same(R_CONTROL),
                egui::Stroke::new(1.0, ACCENT),
                egui::StrokeKind::Inside,
            );
            if let Some((key, m)) = captured {
                if key == egui::Key::Escape {
                    self.recording_hotkey = None;
                    self.hotkey_hint = None;
                } else if let Some(text) = shortcut_text(key, m) {
                    if global_hotkey::hotkey::HotKey::from_str(&text).is_ok() {
                        let (mine, other, taken) = match which {
                            Shortcut::Save => (&mut s.hotkey, &s.record_hotkey, "starts sessions"),
                            Shortcut::Record => (&mut s.record_hotkey, &s.hotkey, "saves clips"),
                        };
                        if &text == other {
                            self.hotkey_hint = Some(format!("{text} already {taken}."));
                        } else {
                            *mine = text;
                            self.recording_hotkey = None;
                            self.hotkey_hint = None;
                        }
                    } else {
                        self.hotkey_hint = Some(format!("{text} can't be used as a global shortcut."));
                    }
                } else if !matches!(key, egui::Key::Tab) {
                    self.hotkey_hint = Some("Use a function key, or a key with Ctrl, Alt or Shift.".into());
                }
            }
            if r.clicked_elsewhere() {
                self.recording_hotkey = None;
                self.hotkey_hint = None;
            }
        } else {
            if button(ui, Kind::Secondary, None, "Change", true).clicked() {
                self.recording_hotkey = Some(which);
                self.hotkey_hint = None;
            }
            keycaps(ui, if which == Shortcut::Save { &s.hotkey } else { &s.record_hotkey }, false);
        }
    }
}
