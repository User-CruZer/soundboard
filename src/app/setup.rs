//! The setup guide: the cable, the mic and the headphones, the user's apps, the stream, what
//! closing does, and a sound to try it with.

use super::controls::{
    button_width, colored, numbered, page_button, page_column, state_heading, text,
};
use super::settings::{cable_name, headphones_in_use, mic_in_use};
use super::{App, Page, theme};
use crate::audio::DeviceList;
use crate::backend::{Backend, Levels, Open};
use crate::library::PadId;
use crate::status::{Listening, short_name};
use eframe::egui::{
    self, Align, Align2, Id, Layout, Rect, Role, Sense, Stroke, UiBuilder, Vec2, WidgetInfo,
};

/// Below this peak a mic is too quiet for friends.
const LOUD_ENOUGH: f32 = 0.03;
/// So long it has to listen before it says so.
const LISTEN_FOR: f32 = 3.0;
const QUIET: &str = "You sound quiet. Raise the Mic slider until loud words reach the yellow part.";
const NOISE: &str = "Below that, set Noise Suppression to None. Switch off Echo Cancellation, \
     Automatic Gain Control and automatic input sensitivity, and move the sensitivity slider all \
     the way to the left. Otherwise Discord takes your sounds for noise.";
/// A line of text in a numbered list.
const LINE: f32 = 18.0;
/// The line with the steps, and the one with Back and Next.
const STEPS: f32 = 40.0;
const BUTTONS: f32 = theme::BUTTON + 17.0;

/// What the guide finds when it looks for the cable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CableStep {
    Missing,
    /// It's there, and Windows itself plays into it too.
    WindowsUsesIt,
    Ready,
}

pub fn cable_step(devices: &DeviceList) -> CableStep {
    if devices.cable.is_none() {
        CableStep::Missing
    } else if devices.windows_plays_into_cable() {
        CableStep::WindowsUsesIt
    } else {
        CableStep::Ready
    }
}

/// What to say about a mic that has been listened to for so long, and was at most this loud.
pub fn talk_hint(seconds_heard: f32, loudest: f32) -> Option<&'static str> {
    (seconds_heard >= LISTEN_FOR && loudest < LOUD_ENOUGH).then_some(QUIET)
}

/// How Discord gets the soundboard as its mic. `cable` is the name in its list.
pub(super) fn in_discord(cable: &str) -> String {
    format!("In Discord, open User Settings, then Voice & Video. Pick {cable} as Input Device.")
}

/// The same for a game.
pub(super) fn in_a_game(cable: &str) -> String {
    format!(
        "In a game with a mic setting, pick {cable} there too. For a game without one, pick it \
         in Windows, as the input in the sound settings."
    )
}

/// The steps in order. `Try` comes after them and has no number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Cable,
    Mic,
    Apps,
    Stream,
    Closing,
    Try,
}

const NUMBERED: [(Step, &str); 5] = [
    (Step::Cable, "Cable"),
    (Step::Mic, "Mic and headphones"),
    (Step::Apps, "Your apps"),
    (Step::Stream, "Your stream"),
    (Step::Closing, "Closing"),
];

/// The guide while it shows.
pub(super) struct Setup {
    pub(super) step: Step,
    talk: Talk,
    /// The tick box of the fifth step, as long as nothing is chosen there.
    pub(super) also_start: bool,
}

impl Setup {
    pub(super) fn at(step: Step) -> Setup {
        Setup {
            step,
            talk: Talk::default(),
            also_start: true,
        }
    }
}

/// What has been heard of the mic since its step was opened.
#[derive(Default)]
struct Talk {
    seconds: f32,
    loudest: f32,
}

impl<B: Backend> App<B> {
    /// Opens the guide, at `step` or else at the first one that isn't finished.
    pub(super) fn open_setup(&mut self, step: Option<Step>) {
        let step = step.unwrap_or_else(|| {
            let steps = NUMBERED.iter().map(|(step, _)| *step);
            let mut left = steps.filter(|step| !self.is_done(*step));
            left.next().unwrap_or(Step::Cable)
        });
        self.leave_for_a_page();
        self.page = Some(Page::Setup(Setup::at(step)));
    }

    fn go_to(&mut self, step: Step) {
        self.leave_keys();
        if let Some(Page::Setup(setup)) = &mut self.page {
            setup.step = step;
            setup.talk = Talk::default();
        }
    }

    /// Whether the guide shows this step.
    pub(super) fn is_at(&self, step: Step) -> bool {
        matches!(&self.page, Some(Page::Setup(setup)) if setup.step == step)
    }

    /// The guide has been seen to its end, or skipped. It doesn't come by itself again.
    pub(super) fn finish_setup(&mut self) {
        self.library.settings.setup_done = true;
        self.close_page();
    }

    fn is_done(&self, step: Step) -> bool {
        match step {
            Step::Cable => cable_step(&self.backend.devices()) == CableStep::Ready,
            Step::Mic => self.heard_mic,
            Step::Apps => self.backend.facts().listening != Listening::NotYet,
            Step::Stream => self.seen_stream,
            Step::Closing => self.library.settings.on_close.is_some(),
            Step::Try => true,
        }
    }

    /// Takes the Mic meter's peak, which only the levels may ask for.
    pub(super) fn listen_to_mic(&mut self, ctx: &egui::Context, levels: &Levels) {
        // Another mic starts over, however it came about.
        let devices = self.backend.devices();
        let in_use = mic_in_use(&devices, self.library.settings.mic.as_deref());
        let in_use = in_use.map(|mic| mic.id.clone());
        if self.mic_in_use != in_use {
            self.mic_in_use = in_use;
            self.heard_mic = false;
            if let Some(Page::Setup(setup)) = &mut self.page {
                setup.talk = Talk::default();
            }
        }
        if !self.is_at(Step::Mic) || !self.mic_is_heard() {
            return;
        }
        let Some(Page::Setup(setup)) = &mut self.page else {
            return;
        };
        setup.talk.seconds += ctx.input(|input| input.stable_dt);
        setup.talk.loudest = setup.talk.loudest.max(levels.mic);
        self.heard_mic |= setup.talk.loudest >= LOUD_ENOUGH;
    }

    /// Whether the voice gets to the cable. If not, the bottom line says why.
    fn mic_is_heard(&self) -> bool {
        let facts = self.backend.facts();
        facts.voice_flowing && !facts.muted_here && !facts.muted_in_windows
    }

    pub(super) fn setup_page(&mut self, ui: &mut egui::Ui) {
        let Some(Page::Setup(setup)) = &self.page else {
            return;
        };
        let step = setup.step;
        if step == Step::Stream {
            self.seen_stream = true;
        }
        let frame = egui::Frame::NONE.fill(theme::CASE);
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            egui::Panel::top("steps")
                .exact_size(STEPS)
                .frame(frame)
                .show_separator_line(false)
                .show(ui, |ui| self.step_tabs(ui, step));
            egui::Panel::bottom("setup buttons")
                .exact_size(BUTTONS)
                .frame(frame)
                .show_separator_line(false)
                .show(ui, |ui| self.step_buttons(ui, step));
            egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                page_column(ui, ("setup", step as usize), |ui| match step {
                    Step::Cable => self.cable(ui),
                    Step::Mic => self.mic(ui),
                    Step::Apps => self.apps(ui),
                    Step::Stream => self.stream(ui),
                    Step::Closing => self.closing_step(ui),
                    Step::Try => self.try_it(ui),
                });
            });
        });
    }

    /// The row with the numbered steps. If there's no room for their names, the numbers have to do.
    fn step_tabs(&mut self, ui: &mut egui::Ui, open: Step) {
        const GAP: f32 = 4.0;
        const AROUND: f32 = 8.0;
        const TICK: f32 = 14.0;
        let all = ui.max_rect();
        let font = theme::regular(15.0);
        let done: Vec<bool> = NUMBERED.iter().map(|(s, _)| self.is_done(*s)).collect();
        let names: Vec<String> = NUMBERED
            .iter()
            .enumerate()
            .map(|(number, (_, name))| format!("{} {name}", number + 1))
            .collect();
        let ticks = TICK * done.iter().filter(|done| **done).count() as f32;
        let widths = names.iter().map(|name| {
            let width = theme::width_of(ui, name, font.clone());
            width + 2.0 * AROUND + GAP
        });
        let is_narrow = widths.sum::<f32>() + ticks > all.width() - 2.0 * (24.0 - AROUND);
        let mut left = all.left() + 24.0 - AROUND;
        let mut asked = None;
        for (((step, _), name), done) in NUMBERED.iter().zip(&names).zip(done) {
            let shown = match is_narrow {
                true => &name[..1],
                false => name,
            };
            let text = theme::width_of(ui, shown, font.clone());
            let tick = if done { TICK } else { 0.0 };
            let size = Vec2::new(text + tick + 2.0 * AROUND, 32.0);
            let rect = Rect::from_min_size(egui::pos2(left, all.top() + 4.0), size);
            left = rect.right() + GAP;
            let response = ui.interact(rect, Id::unique(("step", *step as usize)), Sense::click());
            response.widget_info(|| WidgetInfo::selected(Role::Button, true, *step == open, name));
            let color = if *step == open || response.hovered() {
                theme::INK
            } else {
                theme::INK2
            };
            let start = rect.left_center() + Vec2::new(AROUND, 0.0);
            ui.painter()
                .text(start, Align2::LEFT_CENTER, shown, font.clone(), color);
            if done {
                let centre = start + Vec2::new(text + 9.0, 0.0);
                let points = [(-4.0, 0.0), (-1.0, 3.0), (4.0, -3.0)];
                let points = points.map(|(x, y)| centre + Vec2::new(x, y));
                let line = egui::Shape::line(points.to_vec(), Stroke::new(2.0, theme::LIVE));
                ui.painter().add(line);
            }
            if *step == open {
                let under = rect.shrink2(Vec2::new(AROUND, 0.0));
                ui.painter()
                    .hline(under.x_range(), rect.bottom() - 2.0, (2.0, theme::INK));
            }
            theme::focus_ring(ui, &response, rect, theme::RADIUS);
            if response.clicked() {
                asked = Some(*step);
            }
        }
        ui.painter()
            .hline(all.x_range(), all.bottom() - 0.5, (1.0, theme::LINE));
        if let Some(step) = asked {
            self.go_to(step);
        }
    }

    fn step_buttons(&mut self, ui: &mut egui::Ui, step: Step) {
        let all = ui.max_rect();
        ui.painter()
            .hline(all.x_range(), all.top() + 0.5, (1.0, theme::LINE));
        let row = all.shrink2(Vec2::new(24.0, 8.0));
        let back = match step {
            Step::Cable => None,
            Step::Mic => Some(Step::Cable),
            Step::Apps => Some(Step::Mic),
            Step::Stream => Some(Step::Apps),
            Step::Closing => Some(Step::Stream),
            Step::Try => Some(Step::Closing),
        };
        let next = match step {
            Step::Cable => Some(Step::Mic),
            Step::Mic => Some(Step::Apps),
            Step::Apps => Some(Step::Stream),
            Step::Stream => Some(Step::Closing),
            Step::Closing => Some(Step::Try),
            Step::Try => None,
        };
        let label = match next {
            None => "Done",
            Some(_) if self.is_done(step) => "Next",
            Some(_) => "Skip this step",
        };
        let mut asked = None;
        if let Some(back) = back {
            let rect =
                Rect::from_min_size(row.min, Vec2::new(button_width(ui, "Back"), row.height()));
            ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| {
                if page_button(ui, "Back").clicked() {
                    asked = Some(Some(back));
                }
            });
        }
        let layout = Layout::right_to_left(Align::Min);
        ui.scope_builder(UiBuilder::new().max_rect(row).layout(layout), |ui| {
            if page_button(ui, label).clicked() {
                asked = Some(next);
            }
        });
        match asked {
            Some(Some(step)) => self.go_to(step),
            Some(None) => self.finish_setup(),
            None => {}
        }
    }

    fn cable(&mut self, ui: &mut egui::Ui) {
        let devices = self.backend.devices();
        match cable_step(&devices) {
            CableStep::Missing => {
                state_heading(ui, false, "Install the cable");
                text(
                    ui,
                    "The cable is a free program, VB-CABLE. It carries your voice and your sounds \
                     to Discord or your game.",
                );
                let steps = [
                    "Download it and unpack the whole zip file.",
                    "Right-click VBCABLE_Setup_x64, choose Run as administrator, and click Install \
                     Driver.",
                    "Restart your PC.",
                ];
                for (number, step) in steps.into_iter().enumerate() {
                    numbered(ui, number + 1, LINE, |ui| text(ui, step));
                }
                if page_button(ui, "Open the download page").clicked() {
                    self.open_outside(Open::CablePage);
                }
                text(ui, "This step finishes by itself.");
            }
            CableStep::WindowsUsesIt => {
                state_heading(ui, false, "Pick your own devices in Windows");
                text(
                    ui,
                    "Installing the cable made Windows use it as your output.",
                );
                let output = devices.headphones.first();
                let output = output.map_or("your headphones", |device| device.name.as_str());
                let pick = format!("In Windows' sound settings, pick {output} under Output.");
                text(ui, &pick);
                if page_button(ui, "Open sound settings").clicked() {
                    self.open_outside(Open::SoundSettings);
                }
            }
            CableStep::Ready => state_heading(ui, true, "The cable is ready."),
        }
    }

    fn mic(&mut self, ui: &mut egui::Ui) {
        state_heading(ui, self.heard_mic, "Check your mic and headphones");
        self.device_rows(ui);
        text(ui, "Say a few words and watch Mic on the right.");
        if let Some(Page::Setup(setup)) = &self.page
            && self.mic_is_heard()
        {
            let talk = &setup.talk;
            if talk.loudest >= LOUD_ENOUGH {
                colored(ui, "Your mic works.", theme::LIVE);
            } else if let Some(hint) = talk_hint(talk.seconds, talk.loudest) {
                colored(ui, hint, theme::WARM);
            }
        }
        let devices = self.backend.devices();
        let headphones = headphones_in_use(&devices, self.library.settings.headphones.as_deref());
        if headphones.is_some_and(|device| device.is_speakers) {
            colored(
                ui,
                "Friends would hear an echo. Use headphones.",
                theme::WARM,
            );
        }
    }

    fn apps(&mut self, ui: &mut egui::Ui) {
        let devices = self.backend.devices();
        let cable = cable_name(&devices);
        let heading = format!("Pick {} as your mic", short_name(Some(cable)));
        state_heading(ui, self.is_done(Step::Apps), &heading);
        text(ui, &in_discord(cable));
        text(ui, NOISE);
        ui.add_space(8.0);
        text(ui, &in_a_game(cable));
        if page_button(ui, "Open sound settings").clicked() {
            self.open_outside(Open::SoundSettings);
        }
    }

    fn stream(&mut self, ui: &mut egui::Ui) {
        state_heading(ui, true, "Check your stream");
        let devices = self.backend.devices();
        let mic = mic_in_use(&devices, self.library.settings.mic.as_deref());
        let mic = mic.map_or("your mic", |mic| mic.name.as_str());
        let cable = cable_name(&devices);
        let lists = [
            (
                "OBS",
                vec![
                    "Settings, Audio: Desktop Audio is Default.".to_string(),
                    format!("Your mic is {mic}, picked by name and not Default."),
                ],
            ),
            (
                "TikTok LIVE Studio, \"Audio mixer\"",
                vec![
                    "The line under Speaker records your PC. Its slider sets how loud viewers \
                     hear your sounds."
                        .to_string(),
                    format!("Under Microphones it's {mic}."),
                ],
            ),
            (
                "Both",
                vec![
                    format!("Never pick {cable} there, or viewers hear everything twice."),
                    "In the soundboard, leave Headphones on Same as Windows, so viewers hear your \
                     sounds wherever you listen."
                        .to_string(),
                    "Mute mic only mutes you for friends. Viewers still hear you, so mute yourself \
                     in the stream app too."
                        .to_string(),
                ],
            ),
        ];
        for (title, lines) in lists {
            ui.add_space(4.0);
            colored(ui, title, theme::INK2);
            for line in lines {
                text(ui, &line);
            }
        }
    }

    /// The pad that the last step plays: the open board's first, or else any other board's.
    fn pad_to_try(&self) -> Option<(PadId, String)> {
        let boards = &self.library.boards;
        let open = boards.iter().filter(|board| board.id == self.open);
        let pad = open.chain(boards).find_map(|board| board.pads.first())?;
        Some((pad.id, pad.name.clone()))
    }

    fn try_it(&mut self, ui: &mut egui::Ui) {
        state_heading(ui, true, "Try it");
        let Some((pad, name)) = self.pad_to_try() else {
            text(ui, "Add a sound, then press its pad.");
            return;
        };
        text(
            ui,
            "Press Play. Soundboard and Speaker move on the right, and friends hear it too. Then \
             talk, and Mic moves.",
        );
        if page_button(ui, &format!("Play {name}")).clicked() {
            self.press(pad);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Cable;

    fn no_cable() -> DeviceList {
        DeviceList {
            windows_mic: Some("mic".into()),
            windows_output: Some("headphones".into()),
            ..DeviceList::default()
        }
    }

    fn all_good() -> DeviceList {
        let cable = Cable {
            playback: "in".into(),
            recording: "out".into(),
            all: ["in", "in 16", "out"].map(String::from).into(),
        };
        DeviceList {
            cable: Some(cable),
            ..no_cable()
        }
    }

    fn default_output_is_cable() -> DeviceList {
        DeviceList {
            windows_output: Some("in 16".into()),
            ..all_good()
        }
    }

    #[test]
    fn a_quiet_mic_gets_a_hint() {
        assert_eq!(talk_hint(1.0, 0.01), None); // too early to say
        assert_eq!(
            talk_hint(3.0, 0.01),
            Some("You sound quiet. Raise the Mic slider until loud words reach the yellow part.")
        );
        assert_eq!(talk_hint(3.0, 0.3), None);
    }

    #[test]
    fn notices_when_windows_uses_the_cable() {
        assert_eq!(cable_step(&no_cable()), CableStep::Missing);
        assert_eq!(
            cable_step(&default_output_is_cable()),
            CableStep::WindowsUsesIt
        );
        assert_eq!(cable_step(&all_good()), CableStep::Ready);
        // Windows' own mic may be the cable.
        let mic = DeviceList {
            windows_mic: Some("out".into()),
            ..all_good()
        };
        assert_eq!(cable_step(&mic), CableStep::Ready);
        let both = DeviceList {
            windows_mic: Some("out".into()),
            ..default_output_is_cable()
        };
        assert_eq!(cable_step(&both), CableStep::WindowsUsesIt);
    }
}
