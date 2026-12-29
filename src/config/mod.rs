use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub mod autostart;
pub mod devices;
pub mod hosts;
pub mod vault;

#[derive(Clone)]
pub struct Paths {
    pub executable: PathBuf,
    pub config: PathBuf,
    pub logs: PathBuf,
    pub cache: PathBuf,
}

impl Paths {
    pub fn prepare() -> Result<Self> {
        let executable = std::env::current_exe().context("Не удалось найти файл приложения")?;
        let root = executable
            .parent()
            .context("У файла приложения нет каталога")?;
        for name in ["config", "logs", "cache"] {
            fs::create_dir_all(root.join(name)).with_context(|| {
                format!("Не удалось создать каталог {name} рядом с приложением")
            })?;
        }
        Ok(Self {
            config: root.join("config"),
            logs: root.join("logs"),
            cache: root.join("cache"),
            executable,
        })
    }

    pub fn lock(&self) -> Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.config.join("app.lock"))
            .context("Не удалось открыть файл блокировки приложения")?;
        file.try_lock()
            .context("Эта копия приложения уже запущена")?;
        Ok(file)
    }

    pub fn vault(&self) -> PathBuf {
        self.config.join("vault.enc")
    }
}

#[cfg(all(windows, feature = "remote-screen"))]
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub enum DesktopQuality {
    Sharp,
    #[default]
    Balanced,
    Economy,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Settings {
    pub light_theme: bool,
    pub mcp_enabled: bool,
    pub mcp_port: u16,
    #[cfg(feature = "agent")]
    pub device_mode: devices::StartMode,
    #[cfg(feature = "agent")]
    pub device_port: u16,
    #[cfg(feature = "agent")]
    pub device_receive: bool,
    #[cfg(feature = "agent")]
    pub device_reconnect: bool,
    #[cfg(all(windows, feature = "remote-screen"))]
    pub desktop_quality: DesktopQuality,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            light_theme: false,
            mcp_enabled: false,
            mcp_port: 8765,
            #[cfg(feature = "agent")]
            device_mode: devices::StartMode::default(),
            #[cfg(feature = "agent")]
            device_port: 8766,
            #[cfg(feature = "agent")]
            device_receive: false,
            #[cfg(feature = "agent")]
            device_reconnect: false,
            #[cfg(all(windows, feature = "remote-screen"))]
            desktop_quality: DesktopQuality::default(),
        }
    }
}

impl Settings {
    pub fn load(paths: &Paths) -> Result<Self> {
        match fs::read(paths.config.join("settings.json")) {
            Ok(data) => serde_json::from_slice(&data).context("Повреждены настройки приложения"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("Не удалось прочитать настройки"),
        }
    }

    pub fn save(self, paths: &Paths) -> Result<()> {
        let data = serde_json::to_vec_pretty(&self).context("Не удалось подготовить настройки")?;
        write_atomic(&paths.config.join("settings.json"), &data, true)
            .context("Не удалось сохранить настройки")
    }
}

pub(super) fn write_atomic(path: &Path, data: &[u8], replace: bool) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "У файла нет каталога"))?;
    let mut temporary = NamedTempFile::new_in(directory)?;
    temporary.write_all(data)?;
    temporary.as_file().sync_all()?;
    if replace {
        temporary.persist(path)?;
    } else {
        temporary.persist_noclobber(path)?;
    }
    Ok(())
}

#[cfg(all(test, windows, feature = "remote-screen"))]
mod tests {
    use super::*;

    #[test]
    fn old_settings_keep_connection_options_and_default_to_balanced() -> Result<()> {
        let settings: Settings = serde_json::from_str(
            r#"{"device_port":9012,"device_receive":true,"device_mode":"Receive"}"#,
        )?;
        assert_eq!(settings.device_port, 9012);
        assert!(settings.device_receive);
        assert!(settings.device_mode == devices::StartMode::Receive);
        assert_eq!(settings.desktop_quality, DesktopQuality::Balanced);
        Ok(())
    }

    #[test]
    fn desktop_quality_survives_settings_save_and_reload() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let paths = Paths {
            executable: root.join("remote-nexus.exe"),
            config: root.to_owned(),
            logs: root.to_owned(),
            cache: root.to_owned(),
        };
        for desktop_quality in [
            DesktopQuality::Sharp,
            DesktopQuality::Balanced,
            DesktopQuality::Economy,
        ] {
            Settings {
                desktop_quality,
                ..Settings::default()
            }
            .save(&paths)?;
            assert_eq!(Settings::load(&paths)?.desktop_quality, desktop_quality);
        }
        Ok(())
    }
}
