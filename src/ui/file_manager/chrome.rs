use eframe::egui::{
    self, Align, Color32, FontId, Id, Painter, Pos2, Rect, Response, Role, Shape, Stroke, Ui,
    UiBuilder, WidgetInfo, pos2, vec2,
};

use crate::ui::theme::ACCENT;

pub const RADIUS: u8 = 8;

#[derive(Clone, Copy)]
pub struct Palette {
    pub surface: Color32,
    pub toolbar: Color32,
    pub field: Color32,
    pub border: Color32,
    pub line: Color32,
    pub stripe: Color32,
    pub hover: Color32,
    pub selected: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub success: Color32,
    pub error: Color32,
}

impl Palette {
    pub fn new(ui: &Ui) -> Self {
        if ui.visuals().dark_mode {
            Self {
                surface: Color32::from_rgb(30, 25, 41),
                toolbar: Color32::from_rgb(40, 34, 53),
                field: Color32::from_rgb(20, 17, 29),
                border: Color32::from_rgb(76, 64, 92),
                line: Color32::from_rgb(54, 46, 68),
                stripe: Color32::from_rgb(34, 28, 46),
                hover: Color32::from_rgb(49, 40, 65),
                selected: Color32::from_rgb(61, 46, 82),
                text: Color32::from_rgb(239, 233, 247),
                muted: Color32::from_rgb(184, 173, 202),
                accent: ACCENT,
                success: Color32::from_rgb(109, 218, 178),
                error: Color32::from_rgb(255, 142, 160),
            }
        } else {
            Self {
                surface: Color32::from_rgb(255, 253, 255),
                toolbar: Color32::from_rgb(244, 239, 249),
                field: Color32::from_rgb(255, 255, 255),
                border: Color32::from_rgb(202, 188, 218),
                line: Color32::from_rgb(230, 223, 239),
                stripe: Color32::from_rgb(249, 245, 252),
                hover: Color32::from_rgb(237, 227, 248),
                selected: Color32::from_rgb(228, 210, 245),
                text: Color32::from_rgb(37, 29, 50),
                muted: Color32::from_rgb(91, 76, 107),
                accent: Color32::from_rgb(111, 62, 154),
                success: Color32::from_rgb(25, 113, 79),
                error: Color32::from_rgb(160, 44, 72),
            }
        }
    }

    pub fn card(self, ui: &Ui, rect: Rect, highlighted: bool) {
        let border = if highlighted {
            self.accent
        } else {
            self.border
        };
        ui.painter().rect_filled(rect, RADIUS, self.surface);
        ui.painter().rect_stroke(
            rect,
            RADIUS,
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );
    }
}

pub fn child(ui: &mut Ui, rect: Rect, salt: impl std::hash::Hash + std::fmt::Debug) -> Ui {
    let mut child = ui.new_child(UiBuilder::new().id_salt(salt).max_rect(rect));
    child.set_clip_rect(ui.clip_rect().intersect(rect));
    child
}

pub fn text(ui: &Ui, rect: Rect, value: &str, size: f32, color: Color32, align: Align) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let mut job = egui::text::LayoutJob::simple(
        value.to_owned(),
        FontId::proportional(size),
        color,
        rect.width(),
    );
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let painter = ui.painter().with_clip_rect(rect);
    let galley = painter.layout_job(job);
    let x = match align {
        Align::Min => rect.left(),
        Align::Center => rect.center().x - galley.size().x / 2.0,
        Align::Max => rect.right() - galley.size().x,
    };
    painter.galley(
        pos2(x, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
}

pub fn action(
    ui: &Ui,
    rect: Rect,
    id: Id,
    label: &str,
    enabled: bool,
    palette: Palette,
) -> Response {
    let response = control(ui, rect, id, label, enabled, palette);
    text(
        ui,
        rect.shrink2(vec2(4.0, 0.0)),
        label,
        12.0,
        if enabled { palette.text } else { palette.muted },
        Align::Center,
    );
    response
}

pub fn icon_action(
    ui: &Ui,
    rect: Rect,
    id: Id,
    icon: Icon,
    label: &str,
    enabled: bool,
    palette: Palette,
) -> Response {
    let response = control(ui, rect, id, label, enabled, palette);
    icon.paint(
        ui.painter(),
        rect.center(),
        if enabled {
            palette.accent
        } else {
            palette.muted
        },
    );
    response.on_hover_text(label)
}

fn control(ui: &Ui, rect: Rect, id: Id, label: &str, enabled: bool, palette: Palette) -> Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(rect, id, sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    let active = enabled && (response.hovered() || response.has_focus());
    ui.painter().rect_filled(
        rect,
        5,
        if active {
            palette.selected
        } else {
            palette.toolbar
        },
    );
    ui.painter().rect_stroke(
        rect,
        5,
        Stroke::new(
            1.0,
            if active {
                palette.accent
            } else {
                palette.border
            },
        ),
        egui::StrokeKind::Inside,
    );
    response
}

#[derive(Clone, Copy)]
pub enum Icon {
    Folder,
    Document,
    Executable,
    Library,
    Shared,
    Json,
    Local,
    #[cfg(all(windows, feature = "android"))]
    Phone,
    Remote,
    Up,
    Right,
    Left,
    Refresh,
    ChevronDown,
    ChevronUp,
    Menu,
    Add,
    #[cfg(feature = "agent")]
    Key,
    Settings,
    Close,
    #[cfg(all(windows, feature = "remote-screen"))]
    Fullscreen,
}

impl Icon {
    pub fn file(name: &str, folder: bool, palette: Palette) -> (Self, Color32) {
        if folder {
            return (Self::Folder, palette.accent);
        }
        let extension = name.rsplit_once('.').map(|(_, ext)| ext);
        match extension.map(str::to_ascii_lowercase).as_deref() {
            Some("exe") => (Self::Executable, palette.success),
            Some("dll") => (Self::Library, palette.accent),
            Some("so") => (Self::Shared, palette.success),
            Some("json") => (Self::Json, palette.accent),
            _ => (Self::Document, palette.muted),
        }
    }

    pub fn paint(self, painter: &Painter, center: Pos2, color: Color32) {
        let origin = center - vec2(8.0, 8.0);
        let at = |(x, y)| origin + vec2(x, y);
        let stroke = Stroke::new(1.4, color);
        let path = |points: &[(f32, f32)]| {
            painter.add(Shape::line(
                points.iter().copied().map(at).collect(),
                stroke,
            ));
        };
        let box_at = |min, max| {
            painter.rect_stroke(
                Rect::from_min_max(at(min), at(max)),
                2,
                stroke,
                egui::StrokeKind::Inside,
            );
        };
        match self {
            Self::Folder => {
                path(&[
                    (1.5, 4.0),
                    (6.2, 4.0),
                    (8.2, 6.0),
                    (14.5, 6.0),
                    (14.5, 13.0),
                    (1.5, 13.0),
                    (1.5, 4.0),
                ]);
            }
            Self::Document => {
                path(&[
                    (4.0, 1.5),
                    (9.5, 1.5),
                    (13.0, 5.0),
                    (13.0, 14.5),
                    (4.0, 14.5),
                    (4.0, 1.5),
                ]);
                path(&[(9.5, 1.5), (9.5, 5.0), (13.0, 5.0)]);
                path(&[(6.0, 8.5), (11.0, 8.5)]);
                path(&[(6.0, 11.0), (11.0, 11.0)]);
            }
            Self::Executable => {
                box_at((1.5, 3.0), (14.5, 13.0));
                path(&[(6.3, 5.5), (10.5, 8.0), (6.3, 10.5), (6.3, 5.5)]);
            }
            Self::Library => {
                box_at((5.0, 2.0), (14.0, 11.0));
                path(&[
                    (3.0, 5.0),
                    (2.0, 5.0),
                    (2.0, 14.0),
                    (11.0, 14.0),
                    (11.0, 13.0),
                ]);
            }
            Self::Shared => {
                box_at((1.5, 3.0), (8.0, 9.0));
                box_at((8.0, 7.0), (14.5, 13.0));
                path(&[(5.2, 8.0), (10.8, 8.0)]);
            }
            Self::Json => {
                path(&[
                    (6.1, 2.5),
                    (4.5, 2.5),
                    (4.0, 4.0),
                    (4.0, 6.7),
                    (2.5, 8.0),
                    (4.0, 9.3),
                    (4.0, 12.0),
                    (4.5, 13.5),
                    (6.1, 13.5),
                ]);
                path(&[
                    (9.9, 2.5),
                    (11.5, 2.5),
                    (12.0, 4.0),
                    (12.0, 6.7),
                    (13.5, 8.0),
                    (12.0, 9.3),
                    (12.0, 12.0),
                    (11.5, 13.5),
                    (9.9, 13.5),
                ]);
            }
            Self::Local => {
                box_at((1.5, 2.5), (14.5, 11.0));
                path(&[(8.0, 11.0), (8.0, 14.0)]);
                path(&[(5.0, 14.0), (11.0, 14.0)]);
            }
            #[cfg(all(windows, feature = "android"))]
            Self::Phone => {
                box_at((4.0, 1.0), (12.0, 15.0));
                path(&[(7.0, 12.5), (9.0, 12.5)]);
            }
            Self::Remote => {
                box_at((2.0, 2.0), (14.0, 7.0));
                box_at((2.0, 9.0), (14.0, 14.0));
                painter.circle_filled(at((4.6, 4.5)), 0.9, color);
                painter.circle_filled(at((4.6, 11.5)), 0.9, color);
            }
            Self::Up => {
                path(&[(4.0, 7.0), (8.0, 3.0), (12.0, 7.0)]);
                path(&[(8.0, 3.0), (8.0, 13.0)]);
            }
            Self::Right => {
                path(&[(9.0, 4.0), (13.0, 8.0), (9.0, 12.0)]);
                path(&[(3.0, 8.0), (13.0, 8.0)]);
            }
            Self::Left => {
                path(&[(7.0, 4.0), (3.0, 8.0), (7.0, 12.0)]);
                path(&[(3.0, 8.0), (13.0, 8.0)]);
            }
            Self::Refresh => {
                path(&[
                    (12.6, 5.4),
                    (11.0, 3.3),
                    (8.0, 2.6),
                    (5.1, 3.4),
                    (3.0, 5.4),
                    (2.6, 8.1),
                    (3.6, 11.1),
                    (5.6, 13.0),
                    (8.4, 13.5),
                    (11.1, 12.8),
                    (13.1, 10.6),
                ]);
                path(&[(9.3, 5.7), (13.1, 5.7), (13.1, 2.1)]);
            }
            Self::ChevronDown => path(&[(4.0, 6.5), (8.0, 10.5), (12.0, 6.5)]),
            Self::ChevronUp => path(&[(4.0, 9.5), (8.0, 5.5), (12.0, 9.5)]),
            Self::Menu => {
                box_at((1.5, 2.0), (14.5, 14.0));
                path(&[(6.0, 2.0), (6.0, 14.0)]);
            }
            Self::Add => {
                path(&[(3.0, 8.0), (13.0, 8.0)]);
                path(&[(8.0, 3.0), (8.0, 13.0)]);
            }
            #[cfg(feature = "agent")]
            Self::Key => {
                painter.circle_stroke(at((5.0, 5.0)), 3.0, stroke);
                path(&[(7.3, 7.3), (13.5, 13.5), (15.0, 12.0)]);
                path(&[(10.7, 10.7), (12.3, 9.1)]);
            }
            Self::Settings => {
                for y in [4.0, 8.0, 12.0] {
                    path(&[(2.0, y), (14.0, y)]);
                    painter.circle_filled(at((if y == 8.0 { 10.5 } else { 5.5 }, y)), 2.0, color);
                }
            }
            Self::Close => {
                path(&[(4.0, 4.0), (12.0, 12.0)]);
                path(&[(12.0, 4.0), (4.0, 12.0)]);
            }
            #[cfg(all(windows, feature = "remote-screen"))]
            Self::Fullscreen => {
                path(&[(2.0, 6.0), (2.0, 2.0), (6.0, 2.0)]);
                path(&[(10.0, 2.0), (14.0, 2.0), (14.0, 6.0)]);
                path(&[(14.0, 10.0), (14.0, 14.0), (10.0, 14.0)]);
                path(&[(6.0, 14.0), (2.0, 14.0), (2.0, 10.0)]);
            }
        }
    }
}
