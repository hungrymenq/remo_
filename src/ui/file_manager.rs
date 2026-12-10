pub(super) mod chrome;
pub(crate) use chrome::Icon;
mod pane;
mod queue;

use std::path::PathBuf;

use eframe::egui::{self, Align, Rect, Ui, pos2, vec2};
use russh_sftp::protocol::SftpString;
use tokio::sync::mpsc::Sender;

use crate::network::files::{Command, Event, Transfer, local_destination, remote_destination};

use self::{
    chrome::Palette,
    pane::{Action, Location, Pane},
    queue::Queue,
};

const GAP: f32 = 12.0;
const STACK_AT: f32 = 640.0;
const STACK_MIN_HEIGHT: f32 = 180.0;

#[derive(Clone)]
enum Dragged {
    Local(Vec<PathBuf>),
    Remote(Vec<SftpString>),
}

pub struct Files {
    local: Pane<PathBuf>,
    remote: Pane<SftpString>,
    queue: Queue,
    notice: Option<String>,
    loaded: bool,
    refresh_after_transfer: bool,
}

impl Files {
    pub fn new(local: PathBuf) -> Self {
        Self {
            local: Pane::new(local),
            remote: Pane::new(".".into()),
            queue: Queue::default(),
            notice: None,
            loaded: false,
            refresh_after_transfer: false,
        }
    }

    pub fn receive(&mut self, event: Event) {
        match event {
            Event::Local(path, rows) => self.local.replace(path, rows),
            Event::Remote(path, rows) => self.remote.replace(path, rows),
            Event::LocalError(error) => self.local.failed(error),
            Event::RemoteError(error) => self.remote.failed(error),
            Event::Progress {
                id,
                completed,
                total,
                speed,
            } => self.queue.progress(id, completed, total, speed),
            Event::Done { id, result } => {
                self.refresh_after_transfer |= self.queue.finish(id, result)
            }
        }
    }

    pub fn update(&mut self, commands: &Sender<Command>) {
        self.queue.dispatch(commands);
        if self.refresh_after_transfer
            && !self.queue.busy()
            && !self.local.pending
            && !self.remote.pending
        {
            self.refresh_after_transfer = false;
            self.refresh(commands);
        }
    }

    pub fn interrupted(&mut self) {
        self.loaded = false;
        self.local.pending = false;
        self.remote.pending = false;
        self.refresh_after_transfer = false;
        self.queue.interrupt();
    }

    pub fn show(&mut self, ui: &mut Ui, commands: &Sender<Command>) {
        if !self.loaded {
            self.refresh(commands);
            self.loaded = true;
        }
        let palette = Palette::new(ui);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let width = ui.available_width().max(1.0);
            if let Some(notice) = &self.notice {
                let (rect, response) =
                    ui.allocate_exact_size(vec2(width, 23.0), egui::Sense::hover());
                chrome::text(ui, rect, notice, 12.0, palette.error, Align::Min);
                response.on_hover_text(notice);
            }
            let available = ui.available_height().max(1.0);
            let queue_height = self.queue.height(available);
            let panes_height = (available - queue_height - GAP).max(104.0);
            let (browsers, _) =
                ui.allocate_exact_size(vec2(width, panes_height), egui::Sense::hover());
            let (local, remote) = self.browsers(ui, browsers, palette);
            self.handle_actions(commands, local, remote);

            ui.add_space(GAP);
            let (footer, _) =
                ui.allocate_exact_size(vec2(width, queue_height), egui::Sense::hover());
            if self.queue.show(ui, footer, true, palette) {
                self.notice = None;
                self.refresh(commands);
            }
        });
        self.update(commands);
    }

    fn browsers(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        palette: Palette,
    ) -> (Option<Action<PathBuf>>, Option<Action<SftpString>>) {
        if rect.width() >= STACK_AT {
            let width = (rect.width() - GAP) / 2.0;
            let left = Rect::from_min_size(rect.min, vec2(width, rect.height()));
            let right = Rect::from_min_max(pos2(left.right() + GAP, rect.top()), rect.max);
            return (
                self.local.show(ui, left, true, palette),
                self.remote.show(ui, right, true, palette),
            );
        }
        let mut scroll = chrome::child(ui, rect, "панели в узком окне");
        let height = ((rect.height() - GAP) / 2.0).max(STACK_MIN_HEIGHT);
        egui::ScrollArea::vertical()
            .id_salt("прокрутка панелей")
            .max_height(rect.height())
            .auto_shrink([false, false])
            .show(&mut scroll, |ui| {
                let width = (ui.available_width() - 10.0).max(1.0);
                let (upper, _) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
                let local = self.local.show(ui, upper, true, palette);
                ui.add_space(GAP);
                let (lower, _) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
                (local, self.remote.show(ui, lower, true, palette))
            })
            .inner
    }

    fn handle_actions(
        &mut self,
        commands: &Sender<Command>,
        local: Option<Action<PathBuf>>,
        remote: Option<Action<SftpString>>,
    ) {
        if let Some(action) = local {
            match action {
                Action::Navigate(path) => send_path(commands, &mut self.local, path),
                Action::Transfer(paths) => self.transfer(paths),
            }
        }
        if let Some(action) = remote {
            match action {
                Action::Navigate(path) => send_path(commands, &mut self.remote, path),
                Action::Transfer(paths) => self.transfer(paths),
            }
        }
    }

    fn transfer(&mut self, dragged: Dragged) {
        self.notice = None;
        if !self.local.ready() || !self.remote.ready() {
            self.notice = Some("Откройте обе папки перед передачей".to_owned());
            return;
        }
        match dragged {
            Dragged::Local(paths) => {
                for local in paths {
                    let result = remote_destination(&self.remote.current, &local)
                        .map(|remote| Transfer::Upload { local, remote });
                    self.add_transfer(result);
                }
            }
            Dragged::Remote(paths) => {
                for remote in paths {
                    let result = local_destination(&self.local.current, &remote)
                        .map(|local| Transfer::Download { remote, local });
                    self.add_transfer(result);
                }
            }
        }
    }

    fn add_transfer(&mut self, result: anyhow::Result<Transfer>) {
        match result {
            Ok(transfer) => self.queue.enqueue(transfer),
            Err(error) => {
                self.notice.get_or_insert(error.to_string());
            }
        }
    }

    fn refresh(&mut self, commands: &Sender<Command>) {
        let local = self.local.current.clone();
        let remote = self.remote.current.clone();
        send_path(commands, &mut self.local, local);
        send_path(commands, &mut self.remote, remote);
    }
}

fn send_path<P: Location>(commands: &Sender<Command>, pane: &mut Pane<P>, path: P) {
    if pane.pending {
        return;
    }
    if commands.try_send(path.command()).is_ok() {
        pane.pending = true;
    } else {
        pane.failed("Список файлов не удалось запросить. Нажмите «Обновить»".to_owned());
    }
}

fn format_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    match bytes {
        GIB.. => format!("{:.1} ГиБ", bytes as f64 / GIB as f64),
        MIB.. => format!("{:.1} МиБ", bytes as f64 / MIB as f64),
        KIB.. => format!("{:.1} КиБ", bytes as f64 / KIB as f64),
        _ => format!("{bytes} Б"),
    }
}

pub fn format_rate(value: f64) -> String {
    if value >= 1024.0 * 1024.0 {
        format!("{:.1} МиБ/с", value / 1024.0 / 1024.0)
    } else if value >= 1024.0 {
        format!("{:.1} КиБ/с", value / 1024.0)
    } else {
        format!("{value:.0} Б/с")
    }
}
