//! What closing the window does: the two questions, what their answers mean, and the fifth step of
//! the guide, which asks the same as the first one.

use super::controls::{checkbox_with_text, colored, page_button, state_heading, text};
use super::{App, Page, theme};
use crate::backend::Backend;
use crate::library::OnClose;
use crate::status::{Listening, named};
use eframe::egui::{self, Align, Id, Layout, RichText};

/// The note beside the clock when the window has closed for the first time.
pub const STILL_RUNNING: &str = "The soundboard is still running. Click its icon to open it.";
const WHAT_HAPPENS: &str = "In the background, friends still hear you and your hotkeys still work. \
     You'll find it under the hidden icons, next to the clock.";

/// The question that shows.
pub(super) enum Question {
    /// Whether to keep it running. `also_start` is the tick box.
    Keep { also_start: bool },
    /// Turning it off takes the mic from these apps, which are one or more.
    TurnOff { apps: String, is_one: bool },
}

impl<B: Backend> App<B> {
    /// X or Alt+F4. `None` if the window stays, because it has a question first.
    pub fn wants_to_close(&mut self) -> Option<OnClose> {
        // Closing while it asks keeps it running, and nothing is remembered.
        if self.question.take().is_some() {
            return Some(OnClose::KeepRunning);
        }
        match self.library.settings.on_close {
            Some(OnClose::KeepRunning) => Some(OnClose::KeepRunning),
            Some(OnClose::TurnOff) => self.wants_to_turn_off(),
            None => {
                self.ask(Question::Keep { also_start: true });
                None
            }
        }
    }

    /// "Turn off" in the icon's menu. `None` if the window has a question first.
    pub fn wants_to_turn_off(&mut self) -> Option<OnClose> {
        // The one that shows is still to be answered.
        if self.question.is_some() {
            return None;
        }
        let apps = match self.backend.facts().listening {
            Listening::By(apps) => named(&apps),
            _ => None,
        };
        let Some((apps, is_one)) = apps else {
            return Some(OnClose::TurnOff);
        };
        self.ask(Question::TurnOff { apps, is_one });
        None
    }

    /// What the user has answered to the question, once.
    pub fn answer(&mut self) -> Option<OnClose> {
        self.answered.take()
    }

    /// Whether the user still has to be told that it's running. Only the first time.
    pub fn tells_about_icon(&mut self) -> bool {
        !std::mem::replace(&mut self.library.settings.told_about_icon, true)
    }

    /// Whether a question shows, or waits for a window to show in.
    pub(crate) fn is_asking(&self) -> bool {
        self.question.is_some()
    }

    /// The question takes the place of whatever the user was in the middle of.
    fn ask(&mut self, question: Question) {
        self.deleting = None;
        self.dragged = None;
        self.finish_renaming(true);
        self.end_capture();
        self.question = Some(question);
    }

    pub(super) fn closing_question(&mut self, ctx: &egui::Context) {
        let Some(question) = &mut self.question else {
            return;
        };
        // An open list or menu would lie over it, and Escape would be for that one.
        egui::Popup::close_all(ctx);
        let frame = egui::Frame::popup(&ctx.global_style()).inner_margin(16);
        let id = Id::unique("closing");
        // What had the keyboard is out of reach now, and Enter mustn't still do something there.
        let layer = egui::LayerId::new(egui::Order::Foreground, id);
        ctx.memory_mut(|memory| {
            if !memory.areas().visible_last_frame(&layer)
                && let Some(focused) = memory.focused()
            {
                memory.surrender_focus(focused);
            }
        });
        let modal = egui::Modal::new(id).frame(frame).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            match question {
                Question::Keep { also_start } => {
                    title(ui, "Keep the soundboard running?");
                    keep_or_turn_off(ui, also_start, true).map(|how| (how, Some(*also_start)))
                }
                Question::TurnOff { apps, is_one } => {
                    title(ui, "Turn the soundboard off?");
                    let (are, their) = match is_one {
                        true => ("is", "its"),
                        false => ("are", "their"),
                    };
                    text(
                        ui,
                        &format!(
                            "{apps} {are} using the soundboard as {their} mic. Turn it off, and \
                             nobody hears you there until you pick your own mic."
                        ),
                    );
                    ui.add_space(8.0);
                    let pressed = two_buttons(ui, "Keep running", "Turn off", true);
                    pressed.map(|turns_off| match turns_off {
                        true => (OnClose::TurnOff, None),
                        false => (OnClose::KeepRunning, None),
                    })
                }
            }
        });
        let dismissed = modal.should_close();
        match modal.inner {
            // An answer to the first question, which is remembered.
            Some((how, Some(also_start))) => {
                self.question = None;
                self.choose_on_close(how, also_start);
                self.answered = match how {
                    OnClose::KeepRunning => Some(how),
                    // The second question may follow at once.
                    OnClose::TurnOff => self.wants_to_turn_off(),
                };
            }
            Some((how, None)) => {
                self.question = None;
                self.answered = Some(how);
            }
            None if dismissed => self.question = None,
            None => {}
        }
    }

    /// Remembers what closing does. "Keep running" also makes the start with Windows what the
    /// tick box says.
    fn choose_on_close(&mut self, how: OnClose, also_start: bool) {
        self.library.settings.on_close = Some(how);
        if how == OnClose::KeepRunning {
            self.start_with_windows(also_start);
        }
    }

    pub(super) fn start_with_windows(&mut self, on: bool) {
        if !self.backend.start_with_windows(on) {
            // It has to say enough for the next window, which can come days later.
            let what = match on {
                true => "Windows didn't let the soundboard start by itself.",
                false => "The soundboard still starts with Windows.",
            };
            let notice = format!("{what} You can try again in Settings.");
            self.notices.push(notice);
        }
    }

    /// The guide's fifth step.
    pub(super) fn closing_step(&mut self, ui: &mut egui::Ui) {
        let chosen = self.library.settings.on_close;
        let Some(Page::Setup(setup)) = &self.page else {
            return;
        };
        // Until something is chosen the box only waits for "Keep running". After that it shows
        // what is really the case.
        let before = match chosen {
            None => setup.also_start,
            Some(_) => self.backend.starts_with_windows(),
        };
        let mut also_start = before;
        state_heading(
            ui,
            chosen.is_some(),
            "Keep running when you close the window?",
        );
        let pressed = keep_or_turn_off(ui, &mut also_start, false);
        if also_start != before {
            match chosen {
                None => {
                    if let Some(Page::Setup(setup)) = &mut self.page {
                        setup.also_start = also_start;
                    }
                }
                Some(_) => self.start_with_windows(also_start),
            }
        }
        if let Some(how) = pressed {
            self.choose_on_close(how, also_start);
        }
        if let Some(chosen) = self.library.settings.on_close {
            let line = match chosen {
                OnClose::KeepRunning => "When you close the window, it keeps running.",
                OnClose::TurnOff => "When you close the window, it turns off.",
            };
            colored(ui, line, theme::LIVE);
        }
    }
}

/// A question's heading.
fn title(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).font(theme::medium(ui, 17.0)));
}

/// What the first question and the guide's step both have: the text, the tick box and the
/// buttons. Returns the button that was pressed.
fn keep_or_turn_off(ui: &mut egui::Ui, also_start: &mut bool, at_the_end: bool) -> Option<OnClose> {
    text(ui, WHAT_HAPPENS);
    checkbox_with_text(ui, "Also start it with Windows", also_start);
    ui.add_space(8.0);
    let pressed = two_buttons(ui, "Turn off", "Keep running", at_the_end);
    pressed.map(|keeps| match keeps {
        true => OnClose::KeepRunning,
        false => OnClose::TurnOff,
    })
}

/// Two buttons beside each other, at the right end in a question. Returns whether it was the
/// right one that was pressed.
fn two_buttons(ui: &mut egui::Ui, left: &str, right: &str, at_the_end: bool) -> Option<bool> {
    let layout = match at_the_end {
        true => Layout::right_to_left(Align::Center),
        false => Layout::left_to_right(Align::Center),
    };
    let order = match at_the_end {
        true => [(right, true), (left, false)],
        false => [(left, false), (right, true)],
    };
    let mut pressed = None;
    let row = egui::vec2(ui.available_width(), theme::BUTTON);
    ui.allocate_ui_with_layout(row, layout, |ui| {
        for (label, is_right) in order {
            if page_button(ui, label).clicked() {
                pressed = Some(is_right);
            }
        }
    });
    pressed
}
