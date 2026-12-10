use std::sync::{
    Arc, Mutex,
    mpsc::{self, Receiver, Sender},
};

use eframe::egui::{
    self, Align, Align2, CentralPanel, Context, Frame, Key, Layout, Margin, Panel, RichText,
    ViewportCommand,
};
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

enum Event {
    Vault(Result<UnlockedVault, vault::Error>),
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
    update: Option<Available>,
    checking_update: bool,
    installing_update: bool,
    update_message: Option<String>,
    restart: bool,
    tray: Option<Tray>,
    autostart: Option<bool>,
    autostart_pending: bool,
    settings_error: Option<String>,
    show_settings: bool,
    show_instruction: bool,
    fullscreen: bool,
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
            update: None,
            checking_update: false,
            installing_update: false,
            update_message: None,
            restart: false,
            tray: None,
            autostart: None,
            autostart_pending: false,
            settings_error: None,
            show_settings: false,
            show_instruction: false,
            fullscreen: false,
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
            let _ = sender.send(Event::Vault(result));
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
                            let vault = Arc::new(Mutex::new(vault));
                            self.mcp.configure(
                                ctx,
                                &self.runtime,
                                &self.paths,
                                self.settings,
                                &vault,
                            );
                            #[cfg(feature = "agent")]
                            self.devices.unlock(vault.clone());
                            self.vault = Some(vault);
                            self.creating_vault = false;
                            tracing::info!("Хранилище разблокировано");
                            self.show_settings = false;
                            self.show_instruction = false;
                            if self.fullscreen {
                                self.toggle_fullscreen(ctx);
                            }
                            #[cfg(feature = "agent")]
                            let minimize = self.devices.should_minimize();
                            #[cfg(not(feature = "agent"))]
                            let minimize = true;
                            if minimize {
                                ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                            }
                        }
                        Err(error) => {
                            tracing::warn!(причина = %error, "Не удалось открыть хранилище");
                            self.login.error = Some(error.to_string());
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
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let frame = Frame::new()
            .fill(ui.visuals().window_fill())
            .inner_margin(Margin::symmetric(20, 10));
        Panel::top("панель").frame(frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("remote-nexus").size(20.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Настройки").clicked() {
                        self.show_settings = true;
                    }
                    if ui.button("Инструкция").clicked() {
                        self.show_instruction = true;
                    }
                });
            });
            #[cfg(feature = "agent")]
            self.devices.nav(ui);
            if let Some(version) = self
                .update
                .as_ref()
                .map(|update| update.version.to_string())
            {
                ui.horizontal(|ui| {
                    ui.label(format!("Доступно обновление {version}"));
                    if self.installing_update {
                        ui.spinner();
                        ui.label("Устанавливаю…");
                    } else if ui.button("Установить и перезапустить").clicked()
                    {
                        self.install_update(ui.ctx());
                    }
                });
                if let Some(error) = &self.update_message {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
            }
        });
    }

    fn settings_window(&mut self, ctx: &Context) {
        let mut open = self.show_settings;
        egui::Window::new("Настройки").open(&mut open).resizable(false).vscroll(true).default_width(410.0).show(ctx, |ui| {
            let mut theme = self.settings;
            if ui.checkbox(&mut theme.light_theme, "Светлая тема").changed() {
                match theme.save(&self.paths) {
                    Ok(()) => {
                        self.settings = theme;
                        theme::apply(ctx, theme.light_theme);
                    }
                    Err(error) => {
                        self.settings_error = Some(error.to_string());
                        tracing::warn!(причина = %format_args!("{error:#}"), "Не удалось сохранить тему");
                    }
                }
            }
            ui.separator();
            let mut enabled = self.autostart.unwrap_or_default();
            let checkbox = egui::Checkbox::new(&mut enabled, "Запускать при входе в систему");
            if ui.add_enabled(self.autostart.is_some() && !self.autostart_pending, checkbox).changed() {
                self.query_autostart(ctx, Some(enabled));
            }
            if self.autostart_pending {
                ui.spinner();
            } else if self.autostart.is_none() && ui.button("Проверить автозапуск снова").clicked() {
                self.query_autostart(ctx, None);
            }
            if let Some(error) = &self.settings_error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.separator();
            if let Some(settings) = self.mcp.show(ui, &self.paths, self.settings, self.vault.is_some())
                && let Some(vault) = &self.vault
            {
                match settings.save(&self.paths) {
                    Ok(()) => {
                        self.settings_error = None;
                        self.settings = settings;
                        self.mcp.configure(ctx, &self.runtime, &self.paths, settings, vault);
                    }
                    Err(error) => self.settings_error = Some(error.to_string()),
                }
            }
            #[cfg(feature = "agent")]
            if self.vault.is_some() {
                ui.separator();
                let mut choice = self.settings;
                self.devices.settings(ui, &mut choice);
                if choice != self.settings {
                    match choice.save(&self.paths) {
                        Ok(()) => {
                            self.settings = choice;
                            self.settings_error = None;
                            self.devices.configure(choice);
                        }
                        Err(error) => self.settings_error = Some(error.to_string()),
                    }
                }
            }
            ui.separator();
            if ui.add_enabled(!self.checking_update && !self.installing_update, egui::Button::new("Проверить обновления")).clicked() {
                self.check_update(ctx);
            }
            if self.checking_update {
                ui.spinner();
            } else if self.update.is_none() && let Some(message) = &self.update_message {
                ui.small(message);
            }
        });
        self.show_settings = open;
    }

    fn instruction_window(&mut self, ctx: &Context) {
        egui::Window::new("Инструкция")
            .open(&mut self.show_instruction)
            .default_width(530.0)
            .vscroll(true)
            .show(ctx, |ui| {
                for line in include_str!("../assets/instruction_ru.md").lines() {
                    if let Some(heading) = line.strip_prefix("## ") {
                        ui.heading(heading);
                    } else if !line.is_empty() {
                        ui.label(line);
                    }
                }
                ui.separator();
                ui.label(format!("Версия {}", env!("CARGO_PKG_VERSION")));
                ui.label(format!("Ревизия {}", env!("GIT_HASH")));
            });
    }
}

impl eframe::App for Desktop {
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        let mut tasks = self.workspace.close();
        tasks.extend(self.mcp.stop());
        #[cfg(feature = "agent")]
        tasks.extend(self.devices.shutdown());
        let _ = self.closing.send(Shutdown {
            tasks,
            restart: self.restart,
        });
    }

    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        self.receive_events(ctx);
        #[cfg(feature = "agent")]
        self.devices.update();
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
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
        }
        if self.installing_update && ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if ui.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: Key::F11,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                )
            })
        }) {
            self.toggle_fullscreen(&ctx);
        }
        if !self.fullscreen {
            self.header(ui);
        }
        #[cfg(feature = "agent")]
        let show_devices =
            self.vault.is_some() && self.devices.mode != crate::config::devices::StartMode::Ssh;
        #[cfg(not(feature = "agent"))]
        let show_devices = false;
        if show_devices {
            #[cfg(feature = "agent")]
            if self.devices.show(ui, self.fullscreen) {
                self.toggle_fullscreen(&ctx);
            }
        } else if let Some(vault) = &self.vault
            && let Ok(mut vault) = vault.lock()
        {
            self.workspace
                .show(ui, &self.runtime, &mut vault, self.fullscreen);
        } else {
            CentralPanel::default().show(ui, |ui| {
                if let Some(password) = self.login.show(ui, self.creating_vault) {
                    self.open_vault(&ctx, password);
                }
            });
        }
        if self.fullscreen {
            egui::Area::new(egui::Id::unique("выход из полноэкранного режима"))
                .order(egui::Order::Foreground)
                .anchor(Align2::CENTER_TOP, [0.0, 10.0])
                .show(&ctx, |ui| {
                    if ui.button("Выйти из полноэкранного режима · F11").clicked()
                    {
                        self.toggle_fullscreen(&ctx);
                    }
                });
        }
        self.instruction_window(&ctx);
        self.settings_window(&ctx);
    }
}
