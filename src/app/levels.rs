//! The panel on the right: the Speaker, Mic and Soundboard sliders with their meters, Mute mic
//! and Stop all.

use super::{App, theme};
use crate::backend::{Backend, Slider};
use crate::hotkeys::HotkeyAction;
use eframe::egui::{
    self, Align2, CornerRadius, Event, EventFilter, Key, Rect, RichText, Sense, UiBuilder, Vec2,
    WidgetInfo,
};

const WIDTH: f32 = 236.0;
const TEXT: f32 = 19.0;
const METER: f32 = 13.0;
const TRACK: f32 = 30.0;
/// Between two of the three columns.
const GAP: f32 = 8.0;
const THUMB: Vec2 = Vec2::new(28.0, 14.0);
/// A meter's segment and the gap below it.
const SEGMENT: f32 = 6.0;
/// The meter goes from this many dB below full to full.
const RANGE_DB: f32 = 48.0;

impl<B: Backend> App<B> {
    pub(super) fn side_panel(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::NONE.fill(theme::PANEL);
        egui::Panel::right("side")
            .exact_size(WIDTH)
            .resizable(false)
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                let all = ui.max_rect();
                ui.painter()
                    .vline(all.left() + 0.5, all.y_range(), (1.0, theme::LINE));
                let inside = all.shrink(12.0);
                // Shorter in a low window: whole segments, with room for all else.
                let others = 2.0 * (TEXT + 10.0) + 6.0 + theme::BUTTON + 8.0 + theme::BUTTON;
                let segments = ((inside.height() - others) / SEGMENT).floor();
                let fader = (segments * SEGMENT).clamp(10.0 * SEGMENT, 39.0 * SEGMENT);

                // Asked once, because asking starts the peaks anew.
                let levels = self.backend.levels();
                self.listen_to_mic(ui.ctx(), &levels);
                let columns = [
                    ("Speaker", Slider::Speaker, "Speaker volume", levels.speaker),
                    ("Mic", Slider::Mic, "Mic volume for friends", levels.mic),
                    (
                        "Soundboard",
                        Slider::Soundboard,
                        "Soundboard volume",
                        levels.soundboard,
                    ),
                ];
                let width = (inside.width() - 2.0 * GAP) / 3.0;
                let mut top = inside.top();
                for (number, (name, which, label, peak)) in columns.into_iter().enumerate() {
                    let left = inside.left() + number as f32 * (width + GAP);
                    let column = Rect::from_min_size(
                        egui::pos2(left, top),
                        Vec2::new(width, TEXT + 10.0 + fader + 10.0 + TEXT),
                    );
                    self.column(ui, column, number, name, which, label, peak);
                }
                top += TEXT + 10.0 + fader + 10.0 + TEXT + 6.0;

                let button = Vec2::new(inside.width(), theme::BUTTON);
                let mute = Rect::from_min_size(egui::pos2(inside.left(), top), button);
                ui.scope_builder(UiBuilder::new().max_rect(mute), |ui| {
                    let key = self.library.settings.mute_hotkey.as_ref();
                    let key = self.shown_key(HotkeyAction::MuteMic, key);
                    let muted = self.backend.muted();
                    let width = mute.width();
                    if theme::toggle(ui, "Mute mic", Some(&key), width, muted).clicked() {
                        self.backend.set_muted(!muted);
                    }
                });
                top += theme::BUTTON + 8.0;

                let stop = Rect::from_min_size(egui::pos2(inside.left(), top), button);
                ui.scope_builder(UiBuilder::new().max_rect(stop), |ui| {
                    let key = self.library.settings.stop_hotkey.as_ref();
                    let key = self.shown_key(HotkeyAction::StopAll, key);
                    let width = stop.width();
                    if theme::button(ui, "Stop all", Some(&key), width).clicked() {
                        self.backend.stop_all();
                    }
                });
            });
    }

    /// One of the three: its name, the meter with the slider right of it, and the percent.
    #[allow(clippy::too_many_arguments)]
    fn column(
        &mut self,
        ui: &mut egui::Ui,
        column: Rect,
        number: usize,
        name: &str,
        which: Slider,
        label: &str,
        peak: f32,
    ) {
        ui.painter().text(
            egui::pos2(column.center().x, column.top() + TEXT / 2.0),
            Align2::CENTER_CENTER,
            name,
            theme::medium(ui, 14.0),
            theme::INK,
        );
        let top = column.top() + TEXT + 10.0;
        let fader = column.height() - 2.0 * (TEXT + 10.0);
        let left = column.center().x - (METER + 4.0 + TRACK) / 2.0;
        let meter = Rect::from_min_size(egui::pos2(left, top), Vec2::new(METER, fader));
        self.meter(ui, meter, number, peak);
        let track = Rect::from_min_size(
            egui::pos2(meter.right() + 4.0, top),
            Vec2::new(TRACK, fader),
        );
        let percent = self.fader(ui, track, which, label);

        let value = Rect::from_min_size(
            egui::pos2(column.left(), column.bottom() - TEXT),
            Vec2::new(column.width(), TEXT),
        );
        let text = RichText::new(format!("{percent}%"))
            .font(theme::regular(14.0))
            .color(theme::INK2);
        ui.put(value, egui::Label::new(text));
    }

    /// Green, amber from three quarters on, red from nine tenths on. It rises fast and falls
    /// slowly.
    fn meter(&mut self, ui: &egui::Ui, rect: Rect, number: usize, peak: f32) {
        let target = if peak > 0.0 {
            ((20.0 * peak.log10() + RANGE_DB) / RANGE_DB).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // The steps are meant for 60 frames a second.
        let meter = &mut self.meters[number];
        let step: f32 = if target > *meter { 0.5 } else { 0.13 };
        let frames = ui.input(|input| input.stable_dt) * 60.0;
        *meter += (target - *meter) * (1.0 - (1.0 - step).powf(frames));

        let count = ((rect.height() + 2.0) / SEGMENT).floor() as usize;
        let lit = (*meter * count as f32).round() as usize;
        for number in 0..count {
            let part = (number as f32 + 0.5) / count as f32;
            let color = match number {
                _ if number >= lit => theme::UNLIT,
                _ if part < 0.75 => theme::LIVE,
                _ if part < 0.9 => theme::WARM,
                _ => theme::STOP,
            };
            let bottom = rect.bottom() - number as f32 * SEGMENT;
            let segment = Rect::from_min_max(
                egui::pos2(rect.left(), bottom - 4.0),
                egui::pos2(rect.right(), bottom),
            );
            ui.painter()
                .rect_filled(segment, CornerRadius::same(1), color);
        }
    }

    /// An upright slider from 0 to 100. Returns where it is.
    fn fader(&mut self, ui: &mut egui::Ui, rect: Rect, which: Slider, label: &str) -> u8 {
        let before = self.backend.slider(which);
        let mut percent = before;
        let response = ui.allocate_rect(rect, Sense::click_and_drag());
        let travel = rect.height() - THUMB.y;
        // Only a press or a move counts. One that is just held would otherwise undo what is
        // changed elsewhere, or carry a volume over to other headphones.
        let moved =
            ui.input(|input| input.pointer.any_pressed() || input.pointer.delta() != Vec2::ZERO);
        if response.is_pointer_button_down_on()
            && moved
            && let Some(pointer) = response.interact_pointer_pos()
        {
            let up = rect.bottom() - THUMB.y / 2.0 - pointer.y;
            percent = (up / travel * 100.0).round().clamp(0.0, 100.0) as u8;
        }
        if response.has_focus() {
            // Up and down move the slider instead of the keyboard's place.
            let arrows = EventFilter {
                vertical_arrows: true,
                ..EventFilter::default()
            };
            ui.memory_mut(|memory| memory.set_focus_lock_filter(response.id, arrows));
            ui.input(|input| {
                for event in &input.events {
                    let Event::Key {
                        key, pressed: true, ..
                    } = event
                    else {
                        continue;
                    };
                    match key {
                        Key::ArrowUp => percent = (percent + 1).min(100),
                        Key::ArrowDown => percent = percent.saturating_sub(1),
                        _ => {}
                    }
                }
            });
        }
        if percent != before {
            self.backend.set_slider(which, percent);
            // Windows may refuse, and there may be no headphones at all.
            percent = self.backend.slider(which);
            let settings = &mut self.library.settings;
            match which {
                Slider::Mic => settings.mic_level = percent,
                Slider::Soundboard => settings.soundboard_level = percent,
                _ => {} // Speaker is Windows' own volume
            }
        }
        response.widget_info(|| WidgetInfo::slider(true, f64::from(percent), label));

        let painter = ui.painter();
        let well = Rect::from_center_size(rect.center(), Vec2::new(4.0, rect.height()));
        painter.rect_filled(well, CornerRadius::same(2), theme::WELL);
        let height = rect.bottom() - THUMB.y / 2.0 - travel * f32::from(percent) / 100.0;
        let thumb = Rect::from_center_size(egui::pos2(rect.center().x, height), THUMB);
        painter.rect_filled(thumb, CornerRadius::same(3), theme::THUMB);
        theme::focus_ring(ui, &response, thumb, 3);
        percent
    }
}
