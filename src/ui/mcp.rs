use std::sync::mpsc::{self, Receiver};

use eframe::egui;
use secrecy::SecretString;
use tokio::{runtime::Handle, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{
    config::{Paths, Settings},
    mcp::{self, Access, Statuses, Vault},
};

#[derive(Default)]
pub struct Panel {
    #[cfg(all(windows, feature = "android"))]
    pub android: crate::android::bridge::Registry,
    pub statuses: Statuses,
    server: Option<Running>,
    token: Option<SecretString>,
    state: String,
    invalid: bool,
    listening: bool,
    draft_port: Option<u16>,
}

struct Running {
    stop: CancellationToken,
    task: JoinHandle<()>,
    events: Receiver<Result<(), String>>,
}

impl Panel {
    pub fn configure(
        &mut self,
        ctx: &egui::Context,
        runtime: &Handle,
        paths: &Paths,
        settings: Settings,
        vault: &Vault,
    ) {
        let previous = self.stop();
        self.token = None;
        self.state.clear();
        self.invalid = false;
        self.listening = false;
        if !settings.mcp_enabled {
            return;
        }
        let token = match vault
            .lock()
            .map_err(|_| anyhow::anyhow!("Хранилище недоступно"))
            .and_then(|mut vault| mcp::token(&mut vault))
        {
            Ok(token) => token,
            Err(error) => {
                self.state = error.to_string();
                self.invalid = true;
                return;
            }
        };
        let access = Access::new(paths.clone(), vault.clone(), self.statuses.clone());
        #[cfg(all(windows, feature = "android"))]
        let access = access.with_android(self.android.clone());
        let (sender, events) = mpsc::channel();
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let gui = ctx.clone();
        let server_token = token.clone();
        let port = settings.mcp_port;
        let task = runtime.spawn(async move {
            if let Some(mut previous) = previous
                && tokio::time::timeout(std::time::Duration::from_secs(2), &mut previous)
                    .await
                    .is_err()
            {
                previous.abort();
                let _ = previous.await;
            }
            if cancel.is_cancelled() {
                return;
            }
            let result = mcp::serve_http(access, port, server_token, cancel.clone(), || {
                let _ = sender.send(Ok(()));
                gui.request_repaint();
            })
            .await;
            if let Err(error) = result {
                tracing::warn!(причина = %error, "Ошибка локального сервера MCP");
                let _ = sender.send(Err(error.to_string()));
                gui.request_repaint();
            }
        });
        self.token = Some(token);
        self.state = "Запускаю локальный MCP…".to_owned();
        self.server = Some(Running { stop, task, events });
    }

    pub fn stop(&mut self) -> Option<JoinHandle<()>> {
        #[cfg(all(windows, feature = "android"))]
        self.android.clear();
        self.listening = false;
        let server = self.server.take()?;
        server.stop.cancel();
        Some(server.task)
    }

    pub fn update(&mut self, port: u16) {
        if let Some(server) = &self.server {
            for event in server.events.try_iter() {
                match event {
                    Ok(()) => {
                        self.listening = true;
                        self.state = format!("http://127.0.0.1:{port}/mcp");
                    }
                    Err(error) => {
                        self.state = error;
                        self.invalid = true;
                        self.listening = false;
                    }
                }
            }
        }
    }

    pub fn listening(&self) -> bool {
        self.listening
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        paths: &Paths,
        settings: Settings,
        unlocked: bool,
    ) -> Option<Settings> {
        ui.heading("Подключение MCP");
        if !unlocked {
            ui.small("Разблокируйте хранилище, чтобы настроить MCP.");
            return None;
        }
        let mut proposed = settings;
        if ui
            .checkbox(&mut proposed.mcp_enabled, "Включить MCP")
            .changed()
        {
            return Some(proposed);
        }
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label("Локальный порт");
            let port = self.draft_port.get_or_insert(settings.mcp_port);
            ui.add(egui::DragValue::new(port).range(1..=65535));
            if ui
                .add_enabled(*port != settings.mcp_port, egui::Button::new("Применить"))
                .clicked()
            {
                proposed.mcp_port = *port;
                changed = true;
            }
        });
        if settings.mcp_enabled {
            if self.invalid {
                ui.colored_label(ui.visuals().error_fg_color, &self.state);
                changed |= ui.button("Повторить запуск MCP").clicked();
            } else {
                ui.small(&self.state);
            }
            self.configuration(ui, paths, settings.mcp_port);
        }
        changed.then_some(proposed)
    }

    pub fn configuration(&self, ui: &mut egui::Ui, paths: &Paths, port: u16) {
        ui.horizontal_wrapped(|ui| {
            if let Some(token) = &self.token
                && ui.button("Скопировать для Cursor").clicked()
            {
                self.copy(ui, paths, Some((port, token)));
            }
            if ui.button("Скопировать для Claude Desktop").clicked() {
                self.copy(ui, paths, None);
            }
        });
    }

    fn copy(&self, ui: &egui::Ui, paths: &Paths, http: Option<(u16, &SecretString)>) {
        match mcp::copy_config(&paths.executable, http) {
            Ok(config) => ui.ctx().copy_text(config),
            Err(error) => {
                tracing::warn!(причина = %error, "Не удалось скопировать конфигурацию MCP")
            }
        }
    }
}
