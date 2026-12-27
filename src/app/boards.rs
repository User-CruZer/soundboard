//! The top bar: the boards' tabs, the search box and Add sounds. Also what is done to boards.

use super::controls::page_button;
use super::{App, Page, theme};
use crate::backend::Backend;
use crate::library::{BoardId, PadId};
use eframe::egui::{
    self, Align, Align2, CornerRadius, Id, Key, Layout, Rect, Role, ScrollArea, Sense, Stroke,
    TextEdit, UiBuilder, Vec2, WidgetInfo,
    scroll_area::ScrollBarVisibility,
    style::ScrollAnimation,
    text::{CCursor, CCursorRange},
};

const NAME_LENGTH: usize = 24;
const TAB: f32 = 32.0;
const SEARCH_WIDTH: f32 = 191.0;

/// A board's tab that is being typed in.
pub struct Rename {
    board: BoardId,
    text: String,
    /// It doesn't have the keyboard yet.
    fresh: bool,
}

/// What a tab or its menu was asked to do.
enum Asked {
    Open(BoardId),
    New,
    Rename(BoardId),
    Move(BoardId, usize),
    Delete(BoardId),
}

impl<B: Backend> App<B> {
    pub(super) fn top_bar(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::NONE.fill(theme::CASE);
        egui::Panel::top("tools")
            .exact_size(theme::BUTTON + 21.0)
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                let all = ui.max_rect();
                ui.painter()
                    .hline(all.x_range(), all.bottom() - 0.5, (1.0, theme::LINE));
                let row = Rect::from_min_max(
                    all.min + Vec2::new(12.0, 10.0),
                    egui::pos2(all.right() - 12.0, all.top() + 10.0 + theme::BUTTON),
                );
                let add_width = theme::width_of(ui, "Add sounds", theme::regular(15.0)) + 26.0;
                let gear =
                    Rect::from_min_max(egui::pos2(row.right() - theme::BUTTON, row.top()), row.max);
                let add = Rect::from_min_size(
                    egui::pos2(gear.left() - 8.0 - add_width, row.top()),
                    Vec2::new(add_width, theme::BUTTON),
                );
                let search = Rect::from_min_size(
                    egui::pos2(add.left() - 8.0 - SEARCH_WIDTH, row.top()),
                    Vec2::new(SEARCH_WIDTH, theme::BUTTON),
                );
                let tabs =
                    Rect::from_min_max(row.min, egui::pos2(search.left() - 8.0, row.bottom()));

                ui.scope_builder(UiBuilder::new().max_rect(tabs), |ui| self.tabs(ui));
                ui.scope_builder(UiBuilder::new().max_rect(search), |ui| self.search_box(ui));
                ui.scope_builder(UiBuilder::new().max_rect(add), |ui| {
                    if theme::button(ui, "Add sounds", None, add_width).clicked() {
                        self.choose_files(None);
                    }
                });
                if gear_button(ui, gear).clicked() {
                    self.open_settings_page();
                }
            });
    }

    /// The top bar of a page: what it is on the left, and the way out on the right.
    pub(super) fn page_bar(&mut self, ui: &mut egui::Ui) {
        let in_setup = matches!(self.page, Some(Page::Setup(_)));
        let (title, button) = match in_setup {
            true => ("Set up the soundboard", "Skip setup"),
            false => ("Settings", "Done"),
        };
        let frame = egui::Frame::NONE.fill(theme::CASE);
        egui::Panel::top("tools")
            .exact_size(theme::BUTTON + 21.0)
            .frame(frame)
            .show_separator_line(false)
            .show(ui, |ui| {
                let all = ui.max_rect();
                ui.painter()
                    .hline(all.x_range(), all.bottom() - 0.5, (1.0, theme::LINE));
                let row = Rect::from_min_max(
                    all.min + Vec2::new(12.0, 10.0),
                    egui::pos2(all.right() - 12.0, all.top() + 10.0 + theme::BUTTON),
                );
                let text = egui::RichText::new(title).font(theme::medium(ui, 18.0));
                let left = Layout::left_to_right(Align::Center);
                ui.scope_builder(UiBuilder::new().max_rect(row).layout(left), |ui| {
                    ui.add_space(12.0);
                    ui.label(text);
                });
                let right = Layout::right_to_left(Align::Center);
                ui.scope_builder(UiBuilder::new().max_rect(row).layout(right), |ui| {
                    if page_button(ui, button).clicked() {
                        match in_setup {
                            true => self.finish_setup(),
                            false => self.close_page(),
                        }
                    }
                });
            });
    }

    fn tabs(&mut self, ui: &mut egui::Ui) {
        let playing = self.backend.playing();
        let mut asked = None;
        let mut renamed = None;
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            // `+` stays where it can be seen, so the tabs get what it leaves over.
            let room = (ui.available_width() - tab_width(ui, "+") - 2.0).max(0.0);
            let open = self.library.boards.iter().position(|b| b.id == self.open);
            let now = open.map(|index| (self.open, index, room));
            let bring_open = self.shown_tab != now;
            self.shown_tab = now;
            // An ordinary wheel moves them too. egui reads this from the `Ui` around the area.
            ui.style_mut().always_scroll_the_only_direction = true;
            ScrollArea::horizontal()
                .max_width(room)
                .auto_shrink([true, false])
                .scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let count = self.library.boards.len();
                        for (index, board) in self.library.boards.iter().enumerate() {
                            if let Some(rename) = &mut self.renaming
                                && rename.board == board.id
                            {
                                renamed = name_field(ui, rename);
                                continue;
                            }
                            let selected = board.id == self.open && self.search.trim().is_empty();
                            let response = tab(ui, &board.name, selected);
                            if bring_open && board.id == self.open {
                                bring_into_view(ui, response.rect);
                            }
                            let busy = |id: PadId| playing.iter().any(|p| p.pad == id);
                            if board.pads.iter().any(|pad| busy(pad.id)) {
                                let dot = response.rect.right_top() + Vec2::new(-6.5, 8.5);
                                ui.painter().circle_filled(dot, 2.5, theme::LIVE);
                            }
                            if response.clicked() {
                                asked = Some(Asked::Open(board.id));
                            }
                            response.context_menu(|ui| {
                                ui.set_min_width(130.0);
                                ui.spacing_mut().button_padding = Vec2::new(10.0, 6.0);
                                ui.spacing_mut().item_spacing.y = 2.0;
                                let mut item = |ui: &mut egui::Ui, on: bool, text, what| {
                                    if ui.add_enabled(on, egui::Button::new(text)).clicked() {
                                        asked = Some(what);
                                        ui.close();
                                    }
                                };
                                item(ui, true, "Rename", Asked::Rename(board.id));
                                let left = Asked::Move(board.id, index.saturating_sub(1));
                                item(ui, index > 0, "Move left", left);
                                let right = Asked::Move(board.id, index + 1);
                                item(ui, index + 1 < count, "Move right", right);
                                // The last board stays.
                                if count > 1 {
                                    item(ui, true, "Delete board", Asked::Delete(board.id));
                                }
                            });
                        }
                    });
                });
            if tab(ui, "+", false).clicked() {
                asked = Some(Asked::New);
            }
        });

        if let Some(keep) = renamed {
            self.finish_renaming(keep);
        }
        match asked {
            Some(Asked::Open(board)) => {
                self.open = board;
                self.shown_tab = None;
                self.search.clear();
            }
            Some(Asked::New) => {
                self.open = self.library.add_board("New board");
                self.search.clear();
                self.start_renaming(self.open);
            }
            Some(Asked::Rename(board)) => self.start_renaming(board),
            Some(Asked::Move(board, to)) => {
                self.library.move_board(board, to);
                self.shown_tab = None;
            }
            Some(Asked::Delete(board)) => {
                let empty = self
                    .library
                    .boards
                    .iter()
                    .any(|other| other.id == board && other.pads.is_empty());
                if empty {
                    self.delete_board(board);
                } else {
                    self.deleting = Some(board);
                }
            }
            None => {}
        }
    }

    fn start_renaming(&mut self, board: BoardId) {
        if let Some(found) = self.library.boards.iter().find(|other| other.id == board) {
            self.renaming = Some(Rename {
                board,
                text: found.name.clone(),
                fresh: true,
            });
        }
    }

    /// Takes the name that was typed, if it is to be kept and there is one.
    pub(super) fn finish_renaming(&mut self, keep: bool) {
        if let Some(rename) = self.renaming.take() {
            let name = rename.text.trim();
            if keep && !name.is_empty() {
                self.library.rename_board(rename.board, name);
            }
            self.shown_tab = None;
        }
    }

    fn search_box(&mut self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        let id = Id::unique("search");
        let edge = if ui.memory(|memory| memory.has_focus(id)) {
            theme::INK2
        } else {
            theme::LINE
        };
        theme::card(ui, rect, theme::WELL, edge, theme::RADIUS);
        let glass = rect.left_center() + Vec2::new(17.0, -1.0);
        let stroke = Stroke::new(1.6, theme::INK2);
        ui.painter().circle_stroke(glass, 4.5, stroke);
        let handle = [glass + Vec2::splat(3.3), glass + Vec2::splat(7.0)];
        ui.painter().line_segment(handle, stroke);

        let inside = Rect::from_min_max(
            rect.min + Vec2::new(31.0, 0.0),
            rect.max - Vec2::new(8.0, 0.0),
        );
        let edit = TextEdit::singleline(&mut self.search)
            .id(id)
            .frame(egui::Frame::NONE)
            .margin(egui::Margin::ZERO)
            .font(theme::regular(15.0))
            .hint_text(egui::RichText::new("Search sounds").color(theme::INK2))
            .desired_width(inside.width())
            .min_size(inside.size())
            .align(egui::Align2::LEFT_CENTER);
        let response = ui.put(inside, edit);
        ui.ctx()
            .accesskit_node_builder(response.id, |node| node.set_label("Search sounds"));

        // Enter plays the first one found, and the box keeps the keyboard.
        if response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter)) {
            let text = self.search.trim();
            if !text.is_empty()
                && let Some(first) = self.library.search(text).first().copied()
            {
                self.press(first);
            }
            response.request_focus();
        }
    }

    pub(super) fn delete_question(&mut self, ctx: &egui::Context) {
        let Some(id) = self.deleting else {
            return;
        };
        let Some(board) = self.library.boards.iter().find(|board| board.id == id) else {
            self.deleting = None;
            return;
        };
        let sounds = match board.pads.len() {
            1 => "1 sound".to_string(),
            count => format!("{count} sounds"),
        };
        let question = format!("Delete {} and its {sounds}?", board.name);
        let mut delete = None;
        let frame = egui::Frame::popup(&ctx.global_style()).inner_margin(16);
        let id_of_modal = Id::unique("delete board");
        let modal = egui::Modal::new(id_of_modal).frame(frame).show(ctx, |ui| {
            ui.set_width(300.0);
            ui.label(egui::RichText::new(question).font(theme::medium(ui, 17.0)));
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.set_height(theme::BUTTON);
                if theme::button(ui, "Delete", None, 90.0).clicked() {
                    delete = Some(true);
                }
                if theme::button(ui, "Keep", None, 90.0).clicked() {
                    delete = Some(false);
                }
            });
        });
        if delete == Some(true) {
            self.delete_board(id);
        }
        if delete.is_some() || modal.should_close() {
            self.deleting = None;
        }
    }

    /// Stops the board's sounds, and deletes the app's copies of them.
    fn delete_board(&mut self, id: BoardId) {
        let index = self.library.boards.iter().position(|board| board.id == id);
        let (Some(index), Some(board)) = (index, self.library.remove_board(id)) else {
            return;
        };
        for pad in board.pads {
            self.forget(pad.id);
            self.doomed.push(pad.file);
        }
        if self.open == id {
            let next = index.min(self.library.boards.len() - 1);
            self.open = self.library.boards[next].id;
        }
        // At once, because the copies may only go when this is on the disk.
        self.take_changes();
        self.registered = None;
        self.save();
    }
}

/// The button that opens the settings, with a gear drawn like the magnifier.
fn gear_button(ui: &egui::Ui, rect: Rect) -> egui::Response {
    let response = ui.interact(rect, Id::unique("gear"), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Settings"));
    let color = if response.hovered() {
        theme::INK
    } else {
        theme::INK2
    };
    let centre = rect.center();
    let painter = ui.painter();
    painter.circle_stroke(centre, 6.0, Stroke::new(1.6, color));
    painter.circle_stroke(centre, 2.2, Stroke::new(1.6, color));
    for tooth in 0..8 {
        let way = Vec2::angled(tooth as f32 * std::f32::consts::TAU / 8.0);
        let line = [centre + way * 6.0, centre + way * 9.0];
        painter.line_segment(line, Stroke::new(2.4, color));
    }
    theme::focus_ring(ui, &response, rect, theme::RADIUS);
    response
}

fn tab_width(ui: &egui::Ui, name: &str) -> f32 {
    theme::width_of(ui, name, theme::regular(15.0)) + 24.0
}

/// Scrolls the tabs so that this one shows, clear of the fade at a cut-off edge.
fn bring_into_view(ui: &egui::Ui, tab: Rect) {
    let fade = ui.spacing().scroll.fade.size;
    let with_room = tab.expand2(Vec2::new(fade, 0.0));
    ui.scroll_to_rect_animation(with_room, None, ScrollAnimation::none());
}

fn tab(ui: &mut egui::Ui, name: &str, selected: bool) -> egui::Response {
    let width = tab_width(ui, name);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, TAB), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
    if selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme::RADIUS), theme::PAD);
    }
    let color = if selected || response.hovered() {
        theme::INK
    } else {
        theme::INK2
    };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        name,
        theme::regular(15.0),
        color,
    );
    theme::focus_ring(ui, &response, rect, theme::RADIUS);
    response
}

/// The box to type a board's name in. Once it is done with: whether to keep what was typed.
fn name_field(ui: &mut egui::Ui, rename: &mut Rename) -> Option<bool> {
    // Room for the margins and the cursor, or the start of the name scrolls out of sight.
    let width = theme::width_of(ui, &rename.text, theme::regular(15.0)).max(70.0) + 26.0;
    let output = TextEdit::singleline(&mut rename.text)
        .id(Id::unique("board name"))
        .char_limit(NAME_LENGTH)
        .font(theme::regular(15.0))
        .margin(egui::Margin::symmetric(8, 6))
        .desired_width(width)
        .show(ui);
    let response = output.response.response;
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_label("Board name"));
    if rename.fresh {
        response.request_focus();
        if response.has_focus() {
            // All of it is selected, so that typing replaces it.
            let mut state = output.state;
            let all = CCursorRange::two(CCursor::new(0), CCursor::new(rename.text.chars().count()));
            state.cursor.set_char_range(Some(all));
            state.store(ui.ctx(), response.id);
            bring_into_view(ui, response.rect);
            rename.fresh = false;
        }
        return None;
    }
    // Enter and clicking elsewhere keep the name, Escape drops the change.
    let dropped = ui.input(|input| input.key_pressed(Key::Escape));
    response.lost_focus().then_some(!dropped)
}
