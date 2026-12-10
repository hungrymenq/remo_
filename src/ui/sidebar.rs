use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use eframe::egui::{self, Color32};
use secrecy::{ExposeSecret, SecretString};
use zeroize::Zeroizing;

use crate::{
    config::{
        hosts::{Host, HostOs, new_id},
        vault::Credentials,
    },
    network::ssh_client::Status,
};

pub fn color(status: Status) -> Color32 {
    match status {
        Status::Connecting => Color32::from_rgb(136, 147, 224),
        Status::Online(ms) if ms > 150 => Color32::from_rgb(240, 177, 86),
        Status::Online(_) => Color32::from_rgb(78, 200, 151),
        Status::Offline => Color32::from_rgb(235, 107, 134),
    }
}

pub struct Edit {
    original: Option<Host>,
    label: String,
    address: String,
    port: u16,
    user: String,
    os: HostOs,
    mcp_enabled: bool,
    mcp_directory: String,
    key: bool,
    original_key: bool,
    secret: Zeroizing<String>,
    path: String,
    error: Option<String>,
}

pub struct Save {
    pub host: Host,
    pub credential: Option<CredentialInput>,
}

pub enum CredentialInput {
    Password(SecretString),
    Key {
        path: PathBuf,
        passphrase: SecretString,
    },
}

impl CredentialInput {
    pub fn load(self) -> Result<Credentials> {
        match self {
            Self::Password(secret) => Ok(Credentials::Password(secret)),
            Self::Key { path, passphrase } => {
                use std::{fs::File, io::Read};
                let file = File::open(path).context("Не удалось открыть файл приватного ключа")?;
                let mut buffer = Zeroizing::new(String::new());
                file.take(256 * 1024 + 1)
                    .read_to_string(&mut buffer)
                    .context("Не удалось прочитать файл приватного ключа")?;
                ensure!(
                    !buffer.is_empty() && buffer.len() <= 256 * 1024,
                    "Размер файла приватного ключа должен быть от 1 до 262144 байт"
                );
                let private_key = SecretString::from(std::mem::take(&mut *buffer));
                let phrase = passphrase.expose_secret();
                russh::keys::decode_secret_key(
                    private_key.expose_secret(),
                    (!phrase.is_empty()).then_some(phrase),
                )
                .context("Не удалось прочитать приватный ключ. Проверьте формат и кодовую фразу")?;
                Ok(Credentials::Key {
                    private_key,
                    passphrase,
                })
            }
        }
    }
}

impl Edit {
    pub fn new(original: Option<Host>, original_key: bool) -> Self {
        Self {
            label: original
                .as_ref()
                .map(|host| host.label.clone())
                .unwrap_or_default(),
            address: original
                .as_ref()
                .map(|host| host.address.clone())
                .unwrap_or_default(),
            port: original.as_ref().map_or(22, |host| host.port),
            user: original
                .as_ref()
                .map(|host| host.user.clone())
                .unwrap_or_default(),
            os: original.as_ref().map_or(HostOs::Linux, |host| host.os),
            mcp_enabled: original.as_ref().is_some_and(|host| host.mcp_enabled),
            mcp_directory: original
                .as_ref()
                .map(|host| host.mcp_directory.clone())
                .unwrap_or_default(),
            original,
            key: original_key,
            original_key,
            secret: Zeroizing::default(),
            path: String::new(),
            error: None,
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, open: &mut bool) -> Option<Save> {
        let mut save = None;
        let title = if self.original.is_some() {
            "Изменить хост"
        } else {
            "Добавить хост"
        };
        egui::Window::new(title)
            .open(open)
            .default_width(400.0)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label("Имя хоста");
                ui.text_edit_singleline(&mut self.label);
                ui.label("Адрес SSH");
                ui.text_edit_singleline(&mut self.address);
                ui.horizontal(|ui| {
                    ui.label("Порт");
                    ui.add(egui::DragValue::new(&mut self.port).range(1..=65535));
                });
                ui.label("Пользователь SSH");
                ui.text_edit_singleline(&mut self.user);
                ui.horizontal(|ui| {
                    ui.label("Система");
                    ui.selectable_value(&mut self.os, HostOs::Linux, "Linux / Ubuntu");
                    ui.selectable_value(&mut self.os, HostOs::Windows, "Windows");
                });
                ui.horizontal(|ui| {
                    ui.label("Вход");
                    ui.selectable_value(&mut self.key, false, "Пароль");
                    ui.selectable_value(&mut self.key, true, "Приватный ключ");
                });
                if self.key {
                    ui.label("Путь к приватному ключу");
                    ui.text_edit_singleline(&mut self.path);
                    super::login::password_field(ui, &mut self.secret, "Кодовая фраза ключа", true);
                } else {
                    super::login::password_field(ui, &mut self.secret, "Пароль SSH", true);
                }
                if self.original.is_some() && self.key == self.original_key {
                    ui.small("Оставьте данные входа пустыми, чтобы сохранить прежние.");
                }
                ui.separator();
                ui.checkbox(&mut self.mcp_enabled, "Разрешить управление ИИ через MCP");
                if self.mcp_enabled {
                    ui.label("Выделенный каталог MCP на хосте");
                    ui.text_edit_singleline(&mut self.mcp_directory);
                    ui.small("Оставьте пустым, если нужны только метрики и диагностика.");
                }
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                if ui.add(super::theme::primary("Сохранить")).clicked() {
                    match self.form() {
                        Ok(value) => save = Some(value),
                        Err(error) => self.error = Some(error.to_string()),
                    }
                }
            });
        save
    }

    fn form(&mut self) -> Result<Save> {
        let address = self.address.trim();
        let address = address
            .strip_prefix('[')
            .and_then(|address| address.strip_suffix(']'))
            .unwrap_or(address);
        let unchanged = self.original.is_some()
            && self.key == self.original_key
            && self.secret.is_empty()
            && (!self.key || self.path.trim().is_empty());
        let id = match &self.original {
            Some(host) => host.id.clone(),
            None => new_id()?,
        };
        let host = Host {
            id,
            label: self.label.trim().to_owned(),
            address: address.to_owned(),
            port: self.port,
            user: self.user.trim().to_owned(),
            os: self.os,
            mcp_enabled: self.mcp_enabled,
            mcp_directory: self.mcp_directory.trim().to_owned(),
            secret_id: if unchanged {
                self.original
                    .as_ref()
                    .map(|host| host.secret_id.clone())
                    .unwrap_or_default()
            } else {
                new_id()?
            },
        };
        host.validate()?;
        let credential = if unchanged {
            None
        } else if self.key {
            ensure!(
                !self.path.trim().is_empty(),
                "Укажите файл приватного ключа"
            );
            Some(CredentialInput::Key {
                path: PathBuf::from(self.path.trim()),
                passphrase: SecretString::from(std::mem::take(&mut *self.secret)),
            })
        } else {
            ensure!(!self.secret.is_empty(), "Введите пароль SSH");
            Some(CredentialInput::Password(SecretString::from(
                std::mem::take(&mut *self.secret),
            )))
        };
        Ok(Save { host, credential })
    }
}
