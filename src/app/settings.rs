//! The page with the settings: mic and headphones, the user's apps, what closing the window does,
//! the sounds for friends and the hotkeys that aren't a pad's.

use super::controls::{
    FIELD_HEIGHT, KEY_WIDTH, checkbox, checkbox_with_text, choose, heading, hint, next_group,
    page_button, page_column, page_row, slider, text,
};
use super::setup::{in_a_game, in_discord};
use super::{App, Page, theme};
use crate::audio::{DeviceInfo, DeviceList, choose as device_in_use, pick_mic};
use crate::backend::{Backend, Open, Slider};
use crate::hotkeys::HotkeyAction;
use crate::library::OnClose;
use crate::status::Listening;
use eframe::egui::{self, Align, Layout, Rect, RichText, UiBuilder, Vec2};

const LEFT_OVER: f32 = 150.0;

/// The mic that is in use, or would be with this choice.
pub(super) fn mic_in_use<'a>(
    devices: &'a DeviceList,
    picked: Option<&str>,
) -> Option<&'a DeviceInfo> {
    let id = pick_mic(devices, picked)?.id;
    devices.mics.iter().find(|mic| mic.id == id)
}

/// The same for the headphones.
pub(super) fn headphones_in_use<'a>(
    devices: &'a DeviceList,
    picked: Option<&str>,
) -> Option<&'a DeviceInfo> {
    let windows = devices.windows_output.as_deref();
    let id = device_in_use(picked, windows, &devices.headphones)?.id;
    devices.headphones.iter().find(|other| other.id == id)
}

/// What Windows calls the end of the cable that apps record from.
pub(super) fn cable_name(devices: &DeviceList) -> &str {
    devices.cable_name.as_deref().unwrap_or("CABLE Output")
}

/// What the friends slider says beside itself.
fn friends_words(percent: u8) -> &'static str {
    match percent {
        50 => "Same as you hear",
        ..50 => "Quieter than you hear",
        _ => "Louder than you hear",
    }
}

impl<B: Backend> App<B> {
    pub(super) fn open_settings_page(&mut self) {
        self.leave_for_a_page();
        self.page = Some(Page::Settings);
    }

    pub(super) fn settings_page(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::NONE.fill(theme::CASE);
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            page_column(ui, "settings", |ui| {
                heading(ui, "Mic and headphones");
                self.device_rows(ui);
                self.cleanup_row(ui);
                next_group(ui);
                heading(ui, "Your apps");
                self.apps_group(ui);
                next_group(ui);
                heading(ui, "When you close the window");
                self.closing_group(ui);
                next_group(ui);
                heading(ui, "Sounds");
                self.friends_row(ui);
                self.mute_sound_row(ui);
                ui.horizontal(|ui| {
                    if page_button(ui, "Open sounds folder").clicked() {
                        self.open_outside(Open::SoundsFolder);
                    }
                    if page_button(ui, "Add starter sounds").clicked() {
                        self.add_starters();
                    }
                });
                hint(
                    ui,
                    "Six sounds to start with. They go on the board that's open.",
                );
                next_group(ui);
                heading(ui, "Hotkeys");
                for (name, action) in [
                    ("Stop all", HotkeyAction::StopAll),
                    ("Mute mic", HotkeyAction::MuteMic),
                ] {
                    let row = page_row(ui, name, FIELD_HEIGHT);
                    let field = Rect::from_min_size(row.min, Vec2::new(KEY_WIDTH, FIELD_HEIGHT));
                    self.hotkey_field(ui, action, field);
                }
                hint(
                    ui,
                    "Hotkeys also work while you hold Shift or Ctrl. With Alt held, only Stop \
                     all and Mute mic do. Numbers on the numpad don't work while you hold Shift.",
                );
                next_group(ui);
                if page_button(ui, "Run setup again").clicked() {
                    self.open_setup(None);
                }
            });
        });
    }

    /// The two lists. The first entry of each follows Windows, except when Windows' own is the
    /// cable, which is never taken.
    pub(super) fn device_rows(&mut self, ui: &mut egui::Ui) {
        let devices = self.backend.devices();
        let before = (
            self.library.settings.mic.clone(),
            self.library.settings.headphones.clone(),
        );
        let first = |windows_uses_cable: bool, in_use: Option<&DeviceInfo>| {
            let what = match windows_uses_cable {
                true => "Automatic",
                false => "Same as Windows",
            };
            match in_use {
                Some(device) => format!("{what}: {}", device.name),
                None => what.to_string(),
            }
        };
        let mic = mic_in_use(&devices, None);
        let headphones = headphones_in_use(&devices, None);
        let lists = [
            (
                "Mic",
                first(devices.windows_mic_is_cable(), mic),
                &devices.mics,
                &mut self.library.settings.mic,
            ),
            (
                "Headphones",
                first(devices.windows_plays_into_cable(), headphones),
                &devices.headphones,
                &mut self.library.settings.headphones,
            ),
        ];
        for (label, follow, there, chosen) in lists {
            let mut choices = vec![(None, follow.as_str())];
            let others = there.iter();
            choices.extend(others.map(|device| (Some(device.id.clone()), device.name.as_str())));
            let rect = page_row(ui, label, FIELD_HEIGHT);
            choose(ui, rect, label, chosen, &choices);
        }
        let after = (
            self.library.settings.mic.clone(),
            self.library.settings.headphones.clone(),
        );
        if after != before {
            self.backend.set_devices(after.0, after.1);
        }
    }

    fn cleanup_row(&mut self, ui: &mut egui::Ui) {
        const LABEL: &str = "Voice clean-up";
        let row = page_row(ui, LABEL, 20.0);
        let rect = Rect::from_min_size(row.min, Vec2::splat(20.0));
        let before = self.library.settings.voice_cleanup;
        let mut on = before;
        checkbox(ui, rect, LABEL, &mut on);
        if on != before {
            self.library.settings.voice_cleanup = on;
            self.backend.set_voice_cleanup(on);
        }
        hint(ui, "Takes fan and keyboard noise out of your voice.");
    }

    /// How an app gets to hear the soundboard, and who does.
    fn apps_group(&mut self, ui: &mut egui::Ui) {
        let devices = self.backend.devices();
        let cable = cable_name(&devices);
        text(ui, &in_discord(cable));
        text(ui, &in_a_game(cable));
        if page_button(ui, "Open sound settings").clicked() {
            self.open_outside(Open::SoundSettings);
        }
        hint(
            ui,
            &match self.backend.facts().listening {
                Listening::NotYet => "No app has listened yet.".to_string(),
                Listening::Nobody => "No app is listening right now.".to_string(),
                Listening::By(apps) => format!("Listening now: {}.", apps.join(", ")),
            },
        );
    }

    /// What X does, and whether Windows starts the soundboard.
    fn closing_group(&mut self, ui: &mut egui::Ui) {
        const LABEL: &str = "Closing the window";
        let mut choices = vec![
            (
                Some(OnClose::KeepRunning),
                "Keeps it running under the hidden icons",
            ),
            (Some(OnClose::TurnOff), "Turns it off"),
        ];
        // Only until something is chosen: nobody picks to be asked.
        if self.library.settings.on_close.is_none() {
            choices.push((None, "Asks me"));
        }
        let rect = page_row(ui, LABEL, FIELD_HEIGHT);
        choose(
            ui,
            rect,
            LABEL,
            &mut self.library.settings.on_close,
            &choices,
        );
        let before = self.backend.starts_with_windows();
        let mut on = before;
        checkbox_with_text(ui, "Start with Windows", &mut on);
        if on != before {
            self.start_with_windows(on);
        }
        hint(ui, "It starts without its window.");
    }

    /// The soundboard's level for friends, against what the user hears.
    fn friends_row(&mut self, ui: &mut egui::Ui) {
        const LABEL: &str = "Volume for friends";
        let row = page_row(ui, LABEL, 20.0);
        let track = Rect::from_min_size(row.min, Vec2::new(row.width() - LEFT_OVER, row.height()));
        let before = self.backend.slider(Slider::Friends);
        let mut percent = before;
        slider(ui, track, LABEL, &mut percent, 0..=100);
        if percent != before {
            self.backend.set_slider(Slider::Friends, percent);
            self.library.settings.friends_level = percent;
        }
        let beside = Rect::from_min_max(egui::pos2(track.right() + 10.0, row.top()), row.max);
        let words = RichText::new(friends_words(percent))
            .font(theme::regular(13.0))
            .color(theme::INK2);
        let builder = UiBuilder::new()
            .max_rect(beside)
            .layout(Layout::left_to_right(Align::Center));
        ui.scope_builder(builder, |ui| ui.label(words));
        hint(
            ui,
            "Move this if friends find the sounds too loud or too quiet. What you hear stays the same.",
        );
    }

    fn mute_sound_row(&mut self, ui: &mut egui::Ui) {
        const LABEL: &str = "Sound when you mute";
        let row = page_row(ui, LABEL, 20.0);
        let rect = Rect::from_min_size(row.min, Vec2::splat(20.0));
        let before = self.library.settings.mute_sound;
        let mut on = before;
        checkbox(ui, rect, LABEL, &mut on);
        if on != before {
            self.library.settings.mute_sound = on;
            self.backend.set_mute_sound(on);
        }
        hint(
            ui,
            "Two notes in your headphones: down for muted, up for back on. Friends don't hear \
             them. Viewers do if you're live.",
        );
    }

    /// A web page, Windows' sound settings or the sounds folder. If Windows can't, the line says
    /// which one it was, so that the user can get there themselves.
    pub(super) fn open_outside(&mut self, what: Open) {
        if let Err(address) = self.backend.open(what) {
            crate::log::note(format_args!("Couldn't open {address}"));
            self.notices.push(format!("Couldn't open {address}."));
        }
    }
}
