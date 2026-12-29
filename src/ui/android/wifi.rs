use std::net::SocketAddr;

use anyhow::Result;
use eframe::egui::{self, Ui};
use tokio::{runtime::Handle, sync::oneshot};
use zeroize::Zeroize;

use crate::{android::wireless, config::vault::SharedVault};

pub fn field(ui: &mut Ui, edit: egui::TextEdit<'_>) {
    let width = ui.available_width().min(580.0);
    ui.add_sized(
        [width, 36.0],
        edit.font(egui::TextStyle::Body).desired_width(width),
    );
}

#[derive(Default)]
pub struct Form {
    pairing_address: String,
    session_address: String,
    code: String,
    pending: Option<oneshot::Receiver<Result<String>>>,
    message: Option<String>,
}

impl Form {
    pub fn clear_code(&mut self) {
        self.code.zeroize();
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        runtime: &Handle,
        vault: &SharedVault,
        active: Vec<String>,
    ) -> Option<String> {
        if let Some(pending) = &mut self.pending {
            match pending.try_recv() {
                Ok(Ok(id)) => {
                    self.pending = None;
                    self.pairing_address.clear();
                    self.session_address.clear();
                    return Some(id);
                }
                Ok(Err(error)) => {
                    self.pending = None;
                    self.message = Some(error.to_string());
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.pending = None;
                    self.message = Some("Сопряжение прервалось".to_owned());
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        ui.label("На телефоне откройте «Для разработчиков → Беспроводная отладка → Сопряжение по коду». Телефон и ПК должны быть в одной сети.");
        ui.add_enabled_ui(self.pending.is_none(), |ui| {
            ui.label("Адрес и порт из окна с кодом");
            field(
                ui,
                egui::TextEdit::singleline(&mut self.pairing_address)
                    .hint_text("192.168.1.12:45678"),
            );
            ui.label("Код сопряжения");
            field(
                ui,
                egui::TextEdit::singleline(&mut self.code)
                    .password(true)
                    .char_limit(6),
            );
            ui.label("Адрес с главного экрана беспроводной отладки");
            field(
                ui,
                egui::TextEdit::singleline(&mut self.session_address)
                    .hint_text("Пусто для поиска в сети"),
            );
            if ui.button("Сопрячь и подключить").clicked() {
                self.submit(ui, runtime, vault, active);
            }
        });
        if self.pending.is_some() {
            ui.spinner();
        }
        if let Some(message) = &self.message {
            ui.label(message);
        }
        None
    }

    fn submit(&mut self, ui: &Ui, runtime: &Handle, vault: &SharedVault, active: Vec<String>) {
        let addresses = wireless::address(&self.pairing_address)
            .and_then(|pairing| Ok((pairing, optional_address(&self.session_address)?)));
        let (pairing, session) = match addresses {
            Ok(addresses) => addresses,
            Err(error) => {
                self.message = Some(error.to_string());
                return;
            }
        };
        self.message = None;
        let code = std::mem::take(&mut self.code).into();
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        let vault = vault.clone();
        let ctx = ui.ctx().clone();
        runtime.spawn(async move {
            let _ = tx.send(wireless::pair_device(vault, pairing, code, session, active).await);
            ctx.request_repaint();
        });
    }
}

impl Drop for Form {
    fn drop(&mut self) {
        self.clear_code();
    }
}

pub fn optional_address(value: &str) -> Result<Option<SocketAddr>> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    wireless::address(value).map(Some)
}
