//! The colours and fonts, and the few shapes that several parts draw.

use crate::library::PadColor;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Rect,
    Response, Role, Sense, Stroke, StrokeKind, TextStyle, Ui, Vec2, WidgetInfo,
};
use std::sync::Arc;

pub const CASE: Color32 = Color32::from_rgb(0x1C, 0x1F, 0x1E);
pub const PANEL: Color32 = Color32::from_rgb(0x23, 0x27, 0x26);
pub const PAD: Color32 = Color32::from_rgb(0x2B, 0x30, 0x2E);
pub const EDGE: Color32 = Color32::from_rgb(0x3A, 0x40, 0x3D);
pub const EDGE_HOVER: Color32 = Color32::from_rgb(0x6A, 0x72, 0x6D);
pub const LINE: Color32 = Color32::from_rgb(0x31, 0x36, 0x34);
pub const WELL: Color32 = Color32::from_rgb(0x10, 0x12, 0x11);
pub const INK: Color32 = Color32::from_rgb(0xEC, 0xEE, 0xE9);
pub const INK2: Color32 = Color32::from_rgb(0xAA, 0xB1, 0xAB);
/// Text on a lit pad.
pub const LIT: Color32 = Color32::from_rgb(0x15, 0x12, 0x0E);
pub const LIVE: Color32 = Color32::from_rgb(0x74, 0xD2, 0x96);
pub const WARM: Color32 = Color32::from_rgb(0xF2, 0xAE, 0x3D);
pub const STOP: Color32 = Color32::from_rgb(0xF0, 0x68, 0x4F);
pub const THUMB: Color32 = Color32::from_rgb(0xD3, 0xD8, 0xD1);
/// A meter's segment that is off.
pub const UNLIT: Color32 = Color32::from_rgb(0x36, 0x3D, 0x39);

/// The height of buttons, tabs aside.
pub const BUTTON: f32 = 34.0;
pub const RADIUS: u8 = 5;

pub fn pad_color(color: PadColor) -> Color32 {
    let [r, g, b] = match color {
        PadColor::Tomato => [0xF0, 0x68, 0x4F],
        PadColor::Amber => [0xF2, 0xAE, 0x3D],
        PadColor::Lime => [0xB7, 0xCF, 0x55],
        PadColor::Mint => [0x5C, 0xC8, 0xA0],
        PadColor::Sky => [0x62, 0xB8, 0xE4],
        PadColor::Iris => [0x9B, 0xA0, 0xF5],
        PadColor::Rose => [0xEC, 0x8B, 0xB8],
        PadColor::Sand => [0xDC, 0xCB, 0xA8],
    };
    Color32::from_rgb(r, g, b)
}

fn medium_family() -> FontFamily {
    FontFamily::Name("medium".into())
}

/// Barlow Semi Condensed in the regular weight.
pub fn regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

/// The medium weight, for names and headings.
pub fn medium(ui: &Ui, size: f32) -> FontId {
    let family = medium_family();
    // The fonts arrive with the second frame at the latest.
    let there = ui.fonts_mut(|fonts| fonts.definitions().families.contains_key(&family));
    if there {
        FontId::new(size, family)
    } else {
        regular(size)
    }
}

fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let files: [(&str, &[u8]); 2] = [
        (
            "barlow",
            include_bytes!("../../assets/fonts/BarlowSemiCondensed-Regular.ttf"),
        ),
        (
            "barlow-medium",
            include_bytes!("../../assets/fonts/BarlowSemiCondensed-Medium.ttf"),
        ),
    ];
    for (name, bytes) in files {
        let data = Arc::new(FontData::from_static(bytes));
        fonts.font_data.insert(name.into(), data);
    }
    // egui's own fonts stay behind ours, for the signs that Barlow doesn't have.
    let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
    let mut medium = proportional.clone();
    proportional.insert(0, "barlow".into());
    medium.insert(0, "barlow".into());
    medium.insert(0, "barlow-medium".into());
    fonts.families.insert(medium_family(), medium);
    fonts
}

/// Gives the context the app's look. The window is always dark.
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    ctx.set_theme(egui::Theme::Dark);
    // A pad plays when the button is let go, however long it was held. Only moving drags.
    ctx.options_mut(|options| options.input_options.max_click_duration = f64::INFINITY);
    ctx.all_styles_mut(|style| {
        for (kind, size) in [
            (TextStyle::Body, 15.0),
            (TextStyle::Button, 15.0),
            (TextStyle::Small, 13.0),
        ] {
            style.text_styles.insert(kind, regular(size));
        }
        style.interaction.selectable_labels = false;
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        let visuals = &mut style.visuals;
        visuals.panel_fill = CASE;
        visuals.window_fill = PANEL;
        visuals.window_stroke = Stroke::new(1.0, EDGE);
        visuals.extreme_bg_color = WELL;
        visuals.selection.bg_fill = EDGE_HOVER;
        visuals.selection.stroke = Stroke::new(1.0, INK);
        let widgets = &mut visuals.widgets;
        widgets.noninteractive.fg_stroke.color = INK;
        widgets.noninteractive.bg_stroke.color = LINE;
        for (widget, edge) in [
            (&mut widgets.inactive, EDGE),
            (&mut widgets.hovered, EDGE_HOVER),
            (&mut widgets.active, EDGE_HOVER),
            (&mut widgets.open, EDGE_HOVER),
        ] {
            widget.bg_fill = PAD;
            widget.weak_bg_fill = PAD;
            widget.bg_stroke = Stroke::new(1.0, edge);
            widget.fg_stroke.color = INK;
            widget.corner_radius = CornerRadius::same(RADIUS);
        }
    });
}

/// The ring around whatever the keyboard is at. What the keyboard moves to is scrolled into
/// sight.
pub fn focus_ring(ui: &Ui, response: &Response, rect: Rect, radius: u8) {
    if response.gained_focus() {
        ui.scroll_to_rect(rect, None);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect.expand(2.0),
            CornerRadius::same(radius + 2),
            Stroke::new(2.0, INK),
            StrokeKind::Outside,
        );
    }
}

/// The box of a button or a pad.
pub fn card(ui: &Ui, rect: Rect, fill: Color32, edge: Color32, radius: u8) {
    ui.painter().rect(
        rect,
        CornerRadius::same(radius),
        fill,
        Stroke::new(1.0, edge),
        StrokeKind::Inside,
    );
}

/// How wide a text is in one line.
pub fn width_of(ui: &Ui, text: &str, font: FontId) -> f32 {
    let galley = ui.painter().layout_no_wrap(text.into(), font, INK);
    galley.size().x
}

/// The hotkey of a pad or a button, as it shows there.
#[derive(Default)]
pub struct Key {
    /// Empty without a hotkey.
    pub label: String,
    /// It doesn't work, for example because another program has it.
    pub is_dead: bool,
}

impl Key {
    /// The name of the pad or the button for a screen reader. On the screen it's only `name`,
    /// and the ink shows whether the hotkey works.
    pub fn full_name(&self, name: &str) -> String {
        match self.is_dead {
            true => format!("{name}, its hotkey {} doesn't work", self.label),
            false => name.into(),
        }
    }

    /// The colour of the hotkey, which is `ink` if it works. A dead one is fainter, but one can
    /// still read it.
    pub fn ink(&self, ink: Color32) -> Color32 {
        match self.is_dead {
            true => ink.gamma_multiply(0.72),
            false => ink,
        }
    }
}

/// A button. With a `key` the text is on the left and the key on the right, without one the text
/// is in the middle.
pub fn button(ui: &mut Ui, label: &str, key: Option<&Key>, width: f32) -> Response {
    any_button(ui, label, key, width, None)
}

/// A button that stays on until it is pressed again. While it is on, it is red.
pub fn toggle(ui: &mut Ui, label: &str, key: Option<&Key>, width: f32, on: bool) -> Response {
    any_button(ui, label, key, width, Some(on))
}

fn any_button(
    ui: &mut Ui,
    label: &str,
    key: Option<&Key>,
    width: f32,
    on: Option<bool>,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, BUTTON), Sense::click());
    let enabled = ui.is_enabled();
    let name = key.map_or(label.into(), |key| key.full_name(label));
    response.widget_info(|| match on {
        Some(on) => WidgetInfo::selected(Role::Button, enabled, on, &name),
        None => WidgetInfo::labeled(Role::Button, enabled, &name),
    });
    let edge = if response.hovered() { EDGE_HOVER } else { EDGE };
    let (fill, edge, text_color, key_color) = if on == Some(true) {
        (STOP, STOP, LIT, LIT)
    } else {
        (PAD, edge, INK, INK2)
    };
    card(ui, rect, fill, edge, RADIUS);
    focus_ring(ui, &response, rect, RADIUS);
    let painter = ui.painter();
    match key {
        Some(key) => {
            let inside = rect.shrink2(Vec2::new(12.0, 0.0));
            painter.text(
                inside.left_center(),
                Align2::LEFT_CENTER,
                label,
                regular(15.0),
                text_color,
            );
            painter.text(
                inside.right_center(),
                Align2::RIGHT_CENTER,
                &key.label,
                regular(13.0),
                key.ink(key_color),
            );
        }
        None => {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                label,
                regular(15.0),
                text_color,
            );
        }
    }
    response
}
