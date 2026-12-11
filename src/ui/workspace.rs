use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
};

use anyhow::{Context, Result};
use eframe::egui::{self, Color32, Rect, Stroke};
use tokio::runtime::Handle;

use super::{
    file_manager::{Files, chrome::Icon, format_rate},
    session_nav::{self, Action, Card},
    sidebar::{CredentialInput, Edit, Save},
    terminal::Terminal,
    theme,
};
use crate::{
    config::{
        Paths,
        hosts::{self, Host, KnownHosts},
        vault::{Credentials, UnlockedVault},
    },
    network::{
        monitor::Sample,
        ssh_client::{Event, Output, Session, Status, TrustRequest},
    },
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[default]
    Terminal,
    Files,
    Monitor,
}

struct View {
    session: Option<Session>,
    status: Status,
    terminal: Terminal,
    files: Files,
    tab: Tab,
    metrics: VecDeque<Sample>,
    metrics_error: Option<String>,
    error: Option<String>,
}

impl View {
    fn new(local: PathBuf) -> Self {
        Self {
            session: None,
            status: Status::Offline,
            terminal: Terminal::default(),
            files: Files::new(local),
            tab: Tab::default(),
            metrics: VecDeque::new(),
            metrics_error: None,
            error: None,
        }
    }

    fn disconnect(&mut self) {
        self.session = None;
        self.status = Status::Offline;
        self.files.interrupted();
    }

    fn update(&mut self, ctx: &egui::Context, requests: &mut VecDeque<TrustRequest>) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        for event in session.events.try_iter().take(100) {
            match event {
                Event::Status(status) => {
                    if matches!(self.status, Status::Online(_))
                        && !matches!(status, Status::Online(_))
                    {
                        self.files.interrupted();
                    }
                    self.status = status;
                }
                Event::Trust(request) => requests.push_back(request),
                Event::Warning(error) => self.error = Some(error),
                Event::Monitor(Ok(sample)) => {
                    self.metrics_error = None;
                    if self.metrics.len() >= 60 {
                        self.metrics.pop_front();
                    }
                    self.metrics.push_back(sample);
                }
                Event::Monitor(Err(error)) => self.metrics_error = Some(error),
                Event::Files(event) => self.files.receive(event),
            }
        }
        if matches!(self.status, Status::Online(_)) {
            self.files.update(&session.files);
        }
        let mut budget = 256 * 1024_usize;
        while budget > 0 {
            let Ok(output) = session.output.try_recv() else {
                break;
            };
            match output {
                Output::Reset => {
                    self.error = None;
                    self.terminal = Terminal::default();
                }
                Output::Bytes(bytes) => {
                    self.terminal.feed(&bytes, &session.input);
                    budget = budget.saturating_sub(bytes.len());
                }
            }
        }
        if !session.output.is_empty() {
            ctx.request_repaint();
        }
        self.terminal.tick(ctx, &session.input);
        if self.status == Status::Offline && session.output.is_empty() {
            self.session = None;
        }
    }

    fn tabs(&mut self, ui: &mut egui::Ui) {
        ui.selectable_value(&mut self.tab, Tab::Terminal, "Терминал");
        ui.selectable_value(&mut self.tab, Tab::Files, "Файлы");
        ui.selectable_value(&mut self.tab, Tab::Monitor, "Мониторинг");
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        match self.tab {
            Tab::Terminal => {
                if let Some(session) = self
                    .session
                    .as_ref()
                    .filter(|_| matches!(self.status, Status::Online(_)))
                {
                    self.terminal.show(ui, &session.input);
                } else {
                    ui.label("Подключитесь по SSH, чтобы открыть терминал.");
                }
            }
            Tab::Files => {
                if let Some(session) = self
                    .session
                    .as_ref()
                    .filter(|_| matches!(self.status, Status::Online(_)))
                {
                    self.files.show(ui, &session.files);
                } else {
                    ui.label("Для работы с файлами требуется подключение SSH.");
                }
            }
            Tab::Monitor => self.show_monitor(ui),
        }
    }

    fn show_monitor(&self, ui: &mut egui::Ui) {
        if let Some(error) = &self.metrics_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if self.metrics.is_empty() {
            ui.label("Ожидание данных мониторинга");
            return;
        }
        if !matches!(self.status, Status::Online(_)) {
            ui.weak("Последние данные перед отключением");
        }
        ui.columns(2, |columns| {
            metric(
                &mut columns[0],
                "Процессор",
                self.metrics.iter().filter_map(|sample| sample.cpu),
                true,
            );
            metric(
                &mut columns[1],
                "Память",
                self.metrics.iter().map(|sample| sample.memory),
                true,
            );
        });
        ui.columns(2, |columns| {
            metric(
                &mut columns[0],
                "Диск",
                self.metrics.iter().map(|sample| sample.disk),
                true,
            );
            if let Some(sample) = self.metrics.back() {
                theme::card(&columns[1]).show(&mut columns[1], |ui| {
                    ui.label("Сеть");
                    ui.strong(format!(
                        "↓ {}   ↑ {}",
                        sample.rx.map(format_rate).unwrap_or_else(|| "—".to_owned()),
                        sample.tx.map(format_rate).unwrap_or_else(|| "—".to_owned())
                    ));
                    graph(
                        ui,
                        &self
                            .metrics
                            .iter()
                            .filter_map(|sample| Some((sample.rx? + sample.tx?) as f32))
                            .collect::<Vec<_>>(),
                        None,
                    );
                });
            }
        });
    }
}

type Prepared = Result<(Host, Option<Credentials>)>;

pub struct Workspace {
    paths: Paths,
    hosts: Vec<Host>,
    known: Arc<KnownHosts>,
    selected: Option<String>,
    views: BTreeMap<String, View>,
    editor: Option<Edit>,
    pending: Option<mpsc::Receiver<Prepared>>,
    deleting: Option<Host>,
    trust: VecDeque<TrustRequest>,
    error: Option<String>,
}

impl Workspace {
    pub fn load(paths: &Paths) -> Result<Self> {
        let hosts = hosts::load(paths)?;
        let selected = hosts.first().map(|host| host.id.clone());
        Ok(Self {
            paths: paths.clone(),
            hosts,
            known: Arc::new(KnownHosts::load(paths)?),
            selected,
            views: BTreeMap::new(),
            editor: None,
            pending: None,
            deleting: None,
            trust: VecDeque::new(),
            error: None,
        })
    }

    pub fn update(&mut self, ctx: &egui::Context, vault: &mut UnlockedVault) {
        for view in self.views.values_mut() {
            view.update(ctx, &mut self.trust);
        }
        self.trust.retain(|request| !request.response.is_closed());
        if let Some(receiver) = self.pending.as_ref() {
            let data = match receiver.try_recv() {
                Ok(value) => Some(value),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(anyhow::anyhow!("Чтение данных входа прервано")))
                }
            };
            if let Some(data) = data {
                self.pending = None;
                let result = data.and_then(|(host, secret)| self.save(vault, host, secret));
                self.report(result);
            }
        }
    }

    pub fn tray_rows(&self) -> Vec<(String, &'static str)> {
        self.hosts
            .iter()
            .map(|host| (host.label.clone(), self.status(&host.id).label()))
            .collect()
    }

    pub fn mcp_statuses(&self) -> BTreeMap<String, Status> {
        self.hosts
            .iter()
            .map(|host| (host.id.clone(), self.status(&host.id)))
            .collect()
    }

    pub fn close(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        self.views
            .values_mut()
            .filter_map(|view| view.session.take().map(Session::close))
            .collect()
    }

    pub fn open_add(&mut self) {
        if self.pending.is_none() {
            self.editor = Some(Edit::new(None, false));
        }
    }

    #[cfg(feature = "agent")]
    pub fn dialog_open(&self) -> bool {
        self.editor.is_some() || self.deleting.is_some() || !self.trust.is_empty()
    }

    pub fn cards(&mut self, ui: &mut egui::Ui, compact: bool, active: bool) -> bool {
        let mut selected = false;
        for host in &self.hosts {
            let card = Card {
                title: &host.label,
                protocol: "SSH",
                icon: Icon::Remote,
                status: self.status(&host.id),
                detail: None,
                selected: active && self.selected.as_ref() == Some(&host.id),
            };
            match ui
                .push_id(("SSH", &host.id), |ui| card.show(ui, compact))
                .inner
            {
                Some(Action::Select) => {
                    self.selected = Some(host.id.clone());
                    selected = true;
                }
                Some(Action::Disconnect) => {
                    if let Some(view) = self.views.get_mut(&host.id) {
                        view.disconnect();
                    }
                }
                None => {}
            }
        }
        selected
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        runtime: &Handle,
        vault: &UnlockedVault,
        fullscreen: bool,
    ) {
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        if self.pending.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Сохранение хоста");
            });
        }
        let Some(host) = self
            .hosts
            .iter()
            .find(|host| self.selected.as_deref() == Some(&host.id))
            .cloned()
        else {
            ui.label("Добавьте SSH-сервер или выберите устройство в боковой панели.");
            return;
        };
        let status = self.status(&host.id);
        let ctx = ui.ctx().clone();
        if !fullscreen {
            session_nav::toolbar(ui, |ui| {
                if let Some(view) = self.views.get_mut(&host.id) {
                    view.tabs(ui);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.menu_button("Действия", |ui| {
                        ui.weak(format!("{}@{}", host.user, host.endpoint()));
                        if status != Status::Offline && ui.button("Переподключить").clicked()
                        {
                            self.connect(&host, runtime, vault, &ctx);
                            ui.close();
                        }
                        if ui
                            .add_enabled(self.pending.is_none(), egui::Button::new("Изменить"))
                            .clicked()
                        {
                            let key =
                                matches!(vault.get(&host.secret_id), Some(Credentials::Key { .. }));
                            self.editor = Some(Edit::new(Some(host.clone()), key));
                            ui.close();
                        }
                        if ui
                            .add_enabled(self.pending.is_none(), egui::Button::new("Удалить"))
                            .clicked()
                        {
                            self.deleting = Some(host.clone());
                            ui.close();
                        }
                    });
                    if status == Status::Offline && ui.add(theme::primary("Подключить")).clicked()
                    {
                        self.connect(&host, runtime, vault, &ctx);
                    }
                });
            });
        }
        ui.push_id(&host.id, |ui| {
            if let Some(view) = self.views.get_mut(&host.id) {
                view.show(ui);
            } else {
                ui.label("Подключитесь по SSH, чтобы открыть терминал, файлы и мониторинг.");
            }
        });
    }

    pub fn dialogs(&mut self, ctx: &egui::Context, runtime: &Handle, vault: &mut UnlockedVault) {
        if let Some(editor) = self.editor.as_mut() {
            let mut open = true;
            if let Some(save) = editor.show(ctx, &mut open) {
                self.editor = None;
                self.prepare(save, runtime, ctx);
            } else if !open {
                self.editor = None;
            }
        }
        if let Some(host) = &self.deleting {
            let mut answer = None;
            egui::Modal::new(egui::Id::unique("удаление хоста")).show(ctx, |ui| {
                ui.heading("Удалить хост?");
                ui.label(&host.label);
                ui.horizontal(|ui| {
                    if ui.button("Отмена").clicked() {
                        answer = Some(false);
                    }
                    if ui.button("Удалить хост").clicked() {
                        answer = Some(true);
                    }
                });
            });
            if let Some(confirmed) = answer
                && let Some(host) = self.deleting.take()
                && confirmed
            {
                let result = self.remove(&host, vault);
                self.report(result);
            }
        }
        if let Some(request) = self.trust.front() {
            let mut answer = None;
            egui::Modal::new(egui::Id::unique("доверие SSH")).show(ctx, |ui| {
                ui.heading("Подтвердите ключ сервера SSH");
                ui.label(&request.endpoint);
                ui.monospace(&request.fingerprint);
                ui.label("Сверьте отпечаток с администратором сервера.");
                ui.horizontal(|ui| {
                    if ui.button("Отклонить").clicked() {
                        answer = Some(false);
                    }
                    if ui.add(theme::primary("Доверять ключу")).clicked() {
                        answer = Some(true);
                    }
                });
            });
            if let Some(answer) = answer
                && let Some(request) = self.trust.pop_front()
            {
                let _ = request.response.send(answer);
            }
        }
    }

    fn prepare(&mut self, save: Save, runtime: &Handle, ctx: &egui::Context) {
        let (sender, receiver) = mpsc::channel();
        let ctx = ctx.clone();
        self.pending = Some(receiver);
        runtime.spawn_blocking(move || {
            let result = save
                .credential
                .map(CredentialInput::load)
                .transpose()
                .map(|secret| (save.host, secret));
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    fn status(&self, id: &str) -> Status {
        self.views
            .get(id)
            .map_or(Status::Offline, |view| view.status)
    }

    fn connect(
        &mut self,
        host: &Host,
        runtime: &Handle,
        vault: &UnlockedVault,
        ctx: &egui::Context,
    ) {
        let Some(secret) = vault.get(&host.secret_id) else {
            self.error = Some(
                "Данные входа отсутствуют. Откройте настройки хоста и сохраните пароль или ключ."
                    .to_owned(),
            );
            return;
        };
        self.error = None;
        let local = self
            .paths
            .executable
            .parent()
            .unwrap_or(Path::new("."))
            .to_owned();
        let view = self
            .views
            .entry(host.id.clone())
            .or_insert_with(|| View::new(local));
        view.disconnect();
        view.error = None;
        view.metrics.clear();
        view.metrics_error = None;
        view.status = Status::Connecting;
        view.session = Some(Session::start(
            runtime,
            ctx.clone(),
            host.clone(),
            secret,
            self.known.clone(),
            self.paths.cache.clone(),
        ));
    }

    fn save(
        &mut self,
        vault: &mut UnlockedVault,
        host: Host,
        secret: Option<Credentials>,
    ) -> Result<()> {
        let mut updated = self.hosts.clone();
        let previous = if let Some(old) = updated.iter_mut().find(|old| old.id == host.id) {
            Some(std::mem::replace(old, host.clone()))
        } else {
            updated.push(host.clone());
            None
        };
        let added = secret.is_some();
        if let Some(secret) = secret {
            vault.put(host.secret_id.clone(), secret)?;
        }
        if let Err(error) = hosts::save(&self.paths, &updated) {
            if added {
                remove_secret(vault, &host.secret_id);
            }
            return Err(error);
        }
        self.hosts = updated;
        self.selected = Some(host.id.clone());
        self.views.remove(&host.id);
        if let Some(previous) = previous
            && previous.secret_id != host.secret_id
        {
            remove_secret(vault, &previous.secret_id);
        }
        Ok(())
    }

    fn remove(&mut self, host: &Host, vault: &mut UnlockedVault) -> Result<()> {
        let mut updated = self.hosts.clone();
        updated.retain(|candidate| candidate.id != host.id);
        hosts::save(&self.paths, &updated).context("Не удалось удалить хост")?;
        self.hosts = updated;
        self.selected = self.hosts.first().map(|host| host.id.clone());
        self.views.remove(&host.id);
        remove_secret(vault, &host.secret_id);
        Ok(())
    }

    fn report(&mut self, result: Result<()>) {
        if let Err(error) = result {
            tracing::warn!(причина = %format_args!("{error:#}"), "Не удалось изменить список хостов");
            self.error = Some(error.to_string());
        } else {
            self.error = None;
        }
    }
}

fn remove_secret(vault: &mut UnlockedVault, id: &str) {
    if let Err(error) = vault.remove(id) {
        tracing::warn!(причина = %error, "Не удалось удалить старые данные входа из хранилища");
    }
}

fn metric(ui: &mut egui::Ui, label: &str, values: impl Iterator<Item = f32>, percent: bool) {
    let values: Vec<_> = values.collect();
    theme::card(ui).show(ui, |ui| {
        ui.label(label);
        ui.strong(
            values
                .last()
                .map_or("—".to_owned(), |value| format!("{value:.0}%")),
        );
        graph(ui, &values, percent.then_some(100.0));
    });
}

fn graph(ui: &mut egui::Ui, values: &[f32], max: Option<f32>) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 44.0), egui::Sense::hover());
    let base = Color32::from_gray(97);
    ui.painter().line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0, base),
    );
    if values.len() < 2 {
        return;
    }
    let max = max.unwrap_or_else(|| values.iter().copied().fold(1.0_f32, f32::max));
    let points: Vec<_> = values
        .iter()
        .enumerate()
        .map(|(index, value)| point(rect, index, *value / max, values.len()))
        .collect();
    ui.painter()
        .add(egui::Shape::line(points, Stroke::new(2.0, theme::ACCENT)));
}

fn point(rect: Rect, index: usize, ratio: f32, count: usize) -> egui::Pos2 {
    egui::pos2(
        rect.left() + rect.width() * index as f32 / (count - 1) as f32,
        rect.bottom() - rect.height() * ratio.clamp(0.0, 1.0),
    )
}
