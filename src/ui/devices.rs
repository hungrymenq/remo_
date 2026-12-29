use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use eframe::egui::{self, Context as Gui, Ui};
use secrecy::{ExposeSecret, SecretString};
use tokio::{runtime::Handle, sync::mpsc as async_channel, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::{
    config::{Paths, Settings, devices::StartMode, vault::SharedVault as Vault},
    network::{
        files::{Command, Event as FileEvent},
        p2p_agent::{self, Client, HostEvent, Listener, Target},
        ssh_client::Status,
    },
};

use super::{
    file_manager::{Files, chrome::Icon},
    session_nav::{self, Action, Card},
};

pub struct Panel {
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
    peers: BTreeMap<String, PeerView>,
    selected: Option<String>,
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
        link: quinn::Connection,
        #[cfg(all(windows, feature = "remote-screen"))]
        desktop: Option<quinn::Connection>,
    },
    Files(FileEvent),
    Closed(Option<String>),
}

struct OpenFiles {
    browser: Files,
    commands: async_channel::Sender<Command>,
    link: quinn::Connection,
    #[cfg(all(windows, feature = "remote-screen"))]
    desktop: Option<super::remote_screen::Screen>,
    #[cfg(all(windows, feature = "remote-screen"))]
    desktop_tab: bool,
}

#[derive(Default)]
struct PeerView {
    name: String,
    remembered: bool,
    session: Option<Session>,
    files: Option<OpenFiles>,
    error: Option<String>,
}

impl PeerView {
    fn status(&self) -> Status {
        match (&self.session, &self.files) {
            (Some(_), Some(files)) => Status::Online(files.link.rtt().as_millis() as u64),
            (Some(_), None) => Status::Connecting,
            _ => Status::Offline,
        }
    }

    fn disconnect(&mut self) {
        self.session = None;
        if let Some(files) = &mut self.files {
            files.browser.interrupted();
            #[cfg(all(windows, feature = "remote-screen"))]
            if let Some(desktop) = &mut files.desktop {
                desktop.stop();
            }
        }
    }

    fn update(&mut self, local: &Path) -> Option<String> {
        let mut remembered = None;
        let mut closed = false;
        if let Some(session) = &self.session {
            for event in session.results.try_iter() {
                match event {
                    ClientEvent::Connected {
                        name,
                        id,
                        commands,
                        link,
                        #[cfg(all(windows, feature = "remote-screen"))]
                        desktop,
                    } => {
                        self.name = name;
                        self.remembered = id.is_some();
                        remembered = id;
                        self.files = Some(OpenFiles {
                            browser: Files::new(local.to_owned()),
                            commands,
                            link,
                            #[cfg(all(windows, feature = "remote-screen"))]
                            desktop: desktop.map(|_| super::remote_screen::Screen::default()),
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
                        self.error = error;
                        closed = true;
                    }
                }
            }
            if closed {
                self.disconnect();
            } else if let Some(files) = &mut self.files {
                files.browser.update(&files.commands);
            }
        }
        remembered
    }
}

impl Panel {
    pub fn new(paths: Paths, runtime: Handle, gui: Gui, settings: Settings) -> Self {
        Self {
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
            peers: BTreeMap::new(),
            selected: None,
            host_error: None,
            client_error: None,
            folder_draft: None,
            endpoint_edit: None,
        }
    }

    pub fn has_selection(&self) -> bool {
        self.selected.is_some()
    }

    pub fn release_input(&mut self) {
        #[cfg(all(windows, feature = "remote-screen"))]
        if let Some(desktop) = self.selected_desktop() {
            desktop.release_input();
        }
    }

    pub fn hide_screen(&mut self) {
        #[cfg(all(windows, feature = "remote-screen"))]
        if let Some(desktop) = self.selected_desktop() {
            desktop.hide();
        }
    }

    #[cfg(all(windows, feature = "remote-screen"))]
    pub fn has_incoming_desktop(&self) -> bool {
        self.host_desktop.is_some()
    }

    #[cfg(all(windows, feature = "remote-screen"))]
    pub fn incoming_controls(&self, ui: &mut Ui, compact: bool) {
        let Some(control) = self.host_desktop else {
            return;
        };
        let status = if control {
            "Рабочий стол открыт · управление разрешено"
        } else {
            "Рабочий стол открыт · просмотр"
        };
        if !compact {
            ui.small(status);
        }
        if session_nav::icon_button(ui, Icon::Close, "Остановить входящий просмотр", true)
            .on_hover_text(status)
            .clicked()
            && let Some(listener) = &self.listener
        {
            listener.stop_desktop(None);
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
        self.settings.device_mode == StartMode::Ssh && !self.has_selection()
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
        if let Some(invitation) = self.invitation.as_ref()
            && invitation.1 <= Instant::now()
        {
            self.invitation = None;
            if let Some(listener) = &self.listener {
                listener.cancel_invitation();
            }
            self.host_error = Some("Срок действия токена истёк. Создайте новый токен.".to_owned());
        }

        let local = self.paths.executable.parent().unwrap_or(&self.paths.cache);
        let mut renamed = Vec::new();
        for (key, peer) in &mut self.peers {
            if let Some(id) = peer.update(local).filter(|id| id != key) {
                renamed.push((key.clone(), id));
            }
        }
        for (key, id) in renamed {
            if let Some(peer) = self.peers.remove(&key) {
                self.peers.insert(id.clone(), peer);
                if self.selected.as_ref() == Some(&key) {
                    self.selected = Some(id);
                }
            }
        }
        self.peers.retain(|id, peer| {
            peer.remembered || peer.session.is_some() || self.selected.as_ref() == Some(id)
        });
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
        for view in self.peers.values_mut() {
            if let Some(mut session) = view.session.take() {
                session.stop.cancel();
                tasks.extend(session.task.take());
            }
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

    fn select(&mut self, id: &str) {
        if self.selected.as_deref() != Some(id) {
            self.hide_screen();
            self.selected = Some(id.to_owned());
        }
    }

    fn connect(&mut self, target: Target, automatic: bool) {
        let Some(vault) = self.vault.clone() else {
            return;
        };
        let (id, name) = match &target {
            Target::Saved { id, peer } => (id.clone(), peer.name.clone()),
            Target::Code { .. } => match crate::config::hosts::new_id() {
                Ok(id) => (id, "Новое подключение".to_owned()),
                Err(error) => {
                    self.client_error = Some(error.to_string());
                    return;
                }
            },
        };
        self.select(&id);
        let view = self.peers.entry(id).or_default();
        if view.session.is_some() {
            return;
        }
        view.name = name;
        view.remembered = matches!(target, Target::Saved { .. });
        view.files = None;
        view.error = None;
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
                        name: client.name.clone(), id: client.id.clone(), commands, link: client.link.clone(),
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
        view.session = Some(Session {
            stop,
            task: Some(task),
            results,
        });
    }

    fn saved_peers(&self) -> BTreeMap<String, (String, SocketAddrV4)> {
        self.vault
            .as_ref()
            .and_then(|vault| vault.lock().ok())
            .map(|vault| {
                vault
                    .devices()
                    .peers
                    .iter()
                    .map(|(id, peer)| (id.clone(), (peer.name.clone(), peer.address)))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn cards(&mut self, ui: &mut Ui, compact: bool, active: bool) -> bool {
        let saved = self.saved_peers();
        let names: BTreeMap<_, _> = saved
            .iter()
            .map(|(id, (name, _))| (id.as_str(), name.as_str()))
            .chain(self.peers.iter().filter_map(|(id, peer)| {
                (!saved.contains_key(id)
                    && (peer.session.is_some() || self.selected.as_ref() == Some(id)))
                .then_some((id.as_str(), peer.name.as_str()))
            }))
            .collect();
        if self
            .peers
            .values()
            .any(|peer| matches!(peer.status(), Status::Online(_)))
        {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        let mut clicked = None;
        for (id, name) in names {
            let status = self.peers.get(id).map_or(Status::Offline, PeerView::status);
            let card = Card {
                title: name,
                protocol: "P2P",
                icon: Icon::Local,
                status,
                detail: None,
                selected: active && self.selected.as_deref() == Some(id),
            };
            if let Some(action) = ui.push_id(("P2P", id), |ui| card.show(ui, compact)).inner {
                clicked = Some((id.to_owned(), action));
            }
        }
        match clicked {
            Some((id, Action::Select)) => {
                self.select(&id);
                self.connect_saved(&id, false);
                true
            }
            Some((id, Action::Disconnect)) => {
                if let Some(peer) = self.peers.get_mut(&id) {
                    peer.disconnect();
                }
                false
            }
            None => false,
        }
    }

    #[cfg(all(windows, feature = "remote-screen"))]
    fn selected_desktop(&mut self) -> Option<&mut super::remote_screen::Screen> {
        let files = self
            .peers
            .get_mut(self.selected.as_ref()?)?
            .files
            .as_mut()?;
        files.desktop.as_mut()
    }

    #[cfg(all(windows, feature = "remote-screen"))]
    pub fn fullscreen_controls(&mut self, ui: &mut Ui) {
        if let Some(peer) = self.selected.as_ref().and_then(|id| self.peers.get_mut(id))
            && let Some(files) = &mut peer.files
            && files.desktop_tab
            && let Some(desktop) = &mut files.desktop
        {
            desktop.select_monitor(ui, false);
            desktop.paste_menu(ui, false);
        }
    }

    pub fn show(&mut self, ui: &mut Ui, fullscreen: bool, input_blocked: bool) -> bool {
        if input_blocked {
            self.release_input();
        }
        let Some(id) = self.selected.clone() else {
            ui.label("Выберите сохранённый компьютер или введите токен.");
            return false;
        };
        let Some(peer) = self.peers.get_mut(&id) else {
            ui.label("Выберите компьютер в боковой панели.");
            return false;
        };
        if let Some(error) = &peer.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        match peer.status() {
            Status::Offline => {
                if ui.button("Подключиться").clicked() {
                    self.connect_saved(&id, false);
                }
                return false;
            }
            Status::Connecting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Подключаюсь…");
                    if ui.button("Отменить").clicked() {
                        peer.disconnect();
                    }
                });
                return false;
            }
            Status::Online(_) => {}
        }
        let Some(files) = &mut peer.files else {
            return false;
        };
        #[cfg(all(windows, feature = "remote-screen"))]
        let mut toggle_fullscreen = false;
        #[cfg(all(windows, feature = "remote-screen"))]
        let mut disconnect = false;
        #[cfg(not(all(windows, feature = "remote-screen")))]
        let toggle_fullscreen = false;
        if !fullscreen {
            session_nav::toolbar(ui, |ui| {
                #[cfg(all(windows, feature = "remote-screen"))]
                if let Some(desktop) = &mut files.desktop {
                    if ui
                        .selectable_value(&mut files.desktop_tab, true, "Экран")
                        .changed()
                    {
                        desktop.start(&files.link, &self.runtime, ui.ctx());
                    }
                    if ui
                        .selectable_value(&mut files.desktop_tab, false, "Файлы")
                        .changed()
                    {
                        desktop.hide();
                    }
                    if files.desktop_tab {
                        desktop.update(ui.ctx(), self.settings.desktop_quality);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let compact = ui.available_width() < 530.0;
                            let close = session_nav::icon_button(
                                ui,
                                Icon::Close,
                                "Отключиться · правый щелчок для остановки просмотра",
                                true,
                            );
                            disconnect = close.clicked();
                            close.context_menu(|ui| {
                                if ui.button("Остановить просмотр").clicked() {
                                    desktop.stop();
                                    ui.close();
                                }
                            });
                            toggle_fullscreen = session_nav::icon_button(
                                ui,
                                Icon::Fullscreen,
                                "Полный экран (F11)",
                                false,
                            )
                            .clicked();
                            desktop.controls(ui, compact);
                            desktop.paste_menu(ui, compact);
                            desktop.select_monitor(ui, compact);
                        });
                    }
                    return;
                }
                ui.label("Файлы");
            });
        }
        #[cfg(all(windows, feature = "remote-screen"))]
        if disconnect {
            peer.disconnect();
            return false;
        }
        #[cfg(all(windows, feature = "remote-screen"))]
        if files.desktop_tab
            && let Some(desktop) = &mut files.desktop
        {
            if fullscreen {
                desktop.update(ui.ctx(), self.settings.desktop_quality);
            }
            desktop.show(ui, &files.link, &self.runtime, input_blocked);
            return toggle_fullscreen;
        }
        files.browser.show(ui, &files.commands);
        toggle_fullscreen
    }

    pub fn prepare_token(&mut self) {
        if self
            .invitation
            .as_ref()
            .is_none_or(|(_, expires)| *expires <= Instant::now())
        {
            self.start_listener(true);
        }
    }

    pub fn own_token(&mut self, ui: &mut Ui) {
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
        if let Some((token, expires)) = &self.invitation {
            let remaining = expires.saturating_duration_since(Instant::now()).as_secs();
            ui.label(format!(
                "Ожидаю подключение · {:02}:{:02}",
                remaining / 60,
                remaining % 60
            ));
            ui.add(egui::Label::new(egui::RichText::new(token.expose_secret()).monospace()).wrap());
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

    pub fn connect_token(&mut self, ui: &mut Ui) -> bool {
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
            return self.client_error.is_none();
        }
        if let Some(error) = &self.client_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        false
    }

    fn saved_devices(&mut self, ui: &mut Ui) {
        let peers = self.saved_peers();
        if peers.is_empty() {
            return;
        }
        ui.separator();
        ui.label("Запомненные компьютеры");
        egui::ScrollArea::vertical()
            .max_height(230.0)
            .show(ui, |ui| {
                for (id, (name, address)) in peers {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(name).on_hover_text(address.to_string());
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
                            if result.is_ok() {
                                self.peers.remove(&id);
                                if self.selected.as_ref() == Some(&id) {
                                    self.selected = None;
                                }
                            }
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
        #[cfg(all(windows, feature = "remote-screen"))]
        desktop_quality_buttons(ui, &mut proposed.desktop_quality);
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
        self.saved_devices(ui);
        if let Some(error) = &self.client_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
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

#[cfg(all(windows, feature = "remote-screen"))]
fn desktop_quality_buttons(ui: &mut Ui, mode: &mut crate::config::DesktopQuality) {
    use crate::config::DesktopQuality::{Balanced, Economy, Sharp};

    ui.label("Качество удалённого экрана");
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(mode, Sharp, "Чёткий");
        ui.selectable_value(mode, Balanced, "Баланс");
        ui.selectable_value(mode, Economy, "Экономия трафика");
    });
    ui.small(match *mode {
        Sharp => "Для мелкого текста и кода. При слабой связи снижается частота кадров.",
        Balanced => "Разрешение и частота кадров подстраиваются под скорость соединения.",
        Economy => "Для медленной сети. Меньше трафика, ниже детализация.",
    });
}

fn mode_buttons(ui: &mut Ui, mode: &mut StartMode) {
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(mode, StartMode::Ssh, "SSH");
        ui.selectable_value(mode, StartMode::Receive, "Создать токен");
        ui.selectable_value(mode, StartMode::Connect, "Ввести токен");
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::vault::UnlockedVault;
    use std::sync::{Arc, Mutex};
    use tokio::time::{sleep, timeout};

    #[tokio::test]
    async fn switching_saved_peers_preserves_both_connections() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let password = SecretString::from("пароль локальной проверки");
        let vault = |name: &str| -> Result<Vault> {
            Ok(Arc::new(Mutex::new(UnlockedVault::create(
                &root.join(name),
                &password,
            )?)))
        };
        let first = Listener::start(vault("first.enc")?, root.join("first"), 0, |_| {}).await?;
        let second = Listener::start(vault("second.enc")?, root.join("second"), 0, |_| {}).await?;
        let mut panel = Panel::new(
            Paths {
                executable: root.join("remote-nexus.exe"),
                config: root.to_owned(),
                logs: root.join("logs"),
                cache: root.join("cache"),
            },
            Handle::current(),
            Gui::default(),
            Settings::default(),
        );
        panel.unlock(vault("client.enc")?);

        for (count, listener) in [(1, &first), (2, &second)] {
            let text = listener.invite(Ipv4Addr::LOCALHOST, true)?;
            panel.connect(
                Target::Code {
                    text,
                    remember: true,
                },
                false,
            );
            timeout(Duration::from_secs(10), async {
                loop {
                    panel.update();
                    if panel
                        .peers
                        .values()
                        .filter(|view| matches!(view.status(), Status::Online(_)))
                        .count()
                        == count
                    {
                        break;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await?;
        }

        let ids: Vec<_> = panel.saved_peers().into_keys().collect();
        assert_eq!(ids.len(), 2);
        let a = &ids[0];
        let b = &ids[1];
        let link_id = panel.peers[a].files.as_ref().unwrap().link.stable_id();
        panel.connect_saved(a, false);
        panel.connect_saved(b, false);
        assert_eq!(
            panel.peers[a].files.as_ref().unwrap().link.stable_id(),
            link_id
        );
        panel.peers.get_mut(b).unwrap().disconnect();
        assert!(
            panel.peers[a]
                .files
                .as_ref()
                .unwrap()
                .link
                .close_reason()
                .is_none()
        );
        for task in panel.shutdown() {
            timeout(Duration::from_secs(3), task).await??;
        }
        Ok(())
    }
}
