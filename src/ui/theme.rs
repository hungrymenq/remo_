use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin, RichText, Stroke,
    TextStyle,
};

pub const ACCENT: Color32 = Color32::from_rgb(201, 167, 235);

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let name = "Noto Sans Bold".to_owned();
    fonts.font_data.insert(
        name.clone(),
        FontData::from_static(include_bytes!("../../assets/NotoSans-Bold.ttf")).into(),
    );
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, name);
    ctx.set_fonts(fonts);
}

pub fn apply(ctx: &egui::Context, light: bool) {
    let mode = if light {
        egui::Theme::Light
    } else {
        egui::Theme::Dark
    };
    ctx.set_theme(mode);
    ctx.style_mut_of(mode, |style| {
        let visuals = &mut style.visuals;
        visuals.panel_fill = if light {
            Color32::from_rgb(246, 243, 250)
        } else {
            Color32::from_rgb(21, 17, 30)
        };
        visuals.window_fill = if light {
            Color32::WHITE
        } else {
            Color32::from_rgb(31, 25, 43)
        };
        visuals.extreme_bg_color = if light {
            Color32::from_rgb(236, 230, 244)
        } else {
            Color32::from_rgb(17, 13, 24)
        };
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke = Stroke::new(1.0, Color32::from_rgb(35, 24, 50));
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
        for (kind, size) in [
            (TextStyle::Body, 15.0),
            (TextStyle::Button, 15.0),
            (TextStyle::Heading, 24.0),
            (TextStyle::Small, 13.0),
        ] {
            style.text_styles.insert(kind, FontId::proportional(size));
        }
        style.spacing.item_spacing = egui::vec2(9.0, 8.0);
        style.spacing.button_padding = egui::vec2(13.0, 7.0);
    });
}

pub fn card(ui: &egui::Ui) -> Frame {
    Frame::new()
        .fill(ui.visuals().window_fill())
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(14)
        .inner_margin(Margin::same(20))
}

pub fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::from_rgb(35, 24, 50))).fill(ACCENT)
}
