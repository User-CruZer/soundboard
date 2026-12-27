//! A pad's settings, which take the place of the levels: what they show, catching a new hotkey,
//! the preview, and deleting with undo.

use super::controls::{
    FIELD_HEIGHT, KEY_WIDTH, arrows, checkbox, choose, hint, row, slider, small_button,
};
use super::{App, COLORS, theme};
use crate::audio::RATE;
use crate::backend::Backend;
use crate::hotkeys::HotkeyAction;
use crate::library::{BoardId, Pad, PadId, PressAgain, UNDO_TIME};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, Id, Rect, Role, ScrollArea, Sense, Stroke, StrokeKind,
    TextEdit, UiBuilder, Vec2, WidgetInfo,
};
use std::time::{Duration, Instant};

const WIDTH: f32 = 236.0;
/// The panel without its margins.
const INSIDE: f32 = WIDTH - 24.0;
/// The line with the heading and Done.
const HEADING: f32 = 28.0;
const FIELD: Vec2 = Vec2::new(KEY_WIDTH, FIELD_HEIGHT);
const NAME_LENGTH: usize = 24;
/// The closest that the start and the end of a sound can come: 50 ms.
const SHORTEST: u32 = RATE / 20;
/// What an arrow key moves a trim handle by: 10 ms.
const TRIM_STEP: u32 = RATE / 100;
const VOLUMES: std::ops::RangeInclusive<u8> = 10..=100;

const WHO_HEARS: &str = "Friends don't hear a preview. Viewers do if you're live.";

/// The settings that are open.
pub(super) struct Editor {
    pub(super) pad: PadId,
    /// What is in the name box.
    name: String,
    /// The name from before the box got the keyboard, which an empty box keeps.
    old_name: String,
}

impl<B: Backend> App<B> {
    /// Opens the pad's settings, in place of any others.
    pub(super) fn edit(&mut self, id: PadId) {
        if self.editor.as_ref().is_some_and(|editor| editor.pad == id) {
            return;
        }
        let Some(name) = self.library.pad(id).map(|pad| pad.name.clone()) else {
            return;
        };
        self.close_editor();
        self.editor = Some(Editor {
            pad: id,
            name: name.clone(),
            old_name: name,
        });
    }

    pub(super) fn close_editor(&mut self) {
        let Some(editor) = self.editor.take() else {
            return;
        };
        self.backend.stop_preview(editor.pad);
        self.leave_keys();
    }

    /// Closes the settings of a pad that is gone.
    pub(super) fn watch_editor(&mut self) {
        let pad = self.editor.as_ref().map(|editor| editor.pad);
        if pad.is_some_and(|pad| self.library.pad(pad).is_none()) {
            self.close_editor();
        }
    }

    fn delete_pad(&mut self, id: PadId) {
        self.close_editor();
        let Some(removed) = self.library.remove_pad(id) else {
            return;
        };
        let now = Instant::now();
        self.deleted = Some((removed.pad.name.clone(), now));
        self.forget(id);
        self.trash.put(removed, now);
        self.trash_until = Some(now + UNDO_TIME);
    }

    pub(super) fn undo_delete(&mut self) {
        self.deleted = None;
        let Some(removed) = self.trash.undo(Instant::now()) else {
            return;
        };
        let id = removed.pad.id;
        self.library.restore_pad(removed);
        if let (Some(loader), Some(pad)) = (&self.loader, self.library.pad(id)) {
            loader.changed(pad.clone());
        }
    }

    /// Lets go of the pads that can't be brought back any more, and of their files.
    pub(super) fn empty_trash(&mut self, ctx: &egui::Context, now: Instant) {
        if self
            .deleted
            .as_ref()
            .is_some_and(|(_, since)| now.duration_since(*since) > UNDO_TIME)
        {
            self.deleted = None;
        }
        let Some(until) = self.trash_until else {
            return;
        };
        let gone = self.trash.take_expired(now);
        self.doomed
            .extend(gone.into_iter().map(|removed| removed.pad.file));
        // Only once the library without them is on the disk.
        if self.save_at.is_none() {
            self.delete_copies();
        }
        if now > until {
            self.trash_until = None;
        } else {
            // Also while nothing draws the window.
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    /// For after `Engine::shutdown`: deletes the files of the pads that were deleted.
    pub fn delete_leftovers(&mut self) {
        // A library that couldn't be saved may still be using them on the disk.
        if self.save_at.is_some() {
            return;
        }
        // By then every one of them is past undoing.
        let gone = self.trash.take_expired(Instant::now() + 2 * UNDO_TIME);
        self.doomed
            .extend(gone.into_iter().map(|removed| removed.pad.file));
        self.delete_copies();
    }

    pub(super) fn settings_panel(&mut self, ui: &mut egui::Ui) {
        let Some(id) = self.editor.as_ref().map(|editor| editor.pad) else {
            return;
        };
        let frame = egui::Frame::NONE.fill(theme::PANEL);
        egui::Panel::right("pad settings")
            .exact_size(WIDTH)
            .resizable(false)
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                let all = ui.max_rect();
                ui.painter()
                    .vline(all.left() + 0.5, all.y_range(), (1.0, theme::LINE));
                // The heading stays, so that Done is in reach. The rest scrolls below it.
                let heading =
                    Rect::from_min_size(all.min + Vec2::splat(12.0), Vec2::new(INSIDE, HEADING));
                ui.painter().text(
                    heading.left_center(),
                    Align2::LEFT_CENTER,
                    "Pad settings",
                    theme::medium(ui, 16.0),
                    theme::INK,
                );
                let font = theme::medium(ui, 15.0);
                let width = theme::width_of(ui, "Done", font.clone()) + 26.0;
                let done = Rect::from_min_max(
                    egui::pos2(heading.right() - width, heading.top()),
                    heading.max,
                );
                if small_button(ui, done, "Done", font).clicked() {
                    self.close_editor();
                    return;
                }
                let below = Rect::from_min_max(
                    egui::pos2(all.left() + 1.0, heading.bottom() + 4.0),
                    all.max,
                );
                ui.scope_builder(UiBuilder::new().max_rect(below), |ui| {
                    ScrollArea::vertical()
                        .id_salt(("pad settings", id))
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            let margin = egui::Margin {
                                left: 11,
                                right: 12,
                                top: 6,
                                bottom: 12,
                            };
                            egui::Frame::NONE
                                .inner_margin(margin)
                                .show(ui, |ui| self.settings(ui, id));
                        });
                });
            });
    }

    fn settings(&mut self, ui: &mut egui::Ui, id: PadId) {
        let Some(mut pad) = self.library.pad(id).cloned() else {
            return;
        };
        ui.spacing_mut().item_spacing = Vec2::new(0.0, 10.0);
        self.name_box(ui, &mut pad);
        swatches(ui, &mut pad);
        if self.broken.contains_key(&id) {
            if theme::button(ui, "Choose a file", None, INSIDE).clicked() {
                self.choose_files(Some(id));
            }
        } else {
            trim(ui, &mut pad);
        }
        let rect = row(ui, INSIDE, "Volume", Vec2::new(FIELD.x, 20.0));
        slider(ui, rect, "Volume", &mut pad.volume, VOLUMES);
        // The hotkey works on the library itself, so what was changed above goes there first.
        self.apply(&pad);
        let rect = row(ui, INSIDE, "Hotkey", FIELD);
        self.hotkey_field(ui, HotkeyAction::Pad(id), rect);
        let Some(mut pad) = self.library.pad(id).cloned() else {
            return;
        };

        let rect = row(ui, INSIDE, "Press again", FIELD);
        let choices = [
            (PressAgain::StartOver, "Start over"),
            (PressAgain::Stop, "Stop"),
            (PressAgain::Overlap, "Overlap"),
        ];
        choose(ui, rect, "Press again", &mut pad.press_again, &choices);
        let rect = row(ui, INSIDE, "Loop", Vec2::splat(20.0));
        checkbox(ui, rect, "Loop", &mut pad.looped);
        self.apply(&pad);

        let rect = row(ui, INSIDE, "Board", FIELD);
        let boards = &self.library.boards;
        let names: Vec<(BoardId, &str)> = boards.iter().map(|b| (b.id, b.name.as_str())).collect();
        let on = boards
            .iter()
            .find(|board| board.pads.iter().any(|other| other.id == id));
        let Some(mut board) = on.map(|board| board.id) else {
            return;
        };
        if choose(ui, rect, "Board", &mut board, &names) {
            self.library.move_pad(id, board, usize::MAX);
        }

        let mut delete = false;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let half = (INSIDE - 8.0) / 2.0;
            self.preview_button(ui, id, half);
            delete = theme::button(ui, "Delete", None, half).clicked();
        });
        hint(ui, WHO_HEARS);
        if delete {
            self.delete_pad(id);
        }
    }

    /// Takes what was changed into the library.
    fn apply(&mut self, pad: &Pad) {
        if let Some(there) = self.library.pad_mut(pad.id)
            && there != pad
        {
            *there = pad.clone();
        }
    }

    fn name_box(&mut self, ui: &mut egui::Ui, pad: &mut Pad) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let rect = row(ui, INSIDE, "Name", FIELD);
        let id = Id::unique("pad name");
        let typing = ui.memory(|memory| memory.has_focus(id));
        if !typing {
            editor.name.clone_from(&pad.name);
            editor.old_name.clone_from(&pad.name);
        }
        let edge = if typing { theme::INK2 } else { theme::EDGE };
        theme::card(ui, rect, theme::WELL, edge, theme::RADIUS);
        let inside = rect.shrink2(Vec2::new(8.0, 0.0));
        let edit = TextEdit::singleline(&mut editor.name)
            .id(id)
            .frame(egui::Frame::NONE)
            .margin(egui::Margin::ZERO)
            .font(theme::regular(14.0))
            .char_limit(NAME_LENGTH)
            .desired_width(inside.width())
            .min_size(inside.size())
            .align(Align2::LEFT_CENTER);
        let response = ui.put(inside, edit);
        ui.ctx()
            .accesskit_node_builder(response.id, |node| node.set_label("Name"));
        if response.changed() {
            let typed = editor.name.trim();
            let name = if typed.is_empty() {
                &editor.old_name
            } else {
                typed
            };
            pad.name = name.to_string();
        }
    }

    fn preview_button(&mut self, ui: &mut egui::Ui, id: PadId, width: f32) {
        let on = self.backend.previewing() == Some(id);
        let label = if on { "Stop preview" } else { "Preview" };
        if !theme::button(ui, label, None, width).clicked() {
            return;
        }
        if on {
            self.backend.stop_preview(id);
        } else if !self.cant_play(id) {
            self.backend.preview(id);
        }
    }
}

fn swatches(ui: &mut egui::Ui, pad: &mut Pad) {
    const SIDE: f32 = 22.0;
    let (line, _) = ui.allocate_exact_size(Vec2::new(INSIDE, SIDE), Sense::hover());
    let step = (INSIDE - SIDE) / (COLORS.len() - 1) as f32;
    for (number, color) in COLORS.into_iter().enumerate() {
        let corner = line.min + Vec2::new(number as f32 * step, 0.0);
        let rect = Rect::from_min_size(corner, Vec2::splat(SIDE));
        let response = ui.interact(rect, Id::unique(("swatch", number)), Sense::click());
        let name = format!("{color:?}");
        let picked = pad.color == color;
        response.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, picked, &name));
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), theme::pad_color(color));
        if picked {
            ui.painter().rect_stroke(
                rect.expand(2.0),
                CornerRadius::same(6),
                Stroke::new(2.0, theme::INK),
                StrokeKind::Outside,
            );
        } else {
            theme::focus_ring(ui, &response, rect, 4);
        }
        if response.clicked() {
            pad.color = color;
        }
    }
}

/// The whole sound's waveform, with a handle where the pad starts and one where it ends.
fn trim(ui: &mut egui::Ui, pad: &mut Pad) {
    const HANDLE: f32 = 5.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(INSIDE, 56.0), Sense::hover());
    let frames = pad.frames.max(1) as f32;
    let at = |frame: u32| rect.left() + frame as f32 / frames * rect.width();
    ui.painter()
        .rect_filled(rect, CornerRadius::same(theme::RADIUS), theme::WELL);

    // Where the two come close, each keeps its own side.
    let between = (at(pad.start) + at(pad.end)) / 2.0;
    let areas = [
        (
            "Start",
            at(pad.start) - HANDLE,
            (at(pad.start) + HANDLE).min(between),
        ),
        (
            "End",
            (at(pad.end) - HANDLE).max(between),
            at(pad.end) + HANDLE,
        ),
    ];
    for (name, left, right) in areas {
        let area = Rect::from_x_y_ranges(left..=right, rect.y_range());
        let response = ui.interact(area, Id::unique(("trim", name)), Sense::click_and_drag());
        if response.clicked() || response.drag_started() {
            response.request_focus();
        }
        let now = if name == "Start" { pad.start } else { pad.end };
        let mut wanted = None;
        if response.dragged()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            let part = ((pointer.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            wanted = Some((part * frames).round() as u32);
        }
        let steps = arrows(ui, &response);
        if steps != 0 {
            wanted = Some(now.saturating_add_signed(steps * TRIM_STEP as i32));
        }
        if let Some(frame) = wanted {
            if name == "Start" {
                pad.start = frame.min(pad.end.saturating_sub(SHORTEST));
            } else {
                pad.end = frame.max(pad.start + SHORTEST).min(pad.frames);
            }
        }
        let seconds = if name == "Start" { pad.start } else { pad.end };
        let seconds = f64::from(seconds) / f64::from(RATE);
        response.widget_info(|| WidgetInfo::slider(true, seconds, name));
        theme::focus_ring(ui, &response, area, 3);
    }

    let color = theme::pad_color(pad.color);
    let faint: Color32 = color.gamma_multiply(0.25);
    let bars = pad.wave.len().max(1) as f32;
    let step = rect.width() / bars;
    for (number, bar) in pad.wave.iter().enumerate() {
        let height = (f32::from(*bar) / 255.0).max(0.07) * 44.0;
        let left = rect.left() + (number as f32 + 0.175) * step;
        let shape = Rect::from_min_size(
            egui::pos2(left, rect.center().y - height / 2.0),
            Vec2::new(0.65 * step, height),
        );
        let outside = (number as f32) / bars < pad.start as f32 / frames - 0.01
            || (number + 1) as f32 / bars > pad.end as f32 / frames + 0.02;
        ui.painter()
            .rect_filled(shape, 0.0, if outside { faint } else { color });
    }
    for frame in [pad.start, pad.end] {
        let line = Rect::from_x_y_ranges(at(frame) - 2.0..=at(frame) + 2.0, rect.y_range());
        ui.painter().rect_filled(line, 0.0, theme::INK);
    }
}
