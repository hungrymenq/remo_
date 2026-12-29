//! Инструменты для разрешённых владельцем сеансов Android.
use anyhow::{Context, Result, bail, ensure};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio::{fs, io::AsyncReadExt, time::timeout};

use super::{Server, files, transport};
use crate::{
    android::{
        bridge::{Action, Device, Registry, Reply},
        exchange,
    },
    config::{Settings, write_atomic},
};

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Operation {
    OpenTermux,
    OpenInstaller,
    Tap,
    Keyevent,
    Text,
    ForwardSsh,
    StopForward,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Input {
    /// Идентификатор разрешённого сеанса из list_android_devices.
    device_id: String,
    action: Operation,
    /// Для tap координаты в пикселях снимка телефона.
    x: Option<u16>,
    y: Option<u16>,
    /// Для keyevent допустимы 3, 4, 19–22, 67 и 187.
    keycode: Option<u8>,
    /// Одна строка до 4096 байт для вставки в активное поле.
    text: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct File {
    device_id: String,
    /// Имя файла в cache/mcp без пути.
    local_name: String,
    /// Имя файла в Download/remote-nexus без пути.
    remote_name: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Upload {
    device_id: String,
    /// Имя обычного файла в cache/mcp.
    local_name: String,
    /// Новое имя файла в Download/remote-nexus.
    remote_name: String,
    /// Только для одного публичного ключа Ed25519. Подготовить команду в открытом Termux без нажатия Enter.
    #[serde(default)]
    prepare_termux: bool,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Screenshot {
    device_id: String,
    /// Новое имя с расширением .png в cache/mcp.
    local_name: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Request {
    List {},
    Exec(Input),
    Push(Upload),
    Pull(File),
    Screenshot(Screenshot),
}

impl Request {
    fn name(&self) -> &'static str {
        match self {
            Self::List {} => "list_android_devices",
            Self::Exec(_) => "android_exec_adb",
            Self::Push(_) => "android_push_file",
            Self::Pull(_) => "android_pull_file",
            Self::Screenshot(_) => "android_screenshot",
        }
    }

    async fn run(self, registry: &Registry, cache: &Path) -> Result<Value> {
        let id = match &self {
            Self::List {} => return registry.list(),
            Self::Exec(input) => &input.device_id,
            Self::Push(file) => &file.device_id,
            Self::Pull(file) => &file.device_id,
            Self::Screenshot(args) => &args.device_id,
        };
        let device = registry.device(id)?;
        let _busy = device.reserve()?;
        match self {
            Self::List {} => registry.list(),
            Self::Exec(input) => {
                let action = match input.action {
                    Operation::OpenTermux => Action::OpenTermux,
                    Operation::OpenInstaller => Action::OpenInstaller,
                    Operation::Tap => {
                        Action::Tap(input.x.context("Укажите x")?, input.y.context("Укажите y")?)
                    }
                    Operation::Keyevent => Action::Key(input.keycode.context("Укажите keycode")?),
                    Operation::Text => {
                        device
                            .text(input.text.as_deref().context("Укажите текст")?)
                            .await?;
                        return Ok(json!({"status":"Текст передан телефону"}));
                    }
                    Operation::ForwardSsh => Action::Forward,
                    Operation::StopForward => Action::StopForward,
                };
                match device.call(action).await? {
                    Reply::Port(port) => {
                        Ok(json!({"host":"127.0.0.1", "port":port, "remote_port":8022}))
                    }
                    Reply::Done => Ok(json!({"status":"Выполнено"})),
                    _ => bail!("Неожиданный ответ телефона"),
                }
            }
            Self::Push(file) => {
                exchange::validate_name(&file.remote_name)?;
                let mut bytes = read_local(cache, &file.local_name).await?;
                let command = if file.prepare_termux {
                    let key = public_key(&bytes)?;
                    bytes = key.as_bytes().to_owned();
                    Some(install_command(&file.remote_name, &key))
                } else {
                    None
                };
                let count = bytes.len();
                device
                    .call(Action::Push(file.remote_name.clone(), bytes))
                    .await?;
                let status = if let Some(command) = command {
                    device
                        .call(Action::OpenTermux)
                        .await
                        .context("Ключ передан. Откройте Termux на телефоне")?;
                    device
                        .text(&command)
                        .await
                        .context("Ключ передан. Не удалось вставить команду в Termux")?;
                    "Ключ передан. Владелец должен проверить команду в Termux и нажать Enter"
                } else {
                    "Файл передан"
                };
                Ok(
                    json!({"path":format!("/sdcard/Download/remote-nexus/{}",file.remote_name),"bytes":count,"status":status}),
                )
            }
            Self::Pull(file) => {
                exchange::validate_name(&file.remote_name)?;
                save_result(
                    &device,
                    cache,
                    &file.local_name,
                    Action::Pull(file.remote_name),
                )
                .await
            }
            Self::Screenshot(args) => {
                ensure!(
                    args.local_name.to_ascii_lowercase().ends_with(".png"),
                    "Укажите имя с расширением .png"
                );
                save_result(&device, cache, &args.local_name, Action::Screenshot).await
            }
        }
    }
}

async fn read_local(cache: &Path, name: &str) -> Result<Vec<u8>> {
    let directory = files::exchange(cache).await?;
    let path = files::local_path(&directory, name)?;
    ensure!(
        fs::symlink_metadata(&path).await?.is_file() && fs::canonicalize(&path).await? == path,
        "Выберите обычный файл из cache/mcp"
    );
    let mut data = Vec::new();
    fs::File::open(path)
        .await?
        .take(exchange::LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .await?;
    ensure!(data.len() <= exchange::LIMIT, "Файл больше 4 МиБ");
    Ok(data)
}

async fn save_result(device: &Device, cache: &Path, name: &str, action: Action) -> Result<Value> {
    let directory = files::exchange(cache).await?;
    let path = files::local_path(&directory, name)?;
    ensure!(
        !fs::try_exists(&path).await?,
        "Файл уже существует. Выберите другое имя"
    );
    let Reply::Bytes(data) = device.call(action).await? else {
        bail!("Телефон не прислал данные")
    };
    let count = data.len();
    let device = device.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        device.check()?;
        write_atomic(&path, &data, false).context("Не удалось создать файл в cache/mcp")
    })
    .await??;
    Ok(json!({"path": format!("cache/mcp/{name}"), "bytes": count}))
}

fn public_key(bytes: &[u8]) -> Result<String> {
    let line = std::str::from_utf8(bytes)
        .context("Ожидается открытый ключ OpenSSH")?
        .trim();
    ensure!(
        line.len() <= 4096 && line.starts_with("ssh-ed25519 ") && !line.contains(['\r', '\n']),
        "Выберите один публичный ключ ssh-ed25519"
    );
    let parsed =
        russh::keys::PublicKey::from_openssh(line).context("Некорректный публичный ключ")?;
    let normalized = parsed
        .to_openssh()
        .context("Не удалось прочитать публичный ключ")?;
    Ok(normalized
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" "))
}

// Передаём в терминал только шаблон без перевода строки. Владелец проверяет и запускает его сам.
// Ключ читается один раз и сверяется до добавления. Существующие записи остаются на месте.
fn install_command(name: &str, key: &str) -> String {
    let hash = Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    format!(
        r#"k=$(cat '/sdcard/Download/remote-nexus/{name}') && [ "$(printf %s "$k" | sha256sum | cut -d' ' -f1)" = '{hash}' ] && (command -v sshd >/dev/null || pkg install openssh) && mkdir -p ~/.ssh && chmod 700 ~/.ssh && touch ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && (grep -Fqx -- "$k" ~/.ssh/authorized_keys || printf '\n%s\n' "$k" >> ~/.ssh/authorized_keys) && sshd"#
    )
}

#[tool_router(router = android_tools, vis = "pub(super)")]
impl Server {
    #[tool(
        description = "Показать разрешённые владельцем сеансы Android с именами, типами подключения и статусом."
    )]
    async fn list_android_devices(&self) -> CallToolResult {
        self.android_request(Request::List {}).await
    }
    #[tool(
        description = "Действие Android из списка. open_installer открывает страницу Termux. forward_ssh открывает локальный порт к SSH телефона на 8022. Системные разрешения подтверждает владелец."
    )]
    async fn android_exec_adb(&self, Parameters(args): Parameters<Input>) -> CallToolResult {
        self.android_request(Request::Exec(args)).await
    }
    #[tool(
        description = "Передать файл до 4 МиБ из cache/mcp в Download/remote-nexus. Для prepare_termux владелец заранее открывает пустую строку Termux и разрешает доступ к общей папке. Выполнение команды подтверждает владелец."
    )]
    async fn android_push_file(&self, Parameters(args): Parameters<Upload>) -> CallToolResult {
        self.android_request(Request::Push(args)).await
    }
    #[tool(description = "Забрать файл до 4 МиБ из Download/remote-nexus в новый файл cache/mcp.")]
    async fn android_pull_file(&self, Parameters(args): Parameters<File>) -> CallToolResult {
        self.android_request(Request::Pull(args)).await
    }
    #[tool(description = "Получить текущий снимок телефона и сохранить в новый PNG в cache/mcp.")]
    async fn android_screenshot(&self, Parameters(args): Parameters<Screenshot>) -> CallToolResult {
        self.android_request(Request::Screenshot(args)).await
    }
}

impl Server {
    async fn android_request(&self, request: Request) -> CallToolResult {
        let name = request.name();
        let access = &self.access;
        let result = timeout(Duration::from_secs(60), async {
            let _slot = access
                .limit
                .try_acquire()
                .context("Слишком много запросов MCP")?;
            let paths = access.paths.clone();
            let enabled = tokio::task::spawn_blocking(move || Settings::load(&paths))
                .await??
                .mcp_enabled;
            ensure!(enabled, "MCP выключен в настройках");
            if let Some(registry) = &access.android {
                request.run(registry, &access.paths.cache).await
            } else {
                transport::android_proxy(access, name, serde_json::to_value(request)?).await
            }
        })
        .await
        .context("Истекло время обращения к телефону")
        .and_then(|r| r);
        tracing::info!(инструмент = name, успех = result.is_ok(), "Вызов MCP");
        match result {
            Ok(value) => CallToolResult::structured(value),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error.to_string())]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_typed_actions_and_single_public_keys() -> Result<()> {
        assert!(
            serde_json::from_value::<Input>(json!({"device_id":"x","action":"shell"})).is_err()
        );
        let args = json!({"device_id":"x","local_name":"test.pub","remote_name":"key1.pub","prepare_termux":true});
        let upload: Upload = serde_json::from_value(args.clone())?;
        assert_eq!(serde_json::to_value(Request::Push(upload))?, args);
        // Сигнатура закрытого ключа OpenSSH и заголовок PEM не являются открытым ключом SSH.
        assert!(public_key(b"openssh-key-v1\0").is_err());
        assert!(public_key(b"-----BEGIN PUBLIC KEY-----").is_err());
        assert!(public_key(b"ssh-ed25519 AAAA\nssh-ed25519 AAAA").is_err());
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mut data = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        data.extend_from_slice(&[1; 32]);
        let sample = format!("ssh-ed25519 {}", STANDARD.encode(data));
        assert_eq!(
            public_key(format!("{sample} пользователь@компьютер\r\n").as_bytes())?,
            sample
        );
        let command = install_command("test.pub", "test");
        assert!(!command.contains(['\r', '\n']));
        assert!(!command.contains(" > ~/.ssh/authorized_keys"));
        Ok(())
    }

    #[tokio::test]
    async fn local_files_are_limited_to_mcp() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = temp.path();
        let directory = files::exchange(cache).await?;
        fs::write(directory.join("пример.txt"), "текст").await?;
        assert_eq!(read_local(cache, "пример.txt").await?, "текст".as_bytes());
        for path in ["../x", "dir/file", "C:/x", "file:stream", "."] {
            assert!(read_local(cache, path).await.is_err());
        }
        Ok(())
    }
}
