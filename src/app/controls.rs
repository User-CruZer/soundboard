//! The drawn controls that the pad settings, the settings and the setup share, and the hotkey
//! field with the catching of its key.

use super::{App, theme};
use crate::backend::Backend;
use crate::hotkeys::{self, Captured, HotkeyAction, HotkeyProblem};
use crate::library::hotkey_owner;
use eframe::egui::{
    self, Align2, CornerRadius, Event, EventFilter, FontId, Id, Key, Rect, Response, RichText,
    Role, ScrollArea, Sense, Stroke, UiBuilder, Vec2, WidgetInfo,
};
use std::ops::RangeInclusive;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

/// A field or a list in a page's row is this high.
pub(super) const FIELD_HEIGHT: f32 = 32.0;
/// A hotkey's field is this wide, in the pad settings and on a page.
pub(super) const KEY_WIDTH: f32 = 128.0;
/// The captions of a page's rows are this wide, and their controls at most this.
const CAPTION: f32 = 170.0;
const CONTROL: f32 = 320.0;
/// A page's column is at most this wide.
const COLUMN: f32 = 600.0;
/// Between two groups of a page, and between two things in one.
const BETWEEN_GROUPS: f32 = 28.0;
const BETWEEN: f32 = 10.0;
/// The key that was caught can reach the window a little after the answer of the capture.
const KEY_ARRIVES_BY: Duration = Duration::from_millis(200);

const NOT_ALLOWED: &str = "Use an F-key, a numpad key with Num Lock on, or a combination with \
     Ctrl or Alt. Then typing never sets off a sound.";
const NOT_IN_GAME: &str = "Not working in a game? It may run as administrator. Turn the \
     soundboard off, right-click it and choose Run as administrator.";

/// The hotkey fields that show, and the key that is being caught.
#[derive(Default)]
pub(super) struct Keys {
    catching: Option<HotkeyAction>,
    /// Where the field that catches was drawn last.
    field: Option<Rect>,
    fields: Vec<Field>,
}

/// What one of the fields has to say.
struct Field {
    action: HotkeyAction,
    /// Why the last key wasn't taken.
    note: Option<String>,
    /// A new key has been set since the field came up.
    new_key: bool,
    /// The hint about games was drawn last.
    hint: bool,
}

impl Keys {
    fn field(&mut self, action: HotkeyAction) -> &mut Field {
        let at = self.fields.iter().position(|field| field.action == action);
        let at = at.unwrap_or_else(|| {
            self.fields.push(Field {
                action,
                note: None,
                new_key: false,
                hint: false,
            });
            self.fields.len() - 1
        });
        &mut self.fields[at]
    }
}

impl<B: Backend> App<B> {
    /// For when the fields go away: a capture ends, and they have nothing more to say.
    pub(super) fn leave_keys(&mut self) {
        self.end_capture();
        self.keys = Keys::default();
    }

    /// A capture paused the hotkeys, so they are registered again however it ends.
    pub(super) fn end_capture(&mut self) {
        if self.capture.take().is_some() {
            self.keys.catching = None;
            self.registered = None;
            self.captured_at = Some(Instant::now());
        }
    }

    /// A capture ends when the user turns to something else: a press of a mouse button
    /// anywhere but on the field.
    pub(super) fn leave_capture_by_mouse(&mut self, ctx: &egui::Context) {
        let Some(field) = self.keys.field else {
            return;
        };
        let elsewhere = ctx.input(|input| {
            input.events.iter().any(|event| {
                matches!(event, Event::PointerButton { pos, pressed: true, .. }
                    if !field.contains(*pos))
            })
        });
        if elsewhere {
            self.end_capture();
        }
    }

    /// And when the window loses the focus. This is asked at every `tick`, so that it also
    /// counts while the window is minimized and nothing draws it.
    pub(super) fn leave_capture_without_focus(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.raw.focused) {
            self.end_capture();
        }
    }

    pub(super) fn take_capture(&mut self) {
        let Some(answer) = &self.capture else {
            return;
        };
        let captured = match answer.try_recv() {
            Ok(captured) => captured,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Captured::Cancelled,
        };
        let action = self.keys.catching;
        self.end_capture();
        let Some(action) = action else {
            return;
        };
        let note = match captured {
            Captured::Key(key) => self.try_hotkey(action, key),
            Captured::NotAllowed => Some(NOT_ALLOWED.to_string()),
            Captured::Cancelled => None,
        };
        self.keys.field(action).note = note;
    }

    /// Where this hotkey is kept. `None` for a pad that is gone.
    fn hotkey_of(&mut self, action: HotkeyAction) -> Option<&mut Option<String>> {
        match action {
            HotkeyAction::Pad(id) => Some(&mut self.library.pad_mut(id)?.hotkey),
            HotkeyAction::StopAll => Some(&mut self.library.settings.stop_hotkey),
            HotkeyAction::MuteMic => Some(&mut self.library.settings.mute_hotkey),
        }
    }

    /// Gives it this hotkey, or says why it keeps what it has. The caller has seen to it that
    /// all hotkeys are registered again after this.
    fn try_hotkey(&mut self, action: HotkeyAction, key: String) -> Option<String> {
        let old = self.hotkey_of(action)?.clone();
        if old.as_ref() == Some(&key) {
            return None;
        }
        let label = hotkeys::label(&key);
        if let Some(owner) = hotkey_owner(&self.library, &key) {
            return Some(format!("{label} already belongs to {owner}."));
        }
        *self.hotkey_of(action)? = Some(key);
        let problems = self.backend.set_hotkeys(self.wanted_hotkeys());
        let problem = problems.into_iter().find(|(other, _)| *other == action);
        let Some((_, problem)) = problem else {
            self.keys.field(action).new_key = true;
            return None;
        };
        let note = match (problem, &old) {
            (HotkeyProblem::NotAllowed, _) => NOT_ALLOWED.to_string(),
            (HotkeyProblem::TakenByAnotherProgram, Some(old)) => format!(
                "Another program is using {label}. The hotkey is still {}.",
                hotkeys::label(old)
            ),
            (HotkeyProblem::TakenByAnotherProgram, None) => {
                let who = match action {
                    HotkeyAction::Pad(_) => "This sound",
                    HotkeyAction::StopAll => "Stop all",
                    HotkeyAction::MuteMic => "Mute mic",
                };
                format!("Another program is using {label}. {who} has no hotkey yet.")
            }
        };
        *self.hotkey_of(action)? = old;
        Some(note)
    }

    /// While a key is being caught, and until it is let go, the window leaves the keyboard alone.
    /// Otherwise Escape would close the settings too, and Enter would ask for a key again.
    pub(super) fn ignore_caught_keys(&mut self, ctx: &egui::Context) {
        if self.capture.is_none() {
            let Some(since) = self.captured_at else {
                return;
            };
            let held = ctx.input(|i| !i.keys_down.is_empty() || i.modifiers.any());
            if !held && since.elapsed() >= KEY_ARRIVES_BY {
                self.captured_at = None;
                return;
            }
        }
        ctx.input_mut(|input| {
            input.events.retain(|event| {
                !matches!(
                    event,
                    Event::Key { .. }
                        | Event::Text(_)
                        | Event::Paste(_)
                        | Event::Copy
                        | Event::Cut
                        | Event::Ime(_)
                )
            });
        });
    }

    /// The field that shows a hotkey and catches a new one, in `rect`, with its Clear button
    /// left of it. What it has to say comes below.
    pub(super) fn hotkey_field(&mut self, ui: &mut egui::Ui, action: HotkeyAction, rect: Rect) {
        let (name, clear_name) = match action {
            HotkeyAction::Pad(_) => ("Hotkey", "Clear"),
            HotkeyAction::StopAll => ("Stop all hotkey", "Clear Stop all hotkey"),
            HotkeyAction::MuteMic => ("Mute mic hotkey", "Clear Mute mic hotkey"),
        };
        let hotkey = self.hotkey_of(action).and_then(|key| key.clone());
        let catching = self.keys.catching == Some(action);
        let text = match &hotkey {
            _ if catching => "Press a key".to_string(),
            Some(key) => hotkeys::label(key),
            None => "None".to_string(),
        };
        let response = ui.interact(rect, Id::unique(("hotkey", name)), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
        ui.ctx()
            .accesskit_node_builder(response.id, |node| node.set_value(text.clone()));
        let edge = if catching {
            theme::INK
        } else if response.hovered() {
            theme::EDGE_HOVER
        } else {
            theme::EDGE
        };
        theme::card(ui, rect, theme::WELL, edge, theme::RADIUS);
        theme::focus_ring(ui, &response, rect, theme::RADIUS);
        if catching {
            self.keys.field = Some(response.interact_rect);
        }
        ui.painter().text(
            rect.left_center() + Vec2::new(8.0, 0.0),
            Align2::LEFT_CENTER,
            text,
            theme::regular(14.0),
            theme::INK,
        );
        // One at a time: a press on another field has ended the last capture by now.
        if response.clicked() && self.capture.is_none() {
            self.keys.field(action).note = None;
            self.keys.catching = Some(action);
            self.keys.field = Some(response.interact_rect);
            self.capture = Some(self.backend.capture_hotkey());
        }
        if hotkey.is_some() {
            // Between what the line is and the field.
            let clear = Rect::from_min_size(
                egui::pos2(rect.left() - 42.0, rect.top() + 3.0),
                Vec2::new(36.0, rect.height() - 6.0),
            );
            let font = theme::regular(13.0);
            if named_button(ui, clear, "Clear", clear_name, font).clicked() {
                self.end_capture();
                self.keys.field(action).note = None;
                if let Some(key) = self.hotkey_of(action) {
                    *key = None;
                }
            }
        }
        if let Some(note) = self.keys.field(action).note.clone() {
            let text = RichText::new(note)
                .font(theme::regular(13.0))
                .color(theme::WARM);
            ui.add(egui::Label::new(text).wrap());
        }
        let catching = self.keys.catching == Some(action);
        // A press ends a capture. What is below the hint must not move away from under the
        // mouse before the button is up again, or the click would be lost.
        let held = ui.input(|input| input.pointer.any_down() || input.pointer.any_released());
        let state = self.keys.field(action);
        state.hint = catching || state.new_key || state.hint && held;
        if state.hint {
            hint(ui, NOT_IN_GAME);
        }
    }
}

/// One line of the pad settings: what it is on the left, and room for the control on the right
/// of `width`.
pub(super) fn row(ui: &mut egui::Ui, width: f32, caption: &str, control: Vec2) -> Rect {
    let (line, _) = ui.allocate_exact_size(Vec2::new(width, control.y), Sense::hover());
    ui.painter().text(
        line.left_center(),
        Align2::LEFT_CENTER,
        caption,
        theme::regular(14.0),
        theme::INK2,
    );
    Rect::from_min_max(egui::pos2(line.right() - control.x, line.top()), line.max)
}

/// One line of a page: what it is, and beside that the room for the control.
pub(super) fn page_row(ui: &mut egui::Ui, caption: &str, height: f32) -> Rect {
    let width = ui.available_width().min(CAPTION + CONTROL);
    let control = Vec2::new(width - CAPTION, height);
    row(ui, width, caption, control)
}

/// The column of a page, which scrolls if it doesn't fit. `id` keeps each page's place apart.
pub(super) fn page_column(
    ui: &mut egui::Ui,
    id: impl egui::AsIdSalt,
    add: impl FnOnce(&mut egui::Ui),
) {
    ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink(false)
        .show(ui, |ui| {
            let margin = egui::Margin {
                left: 24,
                right: 12,
                top: 16,
                bottom: 16,
            };
            egui::Frame::NONE.inner_margin(margin).show(ui, |ui| {
                ui.set_max_width(ui.available_width().min(COLUMN));
                ui.spacing_mut().item_spacing = Vec2::new(8.0, BETWEEN);
                add(ui);
            });
        });
}

/// The space between two groups, on top of what is between any two things.
pub(super) fn next_group(ui: &mut egui::Ui) {
    ui.add_space(BETWEEN_GROUPS - BETWEEN);
}

pub(super) fn heading(ui: &mut egui::Ui, text: &str) {
    let text = RichText::new(text)
        .font(theme::medium(ui, 18.0))
        .color(theme::INK);
    ui.add(egui::Label::new(text).wrap());
}

/// A heading with the dot of the bottom line: green when it's done, amber when something is left.
pub(super) fn state_heading(ui: &mut egui::Ui, done: bool, text: &str) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(9.0, 22.0), Sense::hover());
        let color = if done { theme::LIVE } else { theme::WARM };
        ui.painter().circle_filled(rect.center(), 4.5, color);
        heading(ui, text);
    });
}

/// Text that is part of what there is to do, or to know.
pub(super) fn text(ui: &mut egui::Ui, text: &str) {
    colored(ui, text, theme::INK);
}

pub(super) fn colored(ui: &mut egui::Ui, text: &str, color: egui::Color32) {
    let text = RichText::new(text).font(theme::regular(15.0)).color(color);
    ui.add(egui::Label::new(text).wrap());
}

/// One step of a numbered list. Its number stands in the middle of the step's first line, which
/// is `line` high.
pub(super) fn numbered(
    ui: &mut egui::Ui,
    number: usize,
    line: f32,
    add: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal_top(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(14.0, line), Sense::hover());
        ui.painter().text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            format!("{number}."),
            theme::regular(15.0),
            theme::INK2,
        );
        ui.vertical(add);
    });
}

/// One of the window's buttons, as wide as its text.
pub(super) fn page_button(ui: &mut egui::Ui, label: &str) -> Response {
    let width = button_width(ui, label);
    theme::button(ui, label, None, width)
}

pub(super) fn button_width(ui: &egui::Ui, label: &str) -> f32 {
    theme::width_of(ui, label, theme::regular(15.0)) + 26.0
}

/// Small grey text that explains something.
pub(super) fn hint(ui: &mut egui::Ui, text: &str) {
    let text = RichText::new(text)
        .font(theme::regular(13.0))
        .color(theme::INK2);
    ui.add(egui::Label::new(text).wrap());
}

/// A button that is lower than the others, or as narrow as it is told.
pub(super) fn small_button(ui: &mut egui::Ui, rect: Rect, label: &str, font: FontId) -> Response {
    named_button(ui, rect, label, label, font)
}

/// The same, for one of several that look alike, which a screen reader has to tell apart.
pub(super) fn named_button(
    ui: &mut egui::Ui,
    rect: Rect,
    label: &str,
    name: &str,
    font: FontId,
) -> Response {
    let response = ui.interact(rect, Id::unique(("small button", name)), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    let edge = if response.hovered() {
        theme::EDGE_HOVER
    } else {
        theme::EDGE
    };
    theme::card(ui, rect, theme::PAD, edge, theme::RADIUS);
    theme::focus_ring(ui, &response, rect, theme::RADIUS);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font,
        theme::INK,
    );
    response
}

/// What the arrow keys do to the control that has the keyboard: the steps to the right.
pub(super) fn arrows(ui: &egui::Ui, response: &Response) -> i32 {
    if !response.has_focus() {
        return 0;
    }
    // Left and right move the control instead of the keyboard's place.
    let filter = EventFilter {
        horizontal_arrows: true,
        ..EventFilter::default()
    };
    ui.memory_mut(|memory| memory.set_focus_lock_filter(response.id, filter));
    ui.input(|input| {
        let steps = input.events.iter().map(|event| match event {
            Event::Key {
                key: Key::ArrowRight,
                pressed: true,
                ..
            } => 1,
            Event::Key {
                key: Key::ArrowLeft,
                pressed: true,
                ..
            } => -1,
            _ => 0,
        });
        steps.sum()
    })
}

/// A slider that lies, from the one end of `range` to the other.
pub(super) fn slider(
    ui: &mut egui::Ui,
    rect: Rect,
    label: &str,
    percent: &mut u8,
    range: RangeInclusive<u8>,
) {
    const KNOB: f32 = 7.5;
    let response = ui.interact(rect, Id::unique(("slider", label)), Sense::click_and_drag());
    let (low, high) = (f32::from(*range.start()), f32::from(*range.end()));
    let travel = rect.width() - 2.0 * KNOB;
    if response.is_pointer_button_down_on()
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let part = ((pointer.x - rect.left() - KNOB) / travel).clamp(0.0, 1.0);
        *percent = (low + part * (high - low)).round() as u8;
    }
    let steps = arrows(ui, &response);
    if steps != 0 {
        let stepped = (i32::from(*percent) + steps).clamp(low as i32, high as i32);
        *percent = stepped as u8;
    }
    response.widget_info(|| WidgetInfo::slider(true, f64::from(*percent), label));

    let part = ((f32::from(*percent) - low) / (high - low)).clamp(0.0, 1.0);
    let knob = egui::pos2(rect.left() + KNOB + part * travel, rect.center().y);
    let track = Rect::from_center_size(rect.center(), Vec2::new(rect.width(), 7.0));
    ui.painter()
        .rect_filled(track, CornerRadius::same(4), theme::EDGE_HOVER);
    let filled = Rect::from_min_max(track.min, egui::pos2(knob.x, track.bottom()));
    ui.painter()
        .rect_filled(filled, CornerRadius::same(4), theme::THUMB);
    ui.painter().circle_filled(knob, KNOB, theme::THUMB);
    let around = Rect::from_center_size(knob, Vec2::splat(2.0 * KNOB));
    theme::focus_ring(ui, &response, around, 8);
}

/// A box that opens a list. Returns whether something else was chosen. What is chosen but not in
/// the list is a device that has gone.
pub(super) fn choose<T: Clone + PartialEq>(
    ui: &mut egui::Ui,
    rect: Rect,
    label: &str,
    chosen: &mut T,
    choices: &[(T, &str)],
) -> bool {
    let before = chosen.clone();
    let text = choices.iter().find(|(value, _)| *value == before);
    let text = text.map_or("Not connected", |(_, text)| *text);
    let builder = UiBuilder::new().max_rect(rect);
    ui.scope_builder(builder, |ui| {
        ui.spacing_mut().interact_size.y = rect.height();
        ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);
        ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
        let widgets = &mut ui.visuals_mut().widgets;
        for widget in [
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
            &mut widgets.open,
        ] {
            widget.weak_bg_fill = theme::WELL;
            widget.expansion = 0.0;
        }
        let response = egui::ComboBox::from_id_salt(label)
            .width(rect.width())
            .truncate()
            .selected_text(RichText::new(text).font(theme::regular(14.0)))
            .show_ui(ui, |ui| {
                for (value, text) in choices {
                    ui.selectable_value(chosen, value.clone(), *text);
                }
            })
            .response;
        if response.gained_focus() {
            response.scroll_to_me(None);
        }
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_label(label);
            node.set_value(text);
        });
    });
    *chosen != before
}

pub(super) fn checkbox(ui: &mut egui::Ui, rect: Rect, label: &str, on: &mut bool) {
    tick_box(ui, Id::unique(("checkbox", label)), rect, rect, label, on);
}

/// A tick box with its name beside it, where a click counts too.
pub(super) fn checkbox_with_text(ui: &mut egui::Ui, label: &str, on: &mut bool) {
    const BOX: f32 = 20.0;
    const GAP: f32 = 8.0;
    let font = theme::regular(15.0);
    let width = BOX + GAP + theme::width_of(ui, label, font.clone());
    let (row, _) = ui.allocate_exact_size(Vec2::new(width, BOX), Sense::hover());
    let square = Rect::from_min_size(row.min, Vec2::splat(BOX));
    // A question can have the same box as the page under it, so each needs its own.
    let id = ui.scope_id().with(("checkbox", label));
    tick_box(ui, id, row, square, label, on);
    let start = egui::pos2(square.right() + GAP, row.center().y);
    ui.painter()
        .text(start, Align2::LEFT_CENTER, label, font, theme::INK);
}

/// A click anywhere in `hit` ticks the box, which is drawn in `rect`.
fn tick_box(ui: &mut egui::Ui, id: Id, hit: Rect, rect: Rect, label: &str, on: &mut bool) {
    let response = ui.interact(hit, id, Sense::click());
    if response.clicked() {
        *on = !*on;
    }
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, *on, label));
    let fill = if *on { theme::THUMB } else { theme::WELL };
    let edge = if response.hovered() {
        theme::EDGE_HOVER
    } else {
        theme::EDGE
    };
    theme::card(ui, rect, fill, edge, 4);
    theme::focus_ring(ui, &response, rect, 4);
    if *on {
        let centre = rect.center();
        let tick = [
            centre + Vec2::new(-5.0, -0.5),
            centre + Vec2::new(-1.5, 3.0),
            centre + Vec2::new(5.0, -3.5),
        ];
        ui.painter().add(egui::Shape::line(
            tick.to_vec(),
            Stroke::new(2.0, theme::LIT),
        ));
    }
}
