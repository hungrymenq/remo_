use std::{
    net::{Ipv4Addr, SocketAddrV4},
    path::PathBuf,
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use eframe::egui::{self, CentralPanel, Context as Gui, Ui};
use secrecy::{ExposeSecret, SecretString};
use tokio::{runtime::Handle, sync::mpsc as async_channel, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{
    config::{Paths, Settings, devices::StartMode, vault::SharedVault as Vault},
    network::{
        files::{Command, Event as FileEvent},
        p2p_agent::{self, Client, HostEvent, Listener, Target},
    },
};

use super::file_manager::Files;

pub struct Panel {
    pub mode: StartMode,
    paths: Paths,
    runtime: Handle,
    gui: Gui,
    settings: Settings,
    vault: Option<Vault>,
    listener: Option<Listener>,
    starting: Option<Receiver<Result<Listener>>>,
    stopping: Option<JoinHandle<()>>,
    inbound: Option<Receiver<HostEvent>>,
    create_after_start: bool,
    host_name: Option<String>,
    #[cfg(all(windows, feature = "remote-screen"))]
    host_desktop: Option<bool>,
    invitation: Option<(SecretString, Instant)>,
    address: String,
    token: Zeroizing<String>,
    remember: bool,
    allow_remember: bool,
    session: Option<Session>,
    files: Option<OpenFiles>,
    host_error: Option<String>,
    client_error: Option<String>,
    folder_draft: Option<String>,
    endpoint_edit: Option<(String, String)>,
}

struct Session {
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
    results: Receiver<ClientEvent>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

enum ClientEvent {
    Connected {
        name: String,
        id: Option<String>,
        commands: async_channel::Sender<Command>,
        #[cfg(all(windows, feature = "remote-screen"))]
        desktop: Option<quinn::Connection>,
    },
    Files(FileEvent),
    Closed(Option<String>),
}

struct OpenFiles {
    name: String,
    id: Option<String>,
    browser: Files,
    commands: async_channel::Sender<Command>,
    #[cfg(all(windows, feature = "remote-screen"))]
    desktop: Option<super::remote_screen::Screen>,
    #[cfg(all(windows, feature = "remote-screen"))]
    desktop_tab: bool,
}

impl Panel {
    pub fn new(paths: Paths, runtime: Handle, gui: Gui, settings: Settings) -> Self {
        Self {
            mode: settings.device_mode,
            paths,
            runtime,
            gui,
            settings,
            vault: None,
            listener: None,
            starting: None,
            stopping: None,
            inbound: None,
            create_after_start: false,
            host_name: None,
            #[cfg(all(windows, feature = "remote-screen"))]
            host_desktop: None,
            invitation: None,
            address: p2p_agent::lan_address()
                .map(|address| address.to_string())
                .unwrap_or_default(),
            token: Zeroizing::default(),
            remember: true,
            allow_remember: true,
            session: None,
            files: None,
            host_error: None,
            client_error: None,
            folder_draft: None,
            endpoint_edit: None,
        }
    }

    pub fn nav(&mut self, ui: &mut Ui) {
        mode_buttons(ui, &mut self.mode);
        #[cfg(all(windows, feature = "remote-screen"))]
        {
            if self.mode != StartMode::Connect
                && let Some(desktop) = self.files.as_mut().and_then(|files| files.desktop.as_mut())
            {
                desktop.stop();
            }
            if let Some(control) = self.host_desktop {
                ui.horizontal_wrapped(|ui| {
                    ui.label(if control {
                        "Рабочий стол открыт · управление разрешено"
                    } else {
                        "Рабочий стол открыт · просмотр"
                    });
                    if ui.button("Остановить сеанс рабочего стола").clicked()
                        && let Some(listener) = &self.listener
                    {
                        listener.stop_desktop(None);
                    }
                });
            }
        }
    }

    pub fn unlock(&mut self, vault: Vault) {
        self.vault = Some(vault);
        if self.settings.device_receive {
            self.start_listener(false);
        }
        if self.settings.device_reconnect {
            let previous = self.vault.as_ref().and_then(|vault| {
                let vault = vault.lock().ok()?;
                vault.devices().last_peer.clone()
            });
            if let Some(id) = previous {
                self.connect_saved(&id, true);
            }
        }
    }

    pub fn configure(&mut self, settings: Settings) {
        let prior = self.settings;
        self.settings = settings;
        if prior.device_port != settings.device_port
            || (prior.device_receive && !settings.device_receive)
        {
            self.stop_listener();
        }
        if settings.device_receive {
            self.start_listener(false);
        }
    }

    pub fn should_minimize(&self) -> bool {
        self.mode == StartMode::Ssh
    }

    pub fn update(&mut self) {
        if let Some(result) = self
            .starting
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok())
        {
            self.starting = None;
            match result {
                Ok(listener) => {
                    self.listener = Some(listener);
                    if std::mem::take(&mut self.create_after_start) {
                        self.make_invite();
                    }
                }
                Err(error) => {
                    self.create_after_start = false;
                    self.host_error = Some(error.to_string());
                }
            }
        }
        if let Some(events) = &self.inbound {
            for event in events.try_iter() {
                match event {
                    HostEvent::Connected { name, used_invite } => {
                        self.host_name = Some(name);
                        if used_invite {
                            self.invitation = None;
                        }
                    }
                    #[cfg(all(windows, feature = "remote-screen"))]
                    HostEvent::Desktop(state) => {
                        self.host_desktop = state;
                        if state.is_some() {
                            self.gui
                                .send_viewport_cmd(egui::ViewportCommand::Visible(true));
                            self.gui
                                .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                        }
                    }
                    HostEvent::Disconnected => {
                        self.host_name = None;
                        #[cfg(all(windows, feature = "remote-screen"))]
                        {
                            self.host_desktop = None;
                        }
                    }
                }
            }
        }
        if let Some(session) = &self.session {
            let mut closed = false;
            for event in session.results.try_iter() {
                match event {
                    ClientEvent::Connected {
                        name,
                        id,
                        commands,
                        #[cfg(all(windows, feature = "remote-screen"))]
                        desktop,
                    } => {
                        let local = self
                            .paths
                            .executable
                            .parent()
                            .map_or_else(|| self.paths.cache.clone(), std::path::Path::to_path_buf);
                        self.files = Some(OpenFiles {
                            name,
                            id,
                            browser: Files::new(local),
                            commands,
                            #[cfg(all(windows, feature = "remote-screen"))]
                            desktop: desktop.map(super::remote_screen::Screen::new),
                            #[cfg(all(windows, feature = "remote-screen"))]
                            desktop_tab: false,
                        });
                    }
                    ClientEvent::Files(event) => {
                        if let Some(files) = &mut self.files {
                            files.browser.receive(event);
                        }
                    }
                    ClientEvent::Closed(error) => {
                        self.client_error = error;
                        closed = true;
                    }
                }
            }
            if closed {
                self.session = None;
                if let Some(files) = &mut self.files {
                    files.browser.interrupted();
                    #[cfg(all(windows, feature = "remote-screen"))]
                    if let Some(desktop) = &mut files.desktop {
                        desktop.stop();
                    }
                }
            }
        }
        if self.session.is_some()
            && let Some(files) = &mut self.files
        {
            files.browser.update(&files.commands);
            #[cfg(all(windows, feature = "remote-screen"))]
            if let Some(desktop) = &mut files.desktop {
                desktop.update(&self.gui);
            }
        }
    }

    fn layout(&self) -> Result<PathBuf> {
        let vault = self.vault.as_ref().context("Разблокируйте хранилище")?;
        let vault = vault
            .lock()
            .map_err(|_| anyhow::anyhow!("Хранилище устройств недоступно"))?;
        Ok(vault
            .devices()
            .folder
            .clone()
            .unwrap_or_else(|| self.paths.cache.join("Обмен")))
    }

    fn start_listener(&mut self, create: bool) {
        if self.listener.is_some() {
            if create {
                self.make_invite();
            }
            return;
        }
        self.create_after_start |= create;
        if self.starting.is_some() {
            return;
        }
        let Some(vault) = self.vault.clone() else {
            return;
        };
        let root = match self.layout() {
            Ok(path) => path,
            Err(error) => {
                self.host_error = Some(error.to_string());
                return;
            }
        };
        self.host_error = None;
        let (completed, result) = mpsc::channel();
        let (emit, inbound) = mpsc::channel();
        self.starting = Some(result);
        self.inbound = Some(inbound);
        let port = self.settings.device_port;
        let gui = self.gui.clone();
        let stopping = self.stopping.take();
        self.runtime.spawn(async move {
            if let Some(mut stopping) = stopping
                && tokio::time::timeout(Duration::from_secs(3), &mut stopping)
                    .await
                    .is_err()
            {
                stopping.abort();
                let _ = stopping.await;
            }
            let notify = gui.clone();
            let listener = Listener::start(vault, root, port, move |event| {
                let _ = emit.send(event);
                notify.request_repaint();
            })
            .await;
            let _ = completed.send(listener);
            gui.request_repaint();
        });
    }

    fn stop_listener(&mut self) {
        self.starting = None;
        self.inbound = None;
        self.create_after_start = false;
        self.host_name = None;
        #[cfg(all(windows, feature = "remote-screen"))]
        {
            self.host_desktop = None;
        }
        self.invitation = None;
        if let Some(listener) = self.listener.take() {
            self.stopping = listener.shutdown();
        }
    }

    pub fn shutdown(&mut self) -> Vec<JoinHandle<()>> {
        self.stop_listener();
        let mut tasks: Vec<_> = self.stopping.take().into_iter().collect();
        if let Some(mut session) = self.session.take() {
            session.stop.cancel();
            tasks.extend(session.task.take());
        }
        tasks
    }

    fn make_invite(&mut self) {
        let result = (|| {
            let address: Ipv4Addr = self
                .address
                .trim()
                .parse()
                .context("Укажите IPv4-адрес этого компьютера")?;
            let listener = self
                .listener
                .as_ref()
                .context("Приём подключений ещё запускается")?;
            listener.invite(address, self.allow_remember)
        })();
        match result {
            Ok(token) => {
                self.invitation = Some((token, Instant::now() + p2p_agent::LIFETIME));
                self.host_error = None;
            }
            Err(error) => self.host_error = Some(error.to_string()),
        }
    }

    fn connect_saved(&mut self, id: &str, automatic: bool) {
        let entry = self
            .vault
            .as_ref()
            .and_then(|vault| vault.lock().ok())
            .and_then(|vault| vault.devices().peers.get(id).cloned());
        if let Some(peer) = entry {
            self.connect(
                Target::Saved {
                    id: id.to_owned(),
                    peer,
                },
                automatic,
            );
        }
    }

    fn connect(&mut self, target: Target, automatic: bool) {
        let Some(vault) = self.vault.clone() else {
            return;
        };
        self.session = None;
        self.files = None;
        self.client_error = None;
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let gui = self.gui.clone();
        let cache = self.paths.cache.clone();
        let (sender, results) = mpsc::channel();
        let task = self.runtime.spawn(async move {
            let connect = async {
                if automatic && let Target::Saved { id, peer } = &target {
                    for delay in [0, 2] {
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                        if let Ok(client) = Client::connect(Target::Saved { id: id.clone(), peer: peer.clone() }, vault.clone()).await {
                            return Ok(client);
                        }
                    }
                }
                Client::connect(target, vault).await
            };
            let send = |event| {
                let _ = sender.send(event);
                gui.request_repaint();
            };
            let result = tokio::select! { biased; _ = cancel.cancelled() => return, result = connect => result };
            match result {
                Ok(client) => {
                    let (commands, mut receiver) = async_channel::channel(32);
                    send(ClientEvent::Connected {
                        name: client.name.clone(), id: client.id.clone(), commands,
                        #[cfg(all(windows, feature = "remote-screen"))]
                        desktop: client.desktop_link(),
                    });
                    let files = |event| send(ClientEvent::Files(event));
                    tokio::select! { _ = cancel.cancelled() => return, _ = client.transfer_loop(&mut receiver, &files, &cache) => {} }
                    send(ClientEvent::Closed(Some("Соединение с компьютером завершено".to_owned())));
                }
                Err(error) => send(ClientEvent::Closed(Some(error.to_string()))),
            }
        });
        self.session = Some(Session {
            stop,
            task: Some(task),
            results,
        });
    }

    pub fn show(&mut self, ui: &mut Ui, fullscreen: bool) -> bool {
        CentralPanel::default()
            .show(ui, |ui| match self.mode {
                StartMode::Receive => {
                    self.receive_screen(ui);
                    false
                }
                StartMode::Connect => self.connect_screen(ui, fullscreen),
                StartMode::Ssh => false,
            })
            .inner
    }

    fn receive_screen(&mut self, ui: &mut Ui) {
        ui.heading("Приём подключения");
        if let Some(name) = &self.host_name {
            ui.label(format!("Подключён компьютер {name}"));
        } else if self.listener.is_some() && self.invitation.is_none() {
            ui.label(format!("Приём активен · UDP {}", self.settings.device_port));
        }
        if let Ok(path) = self.layout() {
            ui.label("Общая папка этого компьютера");
            ui.monospace(path.display().to_string());
        }
        ui.add_space(6.0);
        if self
            .invitation
            .as_ref()
            .is_some_and(|(_, expires)| *expires <= Instant::now())
        {
            self.invitation = None;
            if let Some(listener) = &self.listener {
                listener.cancel_invitation();
            }
            self.host_error = Some("Срок действия токена истёк. Создайте новый токен.".to_owned());
        }
        if let Some((token, expires)) = &self.invitation {
            let remaining = expires.saturating_duration_since(Instant::now()).as_secs();
            ui.label(format!(
                "Ожидаю подключение · {:02}:{:02}",
                remaining / 60,
                remaining % 60
            ));
            if ui.button("Скопировать токен").clicked() {
                ui.ctx().copy_text(token.expose_secret().to_owned());
            }
            if ui.button("Отменить приглашение").clicked() {
                if let Some(listener) = &self.listener {
                    listener.cancel_invitation();
                }
                self.invitation = None;
            }
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        } else {
            ui.horizontal(|ui| {
                ui.label("IPv4 этого компьютера");
                ui.add(egui::TextEdit::singleline(&mut self.address).desired_width(180.0));
            });
            ui.checkbox(
                &mut self.allow_remember,
                "Разрешить запомнить этот компьютер",
            );
            if ui
                .add_enabled(
                    self.starting.is_none(),
                    super::theme::primary("Создать токен"),
                )
                .clicked()
            {
                self.start_listener(true);
            }
        }
        if self.starting.is_some() {
            ui.spinner();
        } else if self.listener.is_some() && ui.button("Остановить приём").clicked()
        {
            self.stop_listener();
        }
        if let Some(error) = &self.host_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }

    fn connect_screen(&mut self, ui: &mut Ui, _fullscreen: bool) -> bool {
        ui.heading("Подключение к другому компьютеру");
        if let Some(files) = &mut self.files
            && self.session.is_some()
        {
            let mut disconnect = false;
            ui.horizontal(|ui| {
                ui.label(format!(
                    "Подключено к {}{}",
                    files.name,
                    if files.id.is_some() {
                        " · Запомнен"
                    } else {
                        ""
                    }
                ));
                disconnect = ui.button("Отключиться").clicked();
            });
            if disconnect {
                self.session = None;
                self.files = None;
            } else {
                ui.add_space(6.0);
                #[cfg(all(windows, feature = "remote-screen"))]
                if let Some(desktop) = &mut files.desktop {
                    ui.horizontal(|ui| {
                        if ui
                            .selectable_value(&mut files.desktop_tab, false, "Файлы")
                            .changed()
                        {
                            desktop.stop();
                        }
                        if ui
                            .selectable_value(&mut files.desktop_tab, true, "Рабочий стол")
                            .changed()
                        {
                            desktop.start(&self.runtime, ui.ctx());
                        }
                    });
                    ui.add_space(4.0);
                    if files.desktop_tab {
                        return desktop.show(ui, &self.runtime, _fullscreen);
                    }
                }
                files.browser.show(ui, &files.commands);
            }
            return false;
        }
        if self.session.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Подключаюсь…");
                if ui.button("Отменить").clicked() {
                    self.session = None;
                }
            });
            return false;
        }
        let enter = ui.add(
            egui::TextEdit::singleline(&mut *self.token)
                .password(true)
                .hint_text("Вставьте токен второго компьютера")
                .desired_width(380.0),
        );
        ui.checkbox(&mut self.remember, "Запомнить устройство");
        let submitted = enter.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        let ready = !self.token.trim().is_empty();
        if ui
            .add_enabled(ready, super::theme::primary("Подключиться"))
            .clicked()
            || (ready && submitted)
        {
            let text = SecretString::from(std::mem::take(&mut *self.token));
            self.connect(
                Target::Code {
                    text,
                    remember: self.remember,
                },
                false,
            );
        }
        if let Some(error) = &self.client_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        self.saved_devices(ui);
        false
    }

    fn saved_devices(&mut self, ui: &mut Ui) {
        let peers = self
            .vault
            .as_ref()
            .and_then(|vault| vault.lock().ok())
            .map(|vault| {
                vault
                    .devices()
                    .peers
                    .iter()
                    .map(|(id, peer)| (id.clone(), peer.name.clone(), peer.address))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if peers.is_empty() {
            return;
        }
        ui.separator();
        ui.label("Запомненные компьютеры");
        egui::ScrollArea::vertical()
            .max_height(230.0)
            .show(ui, |ui| {
                for (id, name, address) in peers {
                    ui.horizontal_wrapped(|ui| {
                        if ui.button(name).on_hover_text(address.to_string()).clicked() {
                            self.connect_saved(&id, false);
                        }
                        if ui.button("Изменить адрес").clicked() {
                            self.endpoint_edit = Some((id.clone(), address.to_string()));
                        }
                        if ui.button("Забыть").clicked() {
                            let result = self.edit_devices(|devices| {
                                devices.peers.remove(&id);
                                if devices.last_peer.as_ref() == Some(&id) {
                                    devices.last_peer = None;
                                }
                            });
                            self.client_error = result.err().map(|error| error.to_string());
                        }
                    });
                }
            });
        if let Some((id, text)) = &mut self.endpoint_edit {
            let mut update = None;
            let mut cancel = false;
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::TextEdit::singleline(text)
                        .desired_width(155.0)
                        .hint_text("IPv4:порт"),
                );
                if ui.button("Сохранить адрес").clicked() {
                    update = Some((id.clone(), text.clone()));
                }
                cancel = ui.button("Отмена").clicked();
            });
            if let Some((id, text)) = update {
                let result = (|| -> Result<()> {
                    let address: SocketAddrV4 = text
                        .trim()
                        .parse()
                        .context("Укажите IPv4 и порт, например 192.168.1.3:8766")?;
                    ensure!(
                        address.port() != 0
                            && !address.ip().is_unspecified()
                            && !address.ip().is_multicast()
                            && !address.ip().is_broadcast(),
                        "Укажите действующий адрес устройства"
                    );
                    self.edit_devices(|devices| {
                        if let Some(peer) = devices.peers.get_mut(&id) {
                            peer.address = address;
                        }
                    })
                })();
                self.client_error = result.as_ref().err().map(ToString::to_string);
                cancel |= result.is_ok();
            }
            if cancel {
                self.endpoint_edit = None;
            }
        }
    }

    pub fn settings(&mut self, ui: &mut Ui, proposed: &mut Settings) {
        ui.heading("Подключение между компьютерами");
        ui.label("При запуске");
        mode_buttons(ui, &mut proposed.device_mode);
        ui.checkbox(
            &mut proposed.device_receive,
            "Принимать запомненные устройства после входа",
        );
        ui.checkbox(
            &mut proposed.device_reconnect,
            "Подключаться к последнему устройству после входа",
        );
        ui.horizontal(|ui| {
            ui.label("Порт UDP");
            ui.add(
                egui::DragValue::new(&mut proposed.device_port)
                    .range(1..=65535)
                    .update_while_editing(false),
            );
        });
        if self.vault.is_none() {
            return;
        }
        ui.label("Общая папка");
        let initial = self
            .layout()
            .ok()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let folder = self.folder_draft.get_or_insert(initial);
        ui.text_edit_singleline(folder);
        if ui.button("Применить папку").clicked() {
            let folder = PathBuf::from(folder.trim());
            let result = (|| -> Result<()> {
                ensure!(
                    folder.is_absolute() && folder.is_dir(),
                    "Укажите полный путь к существующей папке"
                );
                self.edit_devices(|devices| devices.folder = Some(folder))?;
                self.stop_listener();
                if proposed.device_receive {
                    self.start_listener(false);
                }
                Ok(())
            })();
            self.host_error = result.err().map(|error| error.to_string());
        }
        if let Some(error) = &self.host_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let incoming = self
            .vault
            .as_ref()
            .and_then(|vault| vault.lock().ok())
            .map(|vault| {
                vault
                    .devices()
                    .incoming
                    .iter()
                    .map(|(id, entry)| (id.clone(), entry.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for (id, entry) in incoming {
            ui.push_id(&id, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(&entry.name);
                    if ui.button("Отозвать доступ").clicked() {
                        match self.edit_devices(|devices| {
                            devices.incoming.remove(&id);
                        }) {
                            Ok(()) => {
                                if let Some(listener) = &self.listener {
                                    listener.disconnect(&id);
                                }
                            }
                            Err(error) => self.host_error = Some(error.to_string()),
                        }
                    }
                });
                #[cfg(all(windows, feature = "remote-screen"))]
                {
                    let mut grant = entry.desktop;
                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(&mut grant.view, "Просмотр рабочего стола");
                        if !grant.view {
                            grant.control = false;
                        }
                        ui.add_enabled(
                            grant.view,
                            egui::Checkbox::new(&mut grant.control, "Мышь и клавиатура"),
                        );
                    });
                    if grant != entry.desktop {
                        match self.edit_devices(|devices| {
                            if let Some(entry) = devices.incoming.get_mut(&id) {
                                entry.desktop = grant;
                            }
                        }) {
                            Ok(()) => {
                                if let Some(listener) = &self.listener {
                                    listener.stop_desktop(Some(&id));
                                }
                            }
                            Err(error) => self.host_error = Some(error.to_string()),
                        }
                    }
                }
            });
        }
    }

    fn edit_devices(&self, edit: impl FnOnce(&mut crate::config::devices::Devices)) -> Result<()> {
        let vault = self.vault.as_ref().context("Разблокируйте хранилище")?;
        let mut vault = vault
            .lock()
            .map_err(|_| anyhow::anyhow!("Хранилище устройств недоступно"))?;
        vault.update_devices(edit)?;
        Ok(())
    }
}

pub fn mode_buttons(ui: &mut Ui, mode: &mut StartMode) {
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(mode, StartMode::Ssh, "SSH");
        ui.selectable_value(mode, StartMode::Receive, "Создать токен");
        ui.selectable_value(mode, StartMode::Connect, "Ввести токен");
    });
}
