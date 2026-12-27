//! The board's pads: the grid, what a pad looks like, and dragging them into another order.

use super::theme::{self, Key};
use super::{App, NO_DRAGGING};
use crate::audio::{ClipError, Playing, RATE};
use crate::backend::Backend;
use crate::hotkeys::HotkeyAction;
use crate::library::Pad;
use eframe::egui::{
    self, Align2, Color32, Id, PointerButton, Rect, Role, ScrollArea, Sense, Stroke, Vec2,
    WidgetInfo, text::LayoutJob,
};

/// The narrowest a pad gets.
const NARROWEST: f32 = 142.0;
const HEIGHT: f32 = 130.0;
const GAP: f32 = 8.0;
const RADIUS: u8 = 6;
const BARS: usize = 28;
const WAVE_HEIGHT: f32 = 48.0;

/// Where a dragged pad would land.
struct Landing {
    index: usize,
    /// The line that shows it.
    line: [egui::Pos2; 2],
}

impl<B: Backend> App<B> {
    pub(super) fn board_panel(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::NONE.fill(theme::CASE);
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                egui::Frame::NONE
                    .inner_margin(12)
                    .show(ui, |ui| self.grid(ui));
            });
        });
    }

    fn grid(&mut self, ui: &mut egui::Ui) {
        let board_area = ui.clip_rect();
        let search = self.search.trim();
        let searching = !search.is_empty();
        let found = searching.then(|| self.library.search(search));
        let pads: Vec<&Pad> = match &found {
            Some(ids) => ids.iter().filter_map(|id| self.library.pad(*id)).collect(),
            None => {
                let boards = &self.library.boards;
                let board = boards.iter().find(|board| board.id == self.open);
                let board = board.or_else(|| boards.first());
                board.map(|b| b.pads.iter().collect()).unwrap_or_default()
            }
        };
        if pads.is_empty() {
            let text = if searching {
                "No sound with that name."
            } else if self.backend.running_as_admin() {
                NO_DRAGGING
            } else {
                "Drag sound files here, or press Add sounds."
            };
            let around = egui::Margin {
                left: 4,
                right: 4,
                top: 24,
                bottom: 24,
            };
            let text = egui::RichText::new(text).color(theme::INK2);
            egui::Frame::NONE
                .inner_margin(around)
                .show(ui, |ui| ui.add(egui::Label::new(text).wrap()));
            return;
        }

        let width = ui.available_width();
        let columns = (((width + GAP) / (NARROWEST + GAP)).floor() as usize).max(1);
        let pad_width = (width - GAP * (columns - 1) as f32) / columns as f32;
        let rows = pads.len().div_ceil(columns);
        let height = rows as f32 * (HEIGHT + GAP) - GAP;
        let (area, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
        let cell = |index: usize| {
            let column = (index % columns) as f32;
            let row = (index / columns) as f32;
            let corner = Vec2::new(column * (pad_width + GAP), row * (HEIGHT + GAP));
            Rect::from_min_size(area.min + corner, Vec2::new(pad_width, HEIGHT))
        };

        let playing = self.backend.playing();
        let edited = self.editor.as_ref().map(|editor| editor.pad);
        let mut pressed = None;
        let mut asked_for = None;
        let mut dropped = None;
        for (index, pad) in pads.iter().enumerate() {
            let rect = cell(index);
            let id = Id::unique(("pad", pad.id));
            let response = ui.interact(rect, id, Sense::click_and_drag());
            let playing = playing.iter().find(|p| p.pad == pad.id);
            let broken = self.broken.get(&pad.id);
            let selected = edited == Some(pad.id);
            let under_mouse = self.dragged.is_none() && ui.rect_contains_pointer(rect);
            let look = Look {
                playing,
                broken,
                key: self.shown_key(HotkeyAction::Pad(pad.id), pad.hotkey.as_ref()),
                under_mouse,
                selected,
            };
            draw(ui, rect, pad, &look, &response);
            let pencil = pencil(ui, rect, pad, &look);
            if pencil.clicked() || pencil.secondary_clicked() || response.secondary_clicked() {
                asked_for = Some(pad.id);
            }
            if response.clicked() {
                pressed = Some(pad.id);
            }
            if !searching && response.drag_started_by(PointerButton::Primary) {
                self.dragged = Some(pad.id);
            }
            if response.drag_stopped() && self.dragged == Some(pad.id) {
                dropped = Some(pad.id);
            }
            if response.gained_focus() {
                response.scroll_to_me(None);
            }
        }

        let landing = self
            .dragged
            .filter(|_| !searching)
            .and_then(|_| ui.input(|input| input.pointer.latest_pos()))
            .filter(|pointer| board_area.contains(*pointer))
            .map(|pointer| {
                let from_corner = pointer - area.min + Vec2::splat(GAP / 2.0);
                let row = (from_corner.y / (HEIGHT + GAP)).floor().max(0.0) as usize;
                let column = (from_corner.x / (pad_width + GAP)).floor().max(0.0) as usize;
                let at = row.min(rows - 1) * columns + column.min(columns - 1);
                // Past the last pad it goes to the end.
                let at = at.min(pads.len() - 1);
                let under = cell(at);
                let after = pointer.x > under.center().x || row >= rows;
                let x = if after {
                    under.right() + GAP / 2.0
                } else {
                    under.left() - GAP / 2.0
                };
                Landing {
                    index: at + usize::from(after),
                    line: [egui::pos2(x, under.top()), egui::pos2(x, under.bottom())],
                }
            });
        if let Some(landing) = &landing
            && dropped.is_none()
        {
            ui.painter().line_segment(landing.line, (3.0, theme::INK));
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        }

        let from = dropped.and_then(|id| pads.iter().position(|pad| pad.id == id));
        if let (Some(id), Some(from), Some(landing)) = (dropped, from, &landing) {
            // Taking it out moves the later ones up by one.
            let to = landing.index - usize::from(from < landing.index);
            self.library.move_pad(id, self.open, to);
        }
        if dropped.is_some() || !ui.input(|input| input.pointer.any_down()) {
            self.dragged = None;
        }
        if let Some(id) = pressed {
            self.press(id);
        }
        if let Some(id) = asked_for {
            self.edit(id);
        }
    }
}

/// How a pad looks at the moment.
struct Look<'a> {
    playing: Option<&'a Playing>,
    broken: Option<&'a ClipError>,
    key: Key,
    under_mouse: bool,
    /// Its settings are open.
    selected: bool,
}

/// The button that opens the pad's settings. It shows on the pad under the mouse.
fn pencil(ui: &egui::Ui, pad_rect: Rect, pad: &Pad, look: &Look) -> egui::Response {
    let corner = egui::pos2(pad_rect.right() - 31.0, pad_rect.top() + 6.0);
    let rect = Rect::from_min_size(corner, Vec2::splat(26.0));
    let response = ui.interact(rect, Id::unique(("pencil", pad.id)), Sense::click());
    let name = format!("Edit {}", pad.name);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &name));
    if !(look.under_mouse || look.selected || response.has_focus()) {
        return response;
    }
    let color = if look.playing.is_some() {
        theme::LIT
    } else if response.hovered() {
        theme::INK
    } else {
        theme::INK2
    };
    // A pencil, drawn in 14 by 14.
    let origin = rect.center() - Vec2::splat(7.0);
    let points = [
        (2.0, 12.0),
        (2.6, 9.2),
        (9.8, 2.0),
        (12.0, 4.2),
        (4.8, 11.4),
    ];
    let points = points.map(|(x, y)| origin + Vec2::new(x, y));
    let line = egui::Shape::closed_line(points.to_vec(), Stroke::new(1.5, color));
    ui.painter().add(line);
    theme::focus_ring(ui, &response, rect, 4);
    response
}

/// The time that is left while it plays, and otherwise how long it is.
fn time(pad: &Pad, playing: Option<&Playing>, broken: Option<&ClipError>) -> String {
    match broken {
        Some(ClipError::Missing) => "File missing".into(),
        Some(ClipError::Damaged) => "Can't be read".into(),
        None => {
            let length = pad.end.saturating_sub(pad.start) as f32 / RATE as f32;
            let seconds = playing.map_or(length, |playing| playing.seconds_left);
            format!("{seconds:.1} s")
        }
    }
}

fn draw(ui: &egui::Ui, rect: Rect, pad: &Pad, look: &Look, response: &egui::Response) {
    let playing = look.playing;
    let time = time(pad, playing, look.broken);
    let name = look.key.full_name(&pad.name);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &name));
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_value(time.clone()));
    if !ui.is_rect_visible(rect) {
        return;
    }

    let down = response.is_pointer_button_down_on() && !response.dragged();
    let rect = rect.translate(Vec2::new(0.0, if down { 1.0 } else { 0.0 }));
    let color = theme::pad_color(pad.color);
    let (fill, edge) = match playing {
        Some(_) => (color, color),
        None if look.under_mouse => (theme::PAD, theme::EDGE_HOVER),
        None => (theme::PAD, theme::EDGE),
    };
    let edge = if look.selected { theme::INK } else { edge };
    theme::card(ui, rect, fill, edge, RADIUS);
    theme::focus_ring(ui, response, rect, RADIUS);
    let ink = if playing.is_some() {
        theme::LIT
    } else {
        theme::INK
    };
    let small_ink = if playing.is_some() {
        theme::LIT
    } else {
        theme::INK2
    };
    let inside = rect.shrink2(Vec2::new(11.0, 0.0));
    let painter = ui.painter();

    // The name, in one line, cut off with an ellipsis. The room on the right is for the
    // button that opens the pad's settings.
    let font = theme::medium(ui, 17.0);
    let mut name = LayoutJob::simple_singleline(pad.name.clone(), font, ink);
    name.wrap.max_width = inside.width() - 20.0;
    name.wrap.max_rows = 1;
    name.wrap.break_anywhere = true;
    let name = painter.layout_job(name);
    let corner = egui::pos2(inside.left(), rect.top() + 19.0 - name.size().y / 2.0);
    painter.galley(corner, name, ink);

    // 28 bars, each 2.6 of 4 wide.
    let step = inside.width() / BARS as f32;
    let middle = rect.top() + 68.0;
    for (number, bar) in pad.wave.iter().take(BARS).enumerate() {
        let height = (f32::from(*bar) / 255.0).max(0.07) * WAVE_HEIGHT;
        let left = inside.left() + (number as f32 + 0.175) * step;
        let shape = Rect::from_min_size(
            egui::pos2(left, middle - height / 2.0),
            Vec2::new(0.65 * step, height),
        );
        let bar_color = match playing {
            // What is still to come is faint.
            Some(playing) if number as f32 / BARS as f32 > playing.position => {
                Color32::from_rgba_unmultiplied(0x15, 0x12, 0x0E, 77)
            }
            Some(_) => theme::LIT,
            None => color,
        };
        painter.rect_filled(shape, 0.0, bar_color);
    }

    let line = rect.bottom() - 18.0;
    let font = theme::regular(13.0);
    painter.text(
        egui::pos2(inside.left(), line),
        Align2::LEFT_CENTER,
        &look.key.label,
        font.clone(),
        look.key.ink(small_ink),
    );
    painter.text(
        egui::pos2(inside.right(), line),
        Align2::RIGHT_CENTER,
        time,
        font,
        small_ink,
    );
}
