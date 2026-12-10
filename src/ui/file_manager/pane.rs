use std::{collections::BTreeSet, hash::Hash, path::PathBuf, time::SystemTime};

use eframe::egui::{self, Align, Rect, Response, Ui, pos2, vec2};
use russh_sftp::protocol::SftpString;
use time::{OffsetDateTime, macros::format_description};

use super::{
    Dragged,
    chrome::{self, Icon, Palette},
    format_size,
};
use crate::network::files::{Command, Entry};

const ROW: f32 = 29.0;
const HEADER: f32 = 27.0;
const GUTTER: f32 = 9.0;

pub trait Location: Clone + Hash + Ord + std::fmt::Debug + Send + Sync + 'static {
    const TITLE: &'static str;
    const ICON: Icon;
    const ACTION: &'static str;
    const TRANSFER: Icon;

    fn display(&self) -> String;
    fn parent(&self) -> Option<Self>;
    fn from_text(text: &str) -> Self;
    fn command(self) -> Command;
    fn drag(paths: Vec<Self>) -> Dragged;
    fn accepts(drag: &Dragged) -> bool;
}

impl Location for PathBuf {
    const TITLE: &'static str = "На компьютере";
    const ICON: Icon = Icon::Local;
    const ACTION: &'static str = "Отправить";
    const TRANSFER: Icon = Icon::Right;

    fn display(&self) -> String {
        let path = self.to_string_lossy();
        #[cfg(windows)]
        {
            if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
                return format!(r"\\{share}");
            }
            if let Some(drive) = path.strip_prefix(r"\\?\")
                && drive.as_bytes().get(1) == Some(&b':')
            {
                return drive.to_owned();
            }
        }
        path.into_owned()
    }

    fn parent(&self) -> Option<Self> {
        self.as_path().parent().map(std::path::Path::to_owned)
    }
    fn from_text(text: &str) -> Self {
        Self::from(text)
    }
    fn command(self) -> Command {
        Command::Local(self)
    }
    fn drag(paths: Vec<Self>) -> Dragged {
        Dragged::Local(paths)
    }
    fn accepts(drag: &Dragged) -> bool {
        matches!(drag, Dragged::Remote(_))
    }
}

impl Location for SftpString {
    const TITLE: &'static str = "На сервере";
    const ICON: Icon = Icon::Remote;
    const ACTION: &'static str = "Скачать";
    const TRANSFER: Icon = Icon::Left;

    fn display(&self) -> String {
        self.to_string_lossy().into_owned()
    }
    fn parent(&self) -> Option<Self> {
        let path = self.as_bytes();
        let at_root =
            path == b"/" || matches!(path, [drive, b':', b'/'] if drive.is_ascii_alphabetic());
        (!at_root).then(|| self.join(".."))
    }
    fn from_text(text: &str) -> Self {
        text.into()
    }
    fn command(self) -> Command {
        Command::Remote(self)
    }
    fn drag(paths: Vec<Self>) -> Dragged {
        Dragged::Remote(paths)
    }
    fn accepts(drag: &Dragged) -> bool {
        matches!(drag, Dragged::Local(_))
    }
}

pub enum Action<P> {
    Navigate(P),
    Transfer(Dragged),
}

pub struct Pane<P> {
    pub current: P,
    pub pending: bool,
    address: String,
    rows: Vec<Entry<P>>,
    checked: BTreeSet<P>,
    selectable: usize,
    listed: bool,
    error: Option<String>,
}

impl<P: Location> Pane<P> {
    pub fn new(path: P) -> Self {
        Self {
            address: path.display(),
            current: path,
            pending: false,
            rows: Vec::new(),
            checked: BTreeSet::new(),
            selectable: 0,
            listed: false,
            error: None,
        }
    }

    pub fn replace(&mut self, path: P, rows: Vec<Entry<P>>) {
        if self.current == path {
            let files: BTreeSet<_> = rows
                .iter()
                .filter(|entry| entry.regular)
                .map(|entry| &entry.path)
                .collect();
            self.checked.retain(|path| files.contains(path));
        } else {
            self.checked.clear();
        }
        self.selectable = rows.iter().filter(|entry| entry.regular).count();
        self.address = path.display();
        self.current = path;
        self.rows = rows;
        self.pending = false;
        self.listed = true;
        self.error = None;
    }

    pub fn ready(&self) -> bool {
        self.listed && !self.pending && self.error.is_none()
    }

    pub fn failed(&mut self, error: String) {
        self.pending = false;
        self.error = Some(error);
    }

    fn selected(&self) -> Vec<P> {
        self.rows
            .iter()
            .filter(|entry| entry.regular && self.checked.contains(&entry.path))
            .map(|entry| entry.path.clone())
            .collect()
    }

    pub fn show(
        &mut self,
        parent: &mut Ui,
        rect: Rect,
        enabled: bool,
        palette: Palette,
    ) -> Option<Action<P>> {
        let mut ui = chrome::child(parent, rect, P::TITLE);
        let available = enabled && !self.pending;
        let id = ui.scope_id();
        let zone = ui.interact(rect, id.with("приём файлов"), egui::Sense::hover());
        let accepting = available
            && egui::DragAndDrop::payload::<Dragged>(ui.ctx())
                .is_some_and(|payload| P::accepts(&payload));
        palette.card(&ui, rect, accepting && zone.contains_pointer());

        let padded = rect.shrink2(vec2(GUTTER, 0.0));
        let heading = strip(padded, rect.top() + 5.0, 29.0);
        let action = self.header(&ui, heading, available, palette);
        let nav = strip(padded, heading.bottom() + 4.0, 29.0);
        let navigation = self.navigation(&mut ui, nav, enabled, palette);
        let mut table_top = nav.bottom() + 8.0;
        if let Some(error) = &self.error {
            let notice = strip(padded, table_top - 2.0, 22.0);
            chrome::text(&ui, notice, error, 11.5, palette.error, Align::Min);
            ui.interact(notice, id.with("ошибка каталога"), egui::Sense::hover())
                .on_hover_text(error);
            table_top = notice.bottom();
        }
        let table = Rect::from_min_max(
            pos2(padded.left(), table_top),
            pos2(padded.right(), rect.bottom() - 5.0),
        );
        let list = self.table(&mut ui, table, available, palette);
        let drop = if accepting {
            zone.dnd_release_payload::<Dragged>()
                .map(|payload| Action::Transfer((*payload).clone()))
        } else {
            None
        };
        drop.or(navigation).or(action).or(list)
    }

    fn header(&self, ui: &Ui, rect: Rect, available: bool, palette: Palette) -> Option<Action<P>> {
        P::ICON.paint(
            ui.painter(),
            pos2(rect.left() + 9.0, rect.center().y),
            palette.accent,
        );
        let mut label = rect;
        label.min.x += 23.0;
        let count = self.checked.len();
        if count > 0 {
            let button = Rect::from_min_max(
                pos2(rect.right() - 116.0, rect.top() + 1.0),
                rect.right_bottom(),
            );
            label.max.x = button.left() - 6.0;
            let caption = format!("{} ({count})", P::ACTION);
            let transfer = chrome::action(
                ui,
                button,
                ui.scope_id().with("выбранные файлы"),
                &caption,
                available,
                palette,
            );
            chrome::text(ui, label, P::TITLE, 14.0, palette.text, Align::Min);
            return transfer
                .clicked()
                .then(|| Action::Transfer(P::drag(self.selected())));
        }
        chrome::text(ui, label, P::TITLE, 14.0, palette.text, Align::Min);
        None
    }

    fn navigation(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        enabled: bool,
        palette: Palette,
    ) -> Option<Action<P>> {
        let id = ui.scope_id();
        let available = enabled && !self.pending;
        let up = Rect::from_min_size(rect.min, vec2(28.0, rect.height()));
        let go = Rect::from_min_max(pos2(rect.right() - 64.0, rect.top()), rect.right_bottom());
        let renew = Rect::from_min_size(
            pos2(go.left() - 33.0, rect.top()),
            vec2(28.0, rect.height()),
        );
        let field = Rect::from_min_max(
            pos2(up.right() + 5.0, rect.top()),
            pos2(renew.left() - 5.0, rect.bottom()),
        );
        let parent = self.current.parent();
        let upward = chrome::icon_action(
            ui,
            up,
            id.with("родительский каталог"),
            Icon::Up,
            "На уровень выше",
            available && parent.is_some(),
            palette,
        );
        let refresh = chrome::icon_action(
            ui,
            renew,
            id.with("обновить каталог"),
            Icon::Refresh,
            "Обновить список",
            available,
            palette,
        );
        let forward = chrome::action(
            ui,
            go,
            id.with("перейти"),
            "Перейти",
            available && !self.address.trim().is_empty(),
            palette,
        );

        let mut edit_ui = chrome::child(ui, field, "редактор пути");
        edit_ui.visuals_mut().extreme_bg_color = palette.field;
        let input = egui::TextEdit::singleline(&mut self.address)
            .id(id.with("путь"))
            .margin(egui::Margin::symmetric(6, 5))
            .font(egui::FontId::proportional(12.0))
            .text_color(palette.text)
            .desired_width((field.width() - 14.0).max(0.0))
            .clip_text(true)
            .hint_text("Путь к папке");
        let field_response = edit_ui.add_enabled(available, input);
        if self.pending {
            field_response.clone().on_hover_text("Открываю папку");
        } else {
            field_response.clone().on_hover_text(self.current.display());
        }
        if upward.clicked() {
            return parent.map(Action::Navigate);
        }
        if refresh.clicked() {
            return Some(Action::Navigate(self.current.clone()));
        }
        let entered =
            field_response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        if available && (forward.clicked() || entered) && !self.address.trim().is_empty() {
            let target = if self.address == self.current.display() {
                self.current.clone()
            } else {
                P::from_text(&self.address)
            };
            return Some(Action::Navigate(target));
        }
        None
    }

    fn table(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        available: bool,
        palette: Palette,
    ) -> Option<Action<P>> {
        if rect.height() <= HEADER {
            return None;
        }
        let header = strip(rect, rect.top(), HEADER);
        let body = Rect::from_min_max(pos2(rect.left(), header.bottom()), rect.right_bottom());
        let columns = Columns::for_width(rect.width());
        ui.painter().rect_filled(header, 4, palette.toolbar);
        let header_cells = columns.in_row(header);
        let all = self.selectable > 0 && self.selectable == self.checked.len();
        let mixed = !all && !self.checked.is_empty();
        if checkbox(
            ui,
            header_cells.check,
            ui.scope_id().with("выбрать файлы"),
            all,
            mixed,
            available && self.selectable > 0,
            palette,
        )
        .clicked()
        {
            if all {
                self.checked.clear();
            } else {
                self.checked.extend(
                    self.rows
                        .iter()
                        .filter(|entry| entry.regular)
                        .map(|entry| entry.path.clone()),
                );
            }
        }
        chrome::text(
            ui,
            header_cells.name,
            "Имя",
            11.5,
            palette.muted,
            Align::Min,
        );
        chrome::text(
            ui,
            header_cells.size,
            "Размер",
            11.5,
            palette.muted,
            Align::Max,
        );
        if let Some(date) = header_cells.date {
            let label = if columns.long_date {
                "Изменён (UTC)"
            } else {
                "Изменён"
            };
            chrome::text(ui, date, label, 11.5, palette.muted, Align::Min);
        }
        ui.painter().hline(
            header.x_range(),
            header.bottom(),
            egui::Stroke::new(1.0, palette.line),
        );

        let mut list = chrome::child(ui, body, "строки файлов");
        list.spacing_mut().item_spacing.y = 0.0;
        if self.rows.is_empty() {
            let status = if self.pending {
                "Загрузка…"
            } else if self.error.is_some() {
                "Список недоступен"
            } else {
                "Папка пуста"
            };
            chrome::text(
                &list,
                strip(body, body.top() + 6.0, 26.0),
                status,
                12.0,
                palette.muted,
                Align::Center,
            );
            return None;
        }
        let mut action = None;
        egui::ScrollArea::vertical()
            .id_salt("прокрутка каталога")
            .max_height(body.height())
            .auto_shrink([false, false])
            .show_rows(&mut list, ROW, self.rows.len(), |ui, range| {
                for index in range {
                    let (row, _) =
                        ui.allocate_exact_size(vec2(body.width(), ROW), egui::Sense::hover());
                    if let Some(result) = self.row(ui, row, index, columns, available, palette) {
                        action = Some(result);
                    }
                }
            });
        action
    }

    fn row(
        &mut self,
        ui: &Ui,
        rect: Rect,
        index: usize,
        columns: Columns,
        available: bool,
        palette: Palette,
    ) -> Option<Action<P>> {
        let entry = &self.rows[index];
        let id = ui.scope_id().with(&entry.path);
        let cells = columns.in_row(rect);
        let selected = self.checked.contains(&entry.path);
        let hover = ui.rect_contains_pointer(rect);
        let name = ui.interact(
            cells.name,
            id.with("файл"),
            if available && entry.regular {
                egui::Sense::click_and_drag()
            } else if available && entry.directory {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            },
        );
        name.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::ListItem, available, &entry.name)
        });
        let background = if selected {
            palette.selected
        } else if hover || name.has_focus() {
            palette.hover
        } else if index.is_multiple_of(2) {
            palette.surface
        } else {
            palette.stripe
        };
        ui.painter().rect_filled(rect, 0, background);
        if selected {
            ui.painter().rect_filled(
                Rect::from_min_size(rect.left_top(), vec2(2.0, rect.height())),
                0,
                palette.accent,
            );
        }
        if entry.regular
            && checkbox(
                ui,
                cells.check,
                id.with("отметить файл"),
                selected,
                false,
                available,
                palette,
            )
            .clicked()
        {
            if selected {
                self.checked.remove(&entry.path);
            } else {
                self.checked.insert(entry.path.clone());
            }
        }

        let (icon, color) = Icon::file(&entry.name, entry.directory, palette);
        icon.paint(
            ui.painter(),
            pos2(cells.name.left() + 8.0, rect.center().y),
            color,
        );
        let mut name_rect = cells.name;
        name_rect.min.x += 21.0;
        chrome::text(ui, name_rect, &entry.name, 12.5, palette.text, Align::Min);
        let size = entry.size.map_or_else(|| "—".to_owned(), format_size);
        chrome::text(ui, cells.size, &size, 11.5, palette.muted, Align::Max);
        let modified = date(entry.modified, columns.long_date);
        if let Some(cell) = cells.date {
            chrome::text(ui, cell, &modified, 11.5, palette.muted, Align::Min);
        }
        let pressed = name.double_clicked()
            || (name.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)));
        if entry.directory && available && pressed {
            return Some(Action::Navigate(entry.path.clone()));
        }
        let drag = name.drag_started() && available && entry.regular;
        let filename = format!(
            "{}\n{} · {} UTC",
            entry.name,
            size,
            date(entry.modified, true)
        );
        let focused = name.has_focus();
        if hover {
            name.clone().on_hover_text(filename);
        }
        if drag {
            let paths = if selected {
                self.selected()
            } else {
                vec![entry.path.clone()]
            };
            name.dnd_set_drag_payload(P::drag(paths));
        }
        let shortcut = if entry.directory {
            "Открыть папку"
        } else {
            P::ACTION
        };
        if available
            && (hover || focused || ui.memory(|memory| memory.has_focus(id.with("действие"))))
            && (entry.regular || entry.directory)
        {
            let icon = if entry.directory {
                Icon::Right
            } else {
                P::TRANSFER
            };
            if chrome::icon_action(
                ui,
                cells.action,
                id.with("действие"),
                icon,
                shortcut,
                true,
                palette,
            )
            .clicked()
            {
                return Some(if entry.directory {
                    Action::Navigate(entry.path.clone())
                } else {
                    Action::Transfer(P::drag(vec![entry.path.clone()]))
                });
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
struct Columns {
    size: f32,
    date: f32,
    long_date: bool,
}

struct Cells {
    check: Rect,
    name: Rect,
    size: Rect,
    date: Option<Rect>,
    action: Rect,
}

impl Columns {
    fn for_width(width: f32) -> Self {
        let long_date = width >= 426.0;
        let date = if long_date {
            111.0
        } else if width >= 278.0 {
            83.0
        } else {
            0.0
        };
        Self {
            size: if width >= 360.0 { 69.0 } else { 54.0 },
            date,
            long_date,
        }
    }

    fn in_row(self, rect: Rect) -> Cells {
        let check =
            Rect::from_center_size(pos2(rect.left() + 13.0, rect.center().y), vec2(22.0, 23.0));
        // Полоса прокрутки плавает поверх края, поэтому для неё зарезервировано место.
        let action =
            Rect::from_center_size(pos2(rect.right() - 23.0, rect.center().y), vec2(25.0, 23.0));
        let metadata_right = action.left() - 7.0;
        let date = (self.date > 0.0).then(|| {
            Rect::from_min_max(
                pos2(metadata_right - self.date, rect.top()),
                pos2(metadata_right, rect.bottom()),
            )
        });
        let size_right = date.map_or(metadata_right, |date| date.left() - 8.0);
        let size = Rect::from_min_max(
            pos2(size_right - self.size, rect.top()),
            pos2(size_right, rect.bottom()),
        );
        let name = Rect::from_min_max(
            pos2(check.right() + 4.0, rect.top()),
            pos2(size.left() - 8.0, rect.bottom()),
        );
        Cells {
            check,
            name,
            size,
            date,
            action,
        }
    }
}

fn checkbox(
    ui: &Ui,
    rect: Rect,
    id: egui::Id,
    checked: bool,
    mixed: bool,
    enabled: bool,
    palette: Palette,
) -> Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let response = ui.interact(rect, id, sense);
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, checked, "Выбрать")
    });
    let outline = Rect::from_center_size(rect.center(), vec2(14.0, 14.0));
    let active = checked || mixed || response.hovered() || response.has_focus();
    let color = if enabled && active {
        palette.accent
    } else {
        palette.border
    };
    ui.painter().rect_filled(
        outline,
        3,
        if checked || mixed {
            palette.selected
        } else {
            palette.field
        },
    );
    ui.painter().rect_stroke(
        outline,
        3,
        egui::Stroke::new(1.0, color),
        egui::StrokeKind::Inside,
    );
    if checked {
        let center = outline.center();
        ui.painter().add(egui::Shape::line(
            vec![
                center + vec2(-3.5, 0.0),
                center + vec2(-1.1, 2.4),
                center + vec2(3.7, -2.8),
            ],
            egui::Stroke::new(1.6, color),
        ));
    } else if mixed {
        ui.painter().line_segment(
            [
                outline.center() - vec2(3.0, 0.0),
                outline.center() + vec2(3.0, 0.0),
            ],
            egui::Stroke::new(1.6, color),
        );
    }
    response
}

fn date(modified: Option<SystemTime>, long: bool) -> String {
    let Some(utc) = modified.map(OffsetDateTime::from) else {
        return "—".to_owned();
    };
    if long {
        utc.format(format_description!("[day].[month].[year] [hour]:[minute]"))
    } else {
        utc.format(format_description!("[day].[month].[year]"))
    }
    .unwrap_or_else(|_| "—".to_owned())
}

pub(super) fn strip(rect: Rect, top: f32, height: f32) -> Rect {
    Rect::from_min_max(pos2(rect.left(), top), pos2(rect.right(), top + height))
}
