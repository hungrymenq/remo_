use eframe::egui::{self, Align, Rect, Ui, pos2, vec2};
use tokio::sync::mpsc::{Sender, error::TrySendError};

use super::{
    chrome::{self, Icon, Palette},
    format_rate,
    pane::strip,
};
use crate::network::files::{Command, Transfer};

const HEADER: f32 = 38.0;
const ROW: f32 = 32.0;

#[derive(Default)]
pub struct Queue {
    items: Vec<Job>,
    next_id: u64,
    expanded: bool,
}

struct Job {
    id: u64,
    transfer: Transfer,
    state: State,
}

enum State {
    Waiting,
    Running(Option<Progress>),
    Finished(Result<(), String>),
}

#[derive(Clone, Copy)]
struct Progress {
    completed: u64,
    total: u64,
    speed: f64,
}

impl Progress {
    fn ratio(self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            (self.completed as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }
}

impl Queue {
    pub fn enqueue(&mut self, transfer: Transfer) {
        if self
            .items
            .iter()
            .any(|job| job.transfer == transfer && !matches!(job.state, State::Finished(_)))
        {
            return;
        }
        self.items.push(Job {
            id: self.next_id,
            transfer,
            state: State::Waiting,
        });
        self.next_id = self.next_id.wrapping_add(1);
        self.expanded = true;
    }

    pub fn busy(&self) -> bool {
        self.items
            .iter()
            .any(|job| !matches!(job.state, State::Finished(_)))
    }

    pub fn dispatch(&mut self, commands: &Sender<Command>) {
        if self
            .items
            .iter()
            .any(|job| matches!(job.state, State::Running(_)))
        {
            return;
        }
        let Some(job) = self
            .items
            .iter_mut()
            .find(|job| matches!(job.state, State::Waiting))
        else {
            return;
        };
        match commands.try_send(Command::Transfer {
            id: job.id,
            transfer: job.transfer.clone(),
        }) {
            Ok(()) => job.state = State::Running(None),
            Err(TrySendError::Full(_)) => {}
            Err(TrySendError::Closed(_)) => self.interrupt(),
        }
    }

    pub fn progress(&mut self, id: u64, completed: u64, total: u64, speed: f64) {
        if let Some(job) = self.running(id) {
            job.state = State::Running(Some(Progress {
                completed,
                total,
                speed,
            }));
        }
    }

    pub fn finish(&mut self, id: u64, result: Result<(), String>) -> bool {
        if let Some(job) = self.running(id) {
            let succeeded = result.is_ok();
            job.state = State::Finished(result);
            return succeeded;
        }
        false
    }

    fn running(&mut self, id: u64) -> Option<&mut Job> {
        self.items
            .iter_mut()
            .find(|job| job.id == id && matches!(job.state, State::Running(_)))
    }

    pub fn interrupt(&mut self) {
        for job in self
            .items
            .iter_mut()
            .filter(|job| !matches!(job.state, State::Finished(_)))
        {
            job.state = State::Finished(Err(
                "Передача прервана. Повторите после подключения".to_owned()
            ));
        }
    }

    pub fn height(&self, available: f32) -> f32 {
        let rows = self.items.len().clamp(1, 4) as f32;
        if self.expanded {
            HEADER + (rows * ROW + 8.0).min((available * 0.38).max(ROW + 8.0))
        } else {
            HEADER
        }
    }

    pub fn show(&mut self, parent: &mut Ui, rect: Rect, enabled: bool, palette: Palette) -> bool {
        let mut ui = chrome::child(parent, rect, "передачи");
        palette.card(&ui, rect, false);
        let padding = rect.shrink2(vec2(8.0, 0.0));
        let header = strip(padding, rect.top(), HEADER);
        let refresh = self.header(&ui, header, enabled, palette);
        if self.expanded && rect.height() > HEADER + 1.0 {
            let body = Rect::from_min_max(
                pos2(padding.left(), header.bottom()),
                pos2(padding.right(), rect.bottom() - 4.0),
            );
            if self.items.is_empty() {
                chrome::text(
                    &ui,
                    strip(body, body.top(), ROW),
                    "Очередь пуста",
                    12.0,
                    palette.muted,
                    Align::Center,
                );
            } else {
                let mut scroll = chrome::child(&mut ui, body, "задачи передачи");
                scroll.spacing_mut().item_spacing.y = 0.0;
                egui::ScrollArea::vertical()
                    .id_salt("прокрутка передач")
                    .max_height(body.height())
                    .auto_shrink([false, false])
                    .show_rows(&mut scroll, ROW, self.items.len(), |ui, range| {
                        for index in range {
                            let (row, _) = ui.allocate_exact_size(
                                vec2(body.width() - 9.0, ROW),
                                egui::Sense::hover(),
                            );
                            show_job(ui, row, &mut self.items[index], enabled, palette);
                        }
                    });
            }
        } else if let Some(progress) = self.items.iter().find_map(|job| match job.state {
            State::Running(progress) => progress,
            _ => None,
        }) {
            let track = strip(padding, rect.bottom() - 3.0, 2.0);
            progress_bar(&ui, track, progress, palette);
        }
        refresh
    }

    fn header(&mut self, ui: &Ui, rect: Rect, enabled: bool, palette: Palette) -> bool {
        let id = ui.scope_id();
        let center_y = rect.center().y;
        let toggle = Rect::from_center_size(pos2(rect.left() + 13.0, center_y), vec2(25.0, 25.0));
        let (icon, hint) = if self.expanded {
            (Icon::ChevronDown, "Свернуть передачи")
        } else {
            (Icon::ChevronUp, "Показать передачи")
        };
        if chrome::icon_action(
            ui,
            toggle,
            id.with("шторка очереди"),
            icon,
            hint,
            true,
            palette,
        )
        .clicked()
        {
            self.expanded = !self.expanded;
        }
        let title = Rect::from_min_size(
            pos2(toggle.right() + 7.0, rect.top()),
            vec2(85.0, rect.height()),
        );
        chrome::text(ui, title, "Передачи", 13.5, palette.text, Align::Min);
        let title_button = ui.interact(title, id.with("заголовок передач"), egui::Sense::click());
        if title_button.clicked() {
            self.expanded = !self.expanded;
        }

        let refresh = Rect::from_center_size(pos2(rect.right() - 13.0, center_y), vec2(25.0, 25.0));
        let reload = chrome::icon_action(
            ui,
            refresh,
            id.with("обновить оба списка"),
            Icon::Refresh,
            "Обновить обе панели",
            enabled,
            palette,
        )
        .clicked();
        let completed = self
            .items
            .iter()
            .filter(|job| matches!(job.state, State::Finished(Ok(()))))
            .count();
        let failed = self
            .items
            .iter()
            .filter(|job| matches!(job.state, State::Finished(Err(_))))
            .count();
        let active = self.items.len() - completed - failed;
        let mut summary = Rect::from_min_max(
            pos2(title.right() + 2.0, rect.top()),
            pos2(refresh.left() - 6.0, rect.bottom()),
        );
        if completed > 0 && self.expanded {
            let clear = Rect::from_min_max(
                pos2(refresh.left() - 122.0, refresh.top()),
                pos2(refresh.left() - 5.0, refresh.bottom()),
            );
            summary.max.x = clear.left() - 6.0;
            if chrome::action(
                ui,
                clear,
                id.with("убрать завершённые"),
                "Убрать готовые",
                true,
                palette,
            )
            .clicked()
            {
                self.items
                    .retain(|job| !matches!(job.state, State::Finished(Ok(()))));
            }
        }
        let mut status = Vec::new();
        if active > 0 {
            status.push(format!("В работе {active}"));
        }
        if completed > 0 {
            status.push(format!("Готово {completed}"));
        }
        if failed > 0 {
            status.push(format!("Ошибки {failed}"));
        }
        chrome::text(
            ui,
            summary,
            &status.join("  ·  "),
            11.5,
            if failed > 0 {
                palette.error
            } else {
                palette.muted
            },
            Align::Min,
        );
        ui.painter().hline(
            rect.x_range(),
            rect.bottom(),
            egui::Stroke::new(1.0, palette.line),
        );
        reload
    }
}

fn show_job(ui: &Ui, rect: Rect, job: &mut Job, enabled: bool, palette: Palette) {
    let (path, icon, direction) = match &job.transfer {
        Transfer::Upload { local, .. } => (local, Icon::Right, "Отправка"),
        Transfer::Download { local, .. } => (local, Icon::Left, "Загрузка"),
    };
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let id = ui.scope_id().with(job.id);
    icon.paint(
        ui.painter(),
        pos2(rect.left() + 9.0, rect.center().y),
        palette.accent,
    );
    let status_width = if matches!(job.state, State::Running(Some(_))) {
        104.0
    } else {
        86.0
    };
    let status = Rect::from_min_max(
        pos2(rect.right() - status_width, rect.top()),
        rect.right_bottom(),
    )
    .shrink2(vec2(2.0, 4.0));
    let operation = Rect::from_min_max(
        pos2(rect.left() + 24.0, rect.top()),
        pos2(status.left() - 10.0, rect.bottom()),
    );
    let (operation, tooltip) = match &job.state {
        State::Running(Some(progress)) => {
            let track = Rect::from_min_max(
                pos2(operation.left(), operation.bottom() - 6.0),
                pos2(operation.right(), operation.bottom() - 3.0),
            );
            progress_bar(ui, track, *progress, palette);
            chrome::text(
                ui,
                status,
                &format!(
                    "{:.0}% · {}",
                    progress.ratio() * 100.0,
                    format_rate(progress.speed)
                ),
                11.0,
                palette.muted,
                Align::Max,
            );
            let mut title = operation;
            title.max.y -= 5.0;
            (title, format!("{direction} · {name}"))
        }
        State::Waiting | State::Running(None) => {
            chrome::text(ui, status, "В очереди", 11.5, palette.muted, Align::Max);
            (operation, format!("{direction} · {name}"))
        }
        State::Finished(Ok(())) => {
            chrome::text(ui, status, "Готово", 11.5, palette.success, Align::Max);
            (operation, format!("{direction} · {name}"))
        }
        State::Finished(Err(error)) => {
            let tooltip = format!("{direction} · {name}\n{error}");
            let retry = chrome::action(
                ui,
                status,
                id.with("повторить передачу"),
                "Повторить",
                enabled,
                palette,
            )
            .on_hover_text(error);
            if retry.clicked() {
                job.state = State::Waiting;
            }
            (operation, tooltip)
        }
    };
    let color = if matches!(job.state, State::Finished(Err(_))) {
        palette.error
    } else {
        palette.text
    };
    chrome::text(ui, operation, &name, 12.0, color, Align::Min);
    ui.interact(operation, id.with("имя передачи"), egui::Sense::hover())
        .on_hover_text(tooltip);
    ui.painter().hline(
        rect.x_range(),
        rect.bottom(),
        egui::Stroke::new(1.0, palette.line),
    );
}

fn progress_bar(ui: &Ui, rect: Rect, progress: Progress, palette: Palette) {
    ui.painter().rect_filled(rect, 2, palette.field);
    let filled = Rect::from_min_size(
        rect.min,
        vec2(rect.width() * progress.ratio(), rect.height()),
    );
    ui.painter().rect_filled(filled, 2, palette.accent);
}
