//! The bottom line: the status or a notice, a button for what can be done about it, and a warning
//! beside them.

use super::controls::small_button;
use super::setup::Step;
use super::{App, Page, theme};
use crate::backend::{Backend, Open};
use crate::status::{Dot, LinkTo, status_line};
use eframe::egui::{self, Align, Layout, Rect, RichText, UiBuilder, Vec2};
use std::time::Instant;

const UNDO: &str = "Undo";
const SET_UP: &str = "Set up";
const SETTINGS: &str = "Settings";
const SOUND_SETTINGS: &str = "Sound settings";

/// How high a button in the line is, and what it has beside its text.
const BUTTON: f32 = 26.0;
const BESIDE_TEXT: f32 = 24.0;

impl<B: Backend> App<B> {
    /// The button for where the line can take the user, unless they are there already.
    fn link_button(&self, link: Option<LinkTo>) -> Option<&'static str> {
        let on_settings = matches!(self.page, Some(Page::Settings));
        let in_setup = matches!(self.page, Some(Page::Setup(_)));
        match link? {
            LinkTo::Setup => (!in_setup).then_some(SET_UP),
            LinkTo::Settings => (!on_settings).then_some(SETTINGS),
            LinkTo::SoundSettings => Some(SOUND_SETTINGS),
        }
    }

    pub(super) fn status_bar(&mut self, ui: &mut egui::Ui) {
        let facts = self.backend.facts();
        let status = status_line(&facts);
        let adding = match self.importing {
            0 => None,
            1 => Some("Adding 1 sound.".to_string()),
            count => Some(format!("Adding {count} sounds.")),
        };
        // The notice of a deleted pad goes before all others, which wait for it.
        let deleted = self.deleted.as_ref();
        let deleted = deleted.map(|(name, _)| format!("Deleted {name}."));
        let undo = deleted.is_some();
        let notice = if undo {
            self.notices.hold();
            deleted
        } else {
            self.notices.current(Instant::now()).map(String::from)
        };
        let (text, warning, link) = match notice.or(adding) {
            Some(notice) => (notice, None, None),
            None => (status.text, status.warning, status.link),
        };
        let button = match undo {
            true => Some(UNDO),
            false => self.link_button(link),
        };
        let dot = match status.dot {
            Dot::Green => theme::LIVE,
            Dot::Amber => theme::WARM,
            Dot::Red => theme::STOP,
            Dot::Grey => theme::INK2,
        };

        let small = theme::regular(13.0);
        let width = |label: &str| theme::width_of(ui, label, small.clone()) + BESIDE_TEXT;
        let button = button.map(|label| (label, width(label)));
        let buttons = button.map_or(0.0, |(_, width)| width + 12.0);

        // Both texts may need more than one line in a narrow window.
        let font = theme::regular(14.0);
        let room = ui.available_width() - 28.0 - 18.0 - buttons;
        let lay_out = |text: &str, width: f32| {
            let text = text.to_string();
            ui.painter()
                .layout(text, font.clone(), theme::INK2, width)
                .size()
        };
        // The warning gets what the line leaves over, and at least 45% of the room.
        let widest = (room - lay_out(&text, f32::INFINITY).x - 16.0).max(room * 0.45);
        let beside = warning
            .as_deref()
            .map_or(egui::Vec2::ZERO, |warning| lay_out(warning, widest));
        let left = if warning.is_some() {
            room - beside.x - 16.0
        } else {
            room
        };
        let height = (lay_out(&text, left).y.max(beside.y) + 16.0).max(38.0) + 1.0;

        let frame = egui::Frame::NONE.fill(theme::CASE);
        let after_text = lay_out(&text, left).x;
        let mut clicked = None;
        egui::Panel::bottom("status")
            .exact_size(height)
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                let all = ui.max_rect();
                ui.painter()
                    .hline(all.x_range(), all.top() + 0.5, (1.0, theme::LINE));
                let inside = all.shrink2(egui::vec2(14.0, 0.0));
                let centre = egui::pos2(inside.left() + 4.5, inside.center().y);
                ui.painter().circle_filled(centre, 4.5, dot);
                let label = |text: String, color| {
                    egui::Label::new(RichText::new(text).font(font.clone()).color(color)).wrap()
                };

                let mut text_rect = inside;
                text_rect.min.x += 18.0;
                text_rect.max.x = text_rect.min.x + left;
                let layout = Layout::left_to_right(Align::Center);
                ui.scope_builder(UiBuilder::new().max_rect(text_rect).layout(layout), |ui| {
                    ui.add(label(text, theme::INK2));
                });
                if let Some((label, width)) = button {
                    let left = text_rect.left() + after_text + 12.0;
                    let corner = egui::pos2(left, inside.center().y - BUTTON / 2.0);
                    let rect = Rect::from_min_size(corner, Vec2::new(width, BUTTON));
                    if small_button(ui, rect, label, small.clone()).clicked() {
                        clicked = Some(label);
                    }
                }
                if let Some(warning) = warning {
                    let mut warning_rect = inside;
                    warning_rect.min.x = warning_rect.max.x - widest;
                    let layout = Layout::right_to_left(Align::Center);
                    let builder = UiBuilder::new().max_rect(warning_rect).layout(layout);
                    ui.scope_builder(builder, |ui| ui.add(label(warning, theme::INK)));
                }
            });
        match clicked {
            Some(UNDO) => self.undo_delete(),
            // To the step that the line is about.
            Some(SET_UP) if facts.cable => self.open_setup(Some(Step::Apps)),
            Some(SET_UP) => self.open_setup(Some(Step::Cable)),
            Some(SETTINGS) => self.open_settings_page(),
            Some(SOUND_SETTINGS) => self.open_outside(Open::SoundSettings),
            _ => {}
        }
    }
}
