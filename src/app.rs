use std::sync::{
    Arc, Mutex,
    mpsc::{self, Receiver, Sender},
};

use eframe::egui::{self, CentralPanel, Context, Frame, Key, Margin, ViewportCommand};
use secrecy::SecretString;
use tokio::runtime::Handle;

use crate::{
    config::{
        Paths, Settings, autostart,
        vault::{self, UnlockedVault},
    },
    mcp::Vault,
    tray::{self, Tray},
    ui::{login::Login, mcp, theme, workspace::Workspace},
    updater::{self, Available},
};

mod shell;

use shell::Dialog;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveSession {
    Ssh,
    #[cfg(feature = "agent")]
    Peer,
    #[cfg(all(windows, feature = "android"))]
    Android,
}

enum Event {
    Vault(Result<Box<UnlockedVault>, vault::Error>),
    #[cfg(windows)]
    WindowsUnlockChanged(anyhow::Result<bool>),
    Autostart(anyhow::Result<bool>),
    UpdateFound(anyhow::Result<Option<Available>>),
    UpdateInstalled(anyhow::Result<()>),
    #[cfg(target_os = "linux")]
    TrayAvailable(bool),
}

pub struct Shutdown {
    pub tasks: Vec<tokio::task::JoinHandle<()>>,
    pub restart: bool,
}

pub struct Desktop {
    paths: Paths,
    runtime: Handle,
    events: Receiver<Event>,
    sender: Sender<Event>,
    settings: Settings,
    login: Login,
    creating_vault: bool,
    vault: Option<Vault>,
    mcp: mcp::Panel,
    #[cfg(feature = "agent")]
    devices: crate::ui::devices::Panel,
    #[cfg(all(windows, feature = "android"))]
    android: crate::ui::android::Panel,
    #[cfg(all(windows, feature = "android"))]
    hidden_in_tray: bool,
    update: Option<Available>,
    checking_update: bool,
    installing_update: bool,
    update_message: Option<String>,
    restart: bool,
    tray: Option<Tray>,
    autostart: Option<bool>,
    autostart_pending: bool,
    #[cfg(windows)]
    windows_unlock: bool,
    #[cfg(windows)]
    windows_unlock_pending: bool,
    settings_error: Option<String>,
    dialog: Option<Dialog>,
    collapsed: bool,
    active: ActiveSession,
    reveal_fullscreen: bool,
    fullscreen: bool,
    #[cfg(windows)]
    fullscreen_was_maximized: bool,
    quitting: bool,
    workspace: Workspace,
    tray_rows: Option<Vec<(String, &'static str)>>,
    closing: Sender<Shutdown>,
}

impl Desktop {
    pub fn new(
        context: &eframe::CreationContext<'_>,
        paths: Paths,
        settings: Settings,
        creating_vault: bool,
        runtime: Handle,
        workspace: Workspace,
        closing: Sender<Shutdown>,
    ) -> Self {
        let ctx = &context.egui_ctx;
        theme::install_fonts(ctx);
        theme::apply(ctx, settings.light_theme);
        let (sender, events) = mpsc::channel();
        #[cfg(feature = "agent")]
        let devices =
            crate::ui::devices::Panel::new(paths.clone(), runtime.clone(), ctx.clone(), settings);
        let mut app = Self {
            paths,
            runtime,
            events,
            sender,
            settings,
            creating_vault,
            login: Login::default(),
            vault: None,
            mcp: mcp::Panel::default(),
            #[cfg(feature = "agent")]
            devices,
            #[cfg(all(windows, feature = "android"))]
            android: crate::ui::android::Panel::default(),
            #[cfg(all(windows, feature = "android"))]
            hidden_in_tray: false,
            update: None,
            checking_update: false,
            installing_update: false,
            update_message: None,
            restart: false,
            tray: None,
            autostart: None,
            autostart_pending: false,
            #[cfg(windows)]
            windows_unlock: false,
            #[cfg(windows)]
            windows_unlock_pending: false,
            settings_error: None,
            dialog: None,
            collapsed: false,
            active: ActiveSession::Ssh,
            reveal_fullscreen: false,
            fullscreen: false,
            #[cfg(windows)]
            fullscreen_was_maximized: false,
            quitting: false,
            workspace,
            tray_rows: None,
            closing,
        };
        #[cfg(windows)]
        app.setup_tray(ctx);
        #[cfg(target_os = "linux")]
        {
            let sender = app.sender.clone();
            let ctx = ctx.clone();
            app.runtime.spawn(async move {
                let _ = sender.send(Event::TrayAvailable(tray::available().await));
                ctx.request_repaint();
            });
        }
        app.query_autostart(ctx, None);
        #[cfg(windows)]
        app.open_vault_from_windows(ctx);
        app.check_update(ctx);
        app
    }

    fn setup_tray(&mut self, ctx: &Context) {
        match Tray::new(ctx) {
            Ok(tray) => {
                self.tray = Some(tray);
                self.tray_rows = None;
            }
            Err(error) => tracing::warn!(причина = %error, "Системный трей недоступен"),
        }
    }

    fn query_autostart(&mut self, ctx: &Context, enabled: Option<bool>) {
        self.autostart_pending = true;
        self.settings_error = None;
        let ctx = ctx.clone();
        let executable = self.paths.executable.clone();
        let sender = self.sender.clone();
        self.runtime.spawn(async move {
            let result = match enabled {
                Some(enabled) => autostart::set(&executable, enabled).await,
                None => autostart::status(&executable).await,
            };
            let _ = sender.send(Event::Autostart(result));
            ctx.request_repaint();
        });
    }

    fn open_vault(&self, ctx: &Context, password: SecretString) {
        let path = self.paths.vault();
        let sender = self.sender.clone();
        let ctx = ctx.clone();
        let creating = self.creating_vault;
        self.runtime.spawn_blocking(move || {
            let result = if creating {
                UnlockedVault::create(&path, &password)
            } else {
                UnlockedVault::open(&path, &password)
            };
            let _ = sender.send(Event::Vault(result.map(Box::new)));
            ctx.request_repaint();
        });
    }

    #[cfg(windows)]
    fn open_vault_from_windows(&mut self, ctx: &Context) {
        if self.creating_vault {
            return;
        }
        let path = self.paths.vault();
        match vault::windows_unlock::enabled(&path) {
            Ok(false) => return,
            Ok(true) => self.windows_unlock = true,
            Err(error) => {
                tracing::warn!(причина = %error, "Не удалось проверить ключ авторазблокировки Windows");
                return;
            }
        }
        self.login.busy = true;
        let sender = self.sender.clone();
        let ctx = ctx.clone();
        self.runtime.spawn_blocking(move || {
            let result = vault::windows_unlock::open(&path).map(Box::new);
            let _ = sender.send(Event::Vault(result));
            ctx.request_repaint();
        });
    }

    #[cfg(windows)]
    fn set_windows_unlock(&mut self, ctx: &Context, enabled: bool) {
        let Some(vault) = self.vault.clone() else {
            return;
        };
        self.windows_unlock_pending = true;
        self.settings_error = None;
        let sender = self.sender.clone();
        let ctx = ctx.clone();
        self.runtime.spawn_blocking(move || {
            let result = vault::windows_unlock::set(&vault, enabled).map(|()| enabled);
            let _ = sender.send(Event::WindowsUnlockChanged(result));
            ctx.request_repaint();
        });
    }

    fn check_update(&mut self, ctx: &Context) {
        self.checking_update = true;
        self.update_message = None;
        let sender = self.sender.clone();
        let ctx = ctx.clone();
        self.runtime.spawn_blocking(move || {
            let _ = sender.send(Event::UpdateFound(updater::check()));
            ctx.request_repaint();
        });
    }

    fn install_update(&mut self, ctx: &Context) {
        let Some(update) = self.update.clone() else {
            return;
        };
        self.installing_update = true;
        self.update_message = None;
        let sender = self.sender.clone();
        let ctx = ctx.clone();
        let cache = self.paths.cache.clone();
        self.runtime.spawn_blocking(move || {
            let _ = sender.send(Event::UpdateInstalled(updater::install(&update, &cache)));
            ctx.request_repaint();
        });
    }

    fn receive_events(&mut self, ctx: &Context) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Vault(result) => {
                    self.login.busy = false;
                    match result {
                        Ok(vault) => {
                            let vault = Arc::new(Mutex::new(*vault));
                            self.mcp.configure(
                                ctx,
                                &self.runtime,
                                &self.paths,
                                self.settings,
                                &vault,
                            );
                            #[cfg(feature = "agent")]
                            self.devices.unlock(vault.clone());
                            #[cfg(all(windows, feature = "android"))]
                            {
                                self.android.load_wifi(&vault);
                                self.android.scan(&self.runtime, ctx);
                            }
                            self.vault = Some(vault);
                            self.creating_vault = false;
                            tracing::info!("Хранилище разблокировано");
                            self.dialog = None;
                            if self.fullscreen {
                                self.toggle_fullscreen(ctx);
                            }
                            #[cfg(feature = "agent")]
                            let minimize = {
                                use crate::config::devices::StartMode;
                                if self.devices.has_selection() {
                                    self.active = ActiveSession::Peer;
                                }
                                self.dialog = match self.settings.device_mode {
                                    StartMode::Receive => Some(Dialog::MyToken),
                                    StartMode::Connect if self.active != ActiveSession::Peer => {
                                        Some(Dialog::Token)
                                    }
                                    _ => None,
                                };
                                self.devices.should_minimize()
                            };
                            #[cfg(not(feature = "agent"))]
                            let minimize = true;
                            if minimize {
                                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                            }
                        }
                        Err(error) => {
                            tracing::warn!(причина = %format_args!("{error:#}"), "Не удалось открыть хранилище");
                            self.login.error = Some(error.to_string());
                        }
                    }
                }
                #[cfg(windows)]
                Event::WindowsUnlockChanged(result) => {
                    self.windows_unlock_pending = false;
                    match result {
                        Ok(enabled) => self.windows_unlock = enabled,
                        Err(error) => {
                            self.settings_error = Some(error.to_string());
                            tracing::warn!(причина = %format_args!("{error:#}"), "Не удалось изменить авторазблокировку Windows");
                        }
                    }
                }
                Event::Autostart(result) => {
                    self.autostart_pending = false;
                    match result {
                        Ok(enabled) => self.autostart = Some(enabled),
                        Err(error) => {
                            self.autostart = None;
                            self.settings_error = Some(error.to_string());
                            tracing::warn!(причина = %format_args!("{error:#}"), "Не удалось проверить или изменить автозапуск");
                        }
                    }
                }
                Event::UpdateFound(result) => {
                    self.checking_update = false;
                    match result {
                        Ok(available) => {
                            self.update = available;
                            if self.update.is_none() {
                                self.update_message = Some("Новых релизов нет".to_owned());
                            }
                        }
                        Err(error) => {
                            self.update_message = Some(error.to_string());
                            tracing::warn!(причина = %format_args!("{error:#}"), "Проверка обновлений завершилась с ошибкой");
                        }
                    }
                }
                Event::UpdateInstalled(result) => {
                    self.installing_update = false;
                    match result {
                        Ok(()) => {
                            self.restart = true;
                            self.quitting = true;
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                        Err(error) => {
                            self.update_message = Some(error.to_string());
                            tracing::warn!(причина = %format_args!("{error:#}"), "Не удалось установить обновление");
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                Event::TrayAvailable(available) => {
                    if available {
                        self.setup_tray(ctx);
                    } else {
                        tracing::info!("В рабочей среде отсутствует системный трей");
                    }
                }
            }
        }
    }

    fn toggle_fullscreen(&mut self, ctx: &Context) {
        self.fullscreen = !self.fullscreen;
        self.reveal_fullscreen = false;
        #[cfg(windows)]
        {
            // Обычное развёрнутое окно остаётся в композиции Windows при Print Screen.
            // OpenGL-драйвер может переключить окно размером с монитор на прямой вывод.
            if self.fullscreen {
                self.fullscreen_was_maximized =
                    ctx.input(|input| input.viewport().maximized.unwrap_or(false));
                ctx.send_viewport_cmd(ViewportCommand::Decorations(false));
                ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
            } else {
                ctx.send_viewport_cmd(ViewportCommand::Decorations(true));
                ctx.send_viewport_cmd(ViewportCommand::Maximized(self.fullscreen_was_maximized));
            }
        }
        #[cfg(not(windows))]
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn select_session(&mut self, active: ActiveSession) {
        if self.active != active {
            #[cfg(feature = "agent")]
            if self.active == ActiveSession::Peer {
                self.devices.hide_screen();
            }
            #[cfg(all(windows, feature = "android"))]
            if self.active == ActiveSession::Android {
                self.android.release_input();
            }
            self.active = active;
        }
    }
}

impl eframe::App for Desktop {
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        let mut tasks = self.workspace.close();
        tasks.extend(self.mcp.stop());
        #[cfg(feature = "agent")]
        tasks.extend(self.devices.shutdown());
        #[cfg(all(windows, feature = "android"))]
        tasks.extend(self.android.shutdown());
        let _ = self.closing.send(Shutdown {
            tasks,
            restart: self.restart,
        });
    }

    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.receive_events(ctx);
        self.mcp.update(self.settings.mcp_port);
        #[cfg(all(windows, feature = "android"))]
        {
            let visible = self.active == ActiveSession::Android
                && !self.hidden_in_tray
                && !ctx.input(|input| input.viewport().minimized.unwrap_or(false));
            self.android
                .set_mcp(self.mcp.listening().then_some(&self.mcp.android));
            self.android
                .update(&self.runtime, ctx, self.vault.as_ref(), visible);
            if !ctx.input(|input| input.focused) {
                self.android.release_input();
            }
        }
        #[cfg(feature = "agent")]
        {
            self.devices.update();
            if !ctx.input(|input| input.focused) {
                self.devices.release_input();
            }
        }
        if let Some(vault) = &self.vault
            && let Ok(mut vault) = vault.lock()
        {
            self.workspace.update(ctx, &mut vault);
            if self.settings.mcp_enabled
                && let Ok(mut statuses) = self.mcp.statuses.write()
            {
                *statuses = self.workspace.mcp_statuses();
            }
            if let Some(tray) = &self.tray {
                let rows = self.workspace.tray_rows();
                if self.tray_rows.as_ref() != Some(&rows) {
                    if let Err(error) = tray.update(&rows) {
                        tracing::warn!(причина = %error, "Не удалось обновить системный трей");
                    }
                    self.tray_rows = Some(rows);
                }
            }
        }
        if let Some(tray) = &self.tray {
            for action in tray.events() {
                match action {
                    tray::Action::Restore => {
                        #[cfg(all(windows, feature = "android"))]
                        {
                            self.hidden_in_tray = false;
                            ctx.request_repaint();
                        }
                        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                        ctx.send_viewport_cmd(ViewportCommand::Focus);
                    }
                    tray::Action::Quit if !self.installing_update => {
                        self.quitting = true;
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    }
                    tray::Action::Quit => {}
                }
            }
            if !self.quitting
                && !self.installing_update
                && ctx.input(|input| input.viewport().close_requested())
            {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                #[cfg(all(windows, feature = "android"))]
                {
                    self.hidden_in_tray = true;
                    ctx.request_repaint();
                }
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
        }
        if self.installing_update && ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if ui.input_mut(|input| {
            let mut toggle = false;
            input.events.retain(|event| {
                if let egui::Event::Key {
                    key: Key::F11,
                    modifiers,
                    pressed,
                    repeat,
                    ..
                } = event
                    && modifiers.is_none()
                {
                    toggle |= *pressed && !*repeat && input.focused;
                    return false;
                }
                true
            });
            toggle
        }) {
            self.toggle_fullscreen(&ctx);
        }
        if self.fullscreen {
            self.fullscreen_overlay(&ctx);
        }
        if !self.fullscreen {
            self.sidebar(ui);
        }
        CentralPanel::default()
            .frame(
                Frame::central_panel(ui.style()).inner_margin(Margin::same(if self.fullscreen {
                    0
                } else {
                    6
                })),
            )
            .show(ui, |ui| {
                #[cfg(feature = "agent")]
                if self.vault.is_some() && self.active == ActiveSession::Peer {
                    if self.devices.show(
                        ui,
                        self.fullscreen,
                        self.dialog.is_some()
                            || self.reveal_fullscreen
                            || self.workspace.dialog_open(),
                    ) {
                        self.toggle_fullscreen(&ctx);
                    }
                    return;
                }
                #[cfg(all(windows, feature = "android"))]
                if self.active == ActiveSession::Android
                    && let Some(vault) = &self.vault
                {
                    if self.android.show(
                        ui,
                        &self.runtime,
                        vault,
                        self.fullscreen,
                        self.dialog.is_some()
                            || self.reveal_fullscreen
                            || self.workspace.dialog_open(),
                    ) {
                        self.toggle_fullscreen(&ctx);
                    }
                    return;
                }
                if let Some(vault) = &self.vault
                    && let Ok(vault) = vault.lock()
                {
                    self.workspace
                        .show(ui, &self.runtime, &vault, self.fullscreen);
                } else if let Some(password) = self.login.show(ui, self.creating_vault) {
                    self.open_vault(&ctx, password);
                }
            });
        self.modal(&ctx);
        if let Some(vault) = &self.vault
            && let Ok(mut vault) = vault.lock()
        {
            self.workspace.dialogs(&ctx, &self.runtime, &mut vault);
        }
    }
}
