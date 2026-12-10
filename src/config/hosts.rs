use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{Paths, write_atomic};

#[derive(Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
pub enum HostOs {
    #[default]
    Linux,
    Windows,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Host {
    pub id: String,
    pub label: String,
    pub address: String,
    pub port: u16,
    pub user: String,
    pub os: HostOs,
    pub secret_id: String,
    #[serde(default)]
    pub mcp_enabled: bool,
    #[serde(default)]
    pub mcp_directory: String,
}

impl Host {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.label.trim().is_empty() && self.label.len() <= 256,
            "Укажите имя хоста длиной до 256 байт"
        );
        ensure!(
            !self.address.is_empty()
                && self.address.len() <= 255
                && !self
                    .address
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '/'),
            "Укажите IP-адрес или имя компьютера"
        );
        ensure!(self.port > 0, "Укажите порт от 1 до 65535");
        ensure!(
            !self.user.trim().is_empty()
                && self.user.len() <= 256
                && !self.user.chars().any(char::is_control),
            "Укажите имя пользователя SSH"
        );
        if !self.mcp_directory.is_empty() {
            let directory = self.mcp_directory.trim_end_matches('/');
            let absolute = directory.starts_with('/')
                || (self.os == HostOs::Windows && directory.as_bytes().get(1..3) == Some(b":/"));
            ensure!(
                absolute
                    && directory
                        .rsplit('/')
                        .next()
                        .is_some_and(|name| !name.contains(':') && !name.is_empty())
                    && !directory.contains('\\')
                    && !directory.chars().any(char::is_control)
                    && !directory.split('/').any(|part| part == "." || part == ".."),
                "Укажите выделенный каталог MCP, например /srv/mcp или C:/MCP"
            );
        }
        Ok(())
    }

    pub fn endpoint(&self) -> String {
        format!("[{}]:{}", self.address.to_ascii_lowercase(), self.port)
    }
}

pub fn new_id() -> Result<String> {
    use std::fmt::Write;

    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("Не удалось создать идентификатор"))?;
    let mut id = String::with_capacity(32);
    for byte in bytes {
        write!(id, "{byte:02x}")?;
    }
    Ok(id)
}

pub fn load(paths: &Paths) -> Result<Vec<Host>> {
    let hosts: Vec<Host> = read_json(&paths.config.join("hosts.json"))
        .context("Не удалось прочитать список хостов")?;
    for (index, host) in hosts.iter().enumerate() {
        host.validate()?;
        ensure!(
            !host.id.is_empty()
                && !host.secret_id.is_empty()
                && !hosts[..index].iter().any(|earlier| earlier.id == host.id),
            "В списке хостов обнаружены некорректные идентификаторы"
        );
    }
    Ok(hosts)
}

pub fn save(paths: &Paths, hosts: &[Host]) -> Result<()> {
    let data = serde_json::to_vec_pretty(hosts)?;
    write_atomic(&paths.config.join("hosts.json"), &data, true)
        .context("Не удалось сохранить список хостов")
}

pub struct KnownHosts {
    path: PathBuf,
    entries: Mutex<BTreeMap<String, String>>,
}

impl KnownHosts {
    pub fn load(paths: &Paths) -> Result<Self> {
        let path = paths.config.join("known_hosts");
        let entries = read_json(&path).context("Не удалось прочитать доверенные ключи SSH")?;
        Ok(Self {
            path,
            entries: Mutex::new(entries),
        })
    }

    pub fn fingerprint(&self, endpoint: &str) -> Result<Option<String>> {
        let entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("Список доверенных ключей недоступен"))?;
        Ok(entries.get(endpoint).cloned())
    }

    pub fn trust(&self, endpoint: &str, fingerprint: &str) -> Result<()> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("Список доверенных ключей недоступен"))?;
        if let Some(known) = entries.get(endpoint) {
            ensure!(
                known == fingerprint,
                "Для адреса уже сохранён другой SSH-ключ"
            );
            return Ok(());
        }
        let mut updated = entries.clone();
        updated.insert(endpoint.to_owned(), fingerprint.to_owned());
        let data = serde_json::to_vec_pretty(&updated)?;
        write_atomic(&self.path, &data, true)
            .context("Не удалось сохранить доверенный ключ SSH")?;
        *entries = updated;
        Ok(())
    }
}

fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read(path) {
        Ok(data) => Ok(serde_json::from_slice(&data)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}
