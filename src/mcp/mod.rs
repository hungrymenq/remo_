#[cfg(all(windows, feature = "android"))]
mod android;
mod files;
mod transport;

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use rmcp::{
    ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::{
    config::{
        Paths, Settings,
        hosts::{self, Host, HostOs, KnownHosts},
    },
    network::{
        monitor,
        ssh_client::{self, Status},
    },
};

pub use crate::config::vault::SharedVault as Vault;
pub use transport::{copy_config, serve_http, serve_stdio, token};
pub type Statuses = Arc<RwLock<BTreeMap<String, Status>>>;

#[derive(Clone)]
pub struct Access {
    #[cfg(all(windows, feature = "android"))]
    android: Option<crate::android::bridge::Registry>,
    paths: Paths,
    vault: Vault,
    statuses: Statuses,
    limit: Arc<Semaphore>,
}

impl Access {
    pub fn new(paths: Paths, vault: Vault, statuses: Statuses) -> Self {
        Self {
            #[cfg(all(windows, feature = "android"))]
            android: None,
            paths,
            vault,
            statuses,
            limit: Arc::new(Semaphore::new(4)),
        }
    }

    #[cfg(all(windows, feature = "android"))]
    pub fn with_android(mut self, registry: crate::android::bridge::Registry) -> Self {
        self.android = Some(registry);
        self
    }

    async fn hosts(&self) -> Result<Vec<Host>> {
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || {
            ensure!(
                Settings::load(&paths)?.mcp_enabled,
                "MCP выключен в настройках"
            );
            hosts::load(&paths)
        })
        .await?
    }

    async fn host(&self, id: &str) -> Result<Host> {
        self.hosts()
            .await?
            .into_iter()
            .find(|host| host.id == id)
            .context("Хост не найден")
    }

    async fn perform(&self, request: Request<'_>) -> Result<Value> {
        let _slot = self
            .limit
            .try_acquire()
            .context("Много запросов MCP. Повторите позже")?;
        let operation = request.operation;
        if matches!(operation, Operation::Hosts) {
            let hosts = self.hosts().await?.into_iter()
                .filter(|host| request.id.is_none_or(|id| id == host.id))
                .map(|host| json!({ "host_id": host.id, "label": host.label, "os": host.os, "mcp_enabled": host.mcp_enabled }))
                .collect::<Vec<_>>();
            return Ok(json!({ "hosts": hosts }));
        }
        let host = self.host(request.id.context("Укажите host_id")?).await?;
        if matches!(operation, Operation::Status) {
            let statuses = self
                .statuses
                .read()
                .map_err(|_| anyhow::anyhow!("Статусы MCP недоступны"))?;
            let current = statuses.get(&host.id).copied();
            let latency_ms = match current {
                Some(Status::Online(ms)) => Some(ms),
                _ => None,
            };
            return Ok(json!({ "host_id": host.id, "mcp_enabled": host.mcp_enabled,
                "status": current.map_or("Нет данных о сессии", Status::label), "latency_ms": latency_ms }));
        }
        ensure!(
            host.mcp_enabled,
            "Управление через MCP выключено для этого хоста"
        );
        let command = match operation {
            Operation::Diagnostic(args) => Some(diagnostic(args, host.os)?),
            Operation::Processes => Some(match host.os {
                HostOs::Linux => {
                    "LC_ALL=C ps -eo pid,ppid,pcpu,pmem,comm --sort=-pcpu | head -n 101"
                }
                HostOs::Windows => {
                    "powershell.exe -NoProfile -NonInteractive -Command \"Get-Process | Select-Object -First 100 Id,ProcessName,CPU,WorkingSet64 | ConvertTo-Json -Compress\""
                }
            }),
            _ => None,
        };
        let file_operation = !matches!(
            operation,
            Operation::Stats | Operation::Diagnostic(_) | Operation::Processes
        );
        if file_operation {
            ensure!(
                !host.mcp_directory.is_empty(),
                "Укажите выделенный каталог MCP в настройках хоста"
            );
        }
        let paths = self.paths.clone();
        let vault = self.vault.clone();
        let secret_id = host.secret_id.clone();
        let (known, credentials) = tokio::task::spawn_blocking(move || {
            let vault = vault
                .lock()
                .map_err(|_| anyhow::anyhow!("Хранилище недоступно"))?;
            let credentials = vault
                .get(&secret_id)
                .context("Для хоста нет сохранённых данных входа")?;
            Ok::<_, anyhow::Error>((Arc::new(KnownHosts::load(&paths)?), credentials))
        })
        .await??;
        let client = tokio::time::timeout(
            Duration::from_secs(35),
            ssh_client::connect_trusted(&host, &credentials, known),
        )
        .await
        .context("Истекло время подключения MCP")??;
        if let Some(command) = command {
            let timeout = match operation {
                Operation::Diagnostic(args) => args.timeout.unwrap_or(10),
                _ => 10,
            };
            let data = tokio::time::timeout(
                Duration::from_secs(timeout.clamp(1, 15)),
                ssh_client::collect(&client, command),
            )
            .await
            .context("Истекло время диагностики SSH")??;
            return Ok(json!({ "output": String::from_utf8_lossy(&data) }));
        }
        if matches!(operation, Operation::Stats) {
            return Ok(serde_json::to_value(
                monitor::measure(&client, host.os).await?,
            )?);
        }
        let share =
            files::Share::new(ssh_client::sftp(&client).await?, &host.mcp_directory).await?;
        match operation {
            Operation::List(path) => share.list(path).await,
            Operation::Read(args) => {
                let limit = args
                    .max_bytes
                    .unwrap_or(files::TEXT_LIMIT)
                    .clamp(1, files::TEXT_LIMIT);
                let mut bytes = share.read(&args.path, limit + 1, true).await?;
                let truncated = bytes.len() > limit;
                bytes.truncate(limit);
                let text = match std::str::from_utf8(&bytes) {
                    Ok(text) => text,
                    Err(error) if truncated && error.error_len().is_none() => {
                        std::str::from_utf8(&bytes[..error.valid_up_to()])?
                    }
                    Err(_) => bail!("Файл содержит двоичные данные. Используйте sftp_download"),
                };
                Ok(json!({ "content": text, "bytes": text.len(), "truncated": truncated }))
            }
            Operation::Write(args) => {
                ensure!(
                    args.content.len() <= files::TEXT_LIMIT,
                    "Текст превышает 64 КиБ"
                );
                share.write(&args.path, args.content.as_bytes()).await
            }
            Operation::Upload(args) => {
                share
                    .upload(&self.paths.cache, &args.local_path, &args.remote_path)
                    .await
            }
            Operation::Download(args) => {
                share
                    .download(&self.paths.cache, &args.remote_path, &args.local_path)
                    .await
            }
            _ => bail!("Неизвестная операция MCP"),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct HostFilter {
    /// Идентификатор хоста. Без него возвращаются все хосты.
    host_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct HostArgs {
    /// Идентификатор из list_hosts.
    host_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct Diagnostic {
    host_id: String,
    /// Диагностика из списка: uptime, hostname, os.
    command: String,
    /// Рабочая папка. Для встроенной диагностики опускается.
    cwd: Option<String>,
    /// Таймаут от 1 до 15 секунд.
    timeout: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
struct RemotePath {
    host_id: String,
    /// Относительный путь в каталоге MCP. Точка означает сам каталог.
    path: String,
}

#[derive(Deserialize, JsonSchema)]
struct ReadFile {
    host_id: String,
    path: String,
    max_bytes: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct WriteFile {
    host_id: String,
    path: String,
    content: String,
}

#[derive(Deserialize, JsonSchema)]
struct Transfer {
    host_id: String,
    /// Имя файла в cache/mcp.
    local_path: String,
    /// Относительный путь в выделенном каталоге хоста.
    remote_path: String,
}

#[derive(Clone, Copy)]
enum Operation<'a> {
    Hosts,
    Status,
    Diagnostic(&'a Diagnostic),
    Processes,
    Stats,
    List(&'a str),
    Read(&'a ReadFile),
    Write(&'a WriteFile),
    Upload(&'a Transfer),
    Download(&'a Transfer),
}

struct Request<'a> {
    id: Option<&'a str>,
    operation: Operation<'a>,
}

fn diagnostic(args: &Diagnostic, os: HostOs) -> Result<&'static str> {
    ensure!(
        args.cwd.as_deref().is_none_or(|path| path == "."),
        "Для встроенной диагностики опустите cwd"
    );
    match (os, args.command.as_str()) {
        (_, "hostname") => Ok("hostname"),
        (HostOs::Linux, "uptime") => Ok("uptime"),
        (HostOs::Linux, "os") => Ok("uname -sr"),
        (HostOs::Windows, "uptime") => Ok(
            "powershell.exe -NoProfile -NonInteractive -Command \"(Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToString('o')\"",
        ),
        (HostOs::Windows, "os") => Ok(
            "powershell.exe -NoProfile -NonInteractive -Command \"[Environment]::OSVersion.VersionString\"",
        ),
        _ => bail!("Выберите команду диагностики: hostname, uptime или os"),
    }
}

#[derive(Clone)]
struct Server {
    access: Access,
}

#[tool_router(router = ssh_tools)]
impl Server {
    #[tool(description = "Показать сохранённые хосты или найти хост по идентификатору.")]
    async fn list_hosts(&self, Parameters(args): Parameters<HostFilter>) -> CallToolResult {
        self.run("list_hosts", args.host_id.as_deref(), Operation::Hosts)
            .await
    }

    #[tool(description = "Показать состояние сессии и разрешение MCP для хоста.")]
    async fn get_host_status(&self, Parameters(args): Parameters<HostArgs>) -> CallToolResult {
        self.run("get_host_status", Some(&args.host_id), Operation::Status)
            .await
    }

    #[tool(description = "Выполнить встроенную диагностику SSH: hostname, uptime или os.")]
    async fn ssh_exec(&self, Parameters(args): Parameters<Diagnostic>) -> CallToolResult {
        self.run(
            "ssh_exec",
            Some(&args.host_id),
            Operation::Diagnostic(&args),
        )
        .await
    }

    #[tool(description = "Показать содержимое папки в выделенном каталоге MCP.")]
    async fn sftp_list(&self, Parameters(args): Parameters<RemotePath>) -> CallToolResult {
        self.run(
            "sftp_list",
            Some(&args.host_id),
            Operation::List(&args.path),
        )
        .await
    }

    #[tool(description = "Отправить файл из cache/mcp в выделенный каталог хоста.")]
    async fn sftp_upload(&self, Parameters(args): Parameters<Transfer>) -> CallToolResult {
        self.run("sftp_upload", Some(&args.host_id), Operation::Upload(&args))
            .await
    }

    #[tool(description = "Скачать файл из выделенного каталога хоста в cache/mcp.")]
    async fn sftp_download(&self, Parameters(args): Parameters<Transfer>) -> CallToolResult {
        self.run(
            "sftp_download",
            Some(&args.host_id),
            Operation::Download(&args),
        )
        .await
    }

    #[tool(description = "Прочитать текст UTF-8 из выделенного каталога хоста, до 64 КиБ.")]
    async fn read_file(&self, Parameters(args): Parameters<ReadFile>) -> CallToolResult {
        self.run("read_file", Some(&args.host_id), Operation::Read(&args))
            .await
    }

    #[tool(description = "Создать новый текстовый файл в выделенном каталоге хоста.")]
    async fn write_file(&self, Parameters(args): Parameters<WriteFile>) -> CallToolResult {
        self.run("write_file", Some(&args.host_id), Operation::Write(&args))
            .await
    }

    #[tool(description = "Показать идентификаторы и имена процессов хоста.")]
    async fn list_processes(&self, Parameters(args): Parameters<HostArgs>) -> CallToolResult {
        self.run("list_processes", Some(&args.host_id), Operation::Processes)
            .await
    }

    #[tool(description = "Измерить загрузку процессора, памяти, диска и сети хоста.")]
    async fn get_system_stats(&self, Parameters(args): Parameters<HostArgs>) -> CallToolResult {
        self.run("get_system_stats", Some(&args.host_id), Operation::Stats)
            .await
    }
}

impl Server {
    fn tool_router() -> rmcp::handler::server::router::tool::ToolRouter<Self> {
        let tools = Self::ssh_tools();
        #[cfg(all(windows, feature = "android"))]
        let tools = tools + Self::android_tools();
        tools
    }

    async fn run(
        &self,
        name: &'static str,
        id: Option<&str>,
        operation: Operation<'_>,
    ) -> CallToolResult {
        let result = tokio::time::timeout(
            Duration::from_secs(65),
            self.access.perform(Request { id, operation }),
        )
        .await;
        let result = result
            .context("Истекло время операции MCP")
            .and_then(|result| result);
        tracing::info!(инструмент = name, успех = result.is_ok(), "Вызов MCP");
        match result {
            Ok(value) => CallToolResult::structured(value),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error.to_string())]),
        }
    }
}

#[tool_handler]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "Хосты добавляет владелец remote-nexus. Используйте list_hosts для идентификаторов.",
        )
    }
}
