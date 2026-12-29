use eframe::egui::{
    self, Align, Frame, Layout, Margin, Rect, Response, Ui, WidgetInfo, pos2, vec2,
};

use crate::network::ssh_client::Status;

use super::{
    file_manager::chrome::{self, Icon, Palette},
    sidebar,
};

pub struct Card<'a> {
    pub title: &'a str,
    pub protocol: &'static str,
    pub icon: Icon,
    pub status: Status,
    pub detail: Option<&'a str>,
    pub selected: bool,
}

pub enum Action {
    Select,
    Disconnect,
}

impl Card<'_> {
    pub fn show(self, ui: &mut Ui, compact: bool) -> Option<Action> {
        self.show_with_response(ui, compact, |_| {})
    }

    pub fn show_with_response(
        self,
        ui: &mut Ui,
        compact: bool,
        on_card: impl FnOnce(&Response),
    ) -> Option<Action> {
        let palette = Palette::new(ui);
        let rect = ui.allocate_space(vec2(ui.available_width(), 44.0)).1;
        let close_size = if compact { 15.0 } else { 24.0 };
        let close = Rect::from_min_size(
            pos2(
                rect.right() - close_size - 2.0,
                rect.top() + if compact { 1.0 } else { 10.0 },
            ),
            vec2(close_size, close_size),
        );
        let response = ui.interact(rect, ui.scope_id().with("сеанс"), egui::Sense::click());
        response.widget_info(|| WidgetInfo::labeled(egui::Role::Button, true, self.title));
        palette.card(ui, rect, self.selected || response.has_focus());
        let latency = match (self.detail, self.status) {
            (Some(detail), _) => format!("{} · {detail}", self.protocol),
            (_, Status::Online(ms)) => format!("{} · {ms} мс", self.protocol),
            _ => format!("{} · {}", self.protocol, self.status.label()),
        };
        let response = response.on_hover_text(format!("{} · {latency}", self.title));
        on_card(&response);
        let dot = sidebar::color(self.status);
        if compact {
            self.icon.paint(ui.painter(), rect.center(), palette.text);
            ui.painter()
                .circle_filled(rect.min + vec2(7.0, 7.0), 3.0, dot);
        } else {
            ui.painter()
                .circle_filled(pos2(rect.left() + 11.0, rect.center().y), 3.5, dot);
            let left = rect.left() + 21.0;
            let right = close.left() - 4.0;
            chrome::text(
                ui,
                Rect::from_min_max(pos2(left, rect.top() + 3.0), pos2(right, rect.top() + 23.0)),
                self.title,
                13.0,
                palette.text,
                Align::Min,
            );
            chrome::text(
                ui,
                Rect::from_min_max(
                    pos2(left, rect.top() + 22.0),
                    pos2(right, rect.bottom() - 3.0),
                ),
                &latency,
                11.0,
                palette.muted,
                Align::Min,
            );
        }
        if self.status != Status::Offline {
            let close = chrome::icon_action(
                ui,
                close,
                ui.scope_id().with("отключить"),
                Icon::Close,
                "Отключиться",
                true,
                Palette {
                    accent: palette.error,
                    ..palette
                },
            );
            if close.clicked() {
                return Some(Action::Disconnect);
            }
        }
        response.clicked().then_some(Action::Select)
    }
}

pub fn icon_button(ui: &mut Ui, icon: Icon, label: &str, danger: bool) -> Response {
    let (id, rect) = ui.allocate_space(vec2(26.0, 26.0));
    let mut palette = Palette::new(ui);
    if danger {
        palette.accent = palette.error;
    }
    chrome::icon_action(ui, rect, id, icon, label, ui.is_enabled(), palette)
}

pub fn toolbar<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let palette = Palette::new(ui);
    egui::Panel::top("панель сеанса")
        .exact_size(36.0)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(palette.toolbar)
                .inner_margin(Margin::symmetric(8, 3)),
        )
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
            ui.spacing_mut().button_padding = vec2(7.0, 3.0);
            ui.with_layout(Layout::left_to_right(Align::Center), add)
                .inner
        })
        .inner
}
