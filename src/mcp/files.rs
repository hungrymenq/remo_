use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use russh_sftp::{
    client::SftpSession,
    protocol::{OpenFlags, SftpString},
};
use serde_json::{Value, json};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
};

use crate::{config::hosts::new_id, network::files::local_destination};

const TRANSFER_LIMIT: usize = 16 * 1024 * 1024;
pub const TEXT_LIMIT: usize = 64 * 1024;

pub struct Share {
    session: SftpSession,
    root: SftpString,
}

impl Share {
    pub async fn new(session: SftpSession, configured: &str) -> Result<Self> {
        ensure!(
            !configured.is_empty(),
            "Укажите выделенный каталог MCP в настройках хоста"
        );
        let root = session
            .canonicalize(configured)
            .await
            .context("Не удалось открыть каталог MCP")?;
        let directory = root.to_str()?.trim_end_matches('/');
        ensure!(
            !directory.is_empty() && !directory.ends_with(':'),
            "Выберите выделенный каталог MCP"
        );
        Ok(Self { session, root })
    }

    async fn existing(&self, path: &str) -> Result<SftpString> {
        let mut resolved = self.root.clone();
        for part in components(path)? {
            resolved = resolved.join(part.as_bytes());
            let metadata = self
                .session
                .symlink_metadata(resolved.clone())
                .await
                .context("Объект в каталоге MCP недоступен")?;
            ensure!(
                !metadata.file_type().is_symlink(),
                "Символические ссылки в каталоге MCP недоступны"
            );
        }
        let canonical = self.session.canonicalize(resolved).await?;
        let root = self.root.to_str()?.trim_end_matches('/');
        let canonical_str = canonical.to_str()?;
        ensure!(
            canonical_str == root
                || canonical_str
                    .strip_prefix(root)
                    .is_some_and(|tail| tail.starts_with('/')),
            "Путь выходит за границы каталога MCP"
        );
        Ok(canonical)
    }

    pub async fn list(&self, path: &str) -> Result<Value> {
        let directory = self.existing(path).await?;
        let mut entries = Vec::new();
        let mut truncated = false;
        for entry in self.session.read_dir(directory).await? {
            let kind = entry.file_type();
            if !kind.is_file() && !kind.is_dir() {
                continue;
            }
            if entries.len() == 512 {
                truncated = true;
                break;
            }
            entries.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "directory": kind.is_dir(),
                "size": entry.metadata().size.filter(|_| kind.is_file()),
                "modified_unix": entry.metadata().mtime,
            }));
        }
        Ok(json!({ "entries": entries, "truncated": truncated }))
    }

    pub async fn read(&self, path: &str, limit: usize, allow_truncation: bool) -> Result<Vec<u8>> {
        let source = self.existing(path).await?;
        ensure!(
            self.session
                .symlink_metadata(source.clone())
                .await?
                .file_type()
                .is_file(),
            "Доступны только обычные файлы"
        );
        let mut bytes = Vec::new();
        let extra = usize::from(!allow_truncation);
        self.session
            .open(source)
            .await?
            .take((limit + extra) as u64)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() <= limit,
            "Файл превышает допустимый размер передачи через MCP"
        );
        Ok(bytes)
    }

    pub async fn write(&self, path: &str, data: &[u8]) -> Result<Value> {
        let (parent, name) = path.rsplit_once('/').unwrap_or((".", path));
        ensure!(
            components(name)?.count() == 1,
            "Укажите имя файла в каталоге MCP"
        );
        let directory = self.existing(parent).await?;
        let target = directory.join(name.as_bytes());
        let temporary = directory.join(format!(".remote-nexus-{}.part", new_id()?).as_bytes());
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
        let mut file = self
            .session
            .open_with_flags(temporary.clone(), flags)
            .await?;
        let result = async {
            file.write_all(data).await?;
            file.shutdown().await?;
            // SFTP v3 rename не заменяет существующий путь назначения.
            self.session.rename(temporary.clone(), target).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if result.is_err() {
            let _ = self.session.remove_file(temporary).await;
        }
        result.context("Не удалось сохранить новый удалённый файл")?;
        Ok(json!({ "bytes": data.len() }))
    }

    pub async fn upload(&self, cache: &Path, local: &str, remote: &str) -> Result<Value> {
        let directory = exchange(cache).await?;
        let local = local_path(&directory, local)?;
        let metadata = fs::symlink_metadata(&local)
            .await
            .context("Файл отсутствует в cache/mcp")?;
        ensure!(
            metadata.is_file(),
            "Доступны только обычные файлы из cache/mcp"
        );
        let mut bytes = Vec::new();
        fs::File::open(local)
            .await?
            .take(TRANSFER_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() <= TRANSFER_LIMIT,
            "Файл превышает допустимые 16 МиБ"
        );
        self.write(remote, &bytes).await
    }

    pub async fn download(&self, cache: &Path, remote: &str, local: &str) -> Result<Value> {
        let directory = exchange(cache).await?;
        let path = local_path(&directory, local)?;
        let bytes = self.read(remote, TRANSFER_LIMIT, false).await?;
        let count = bytes.len();
        tokio::task::spawn_blocking(move || crate::config::write_atomic(&path, &bytes, false))
            .await?
            .context("Не удалось создать новый файл в cache/mcp")?;
        Ok(json!({ "path": format!("cache/mcp/{local}"), "bytes": count }))
    }
}

pub(super) async fn exchange(cache: &Path) -> Result<PathBuf> {
    let directory = cache.join("mcp");
    fs::create_dir_all(&directory).await?;
    let canonical_cache = fs::canonicalize(cache).await?;
    let canonical = fs::canonicalize(directory).await?;
    ensure!(
        canonical == canonical_cache.join("mcp"),
        "Некорректный каталог обмена MCP"
    );
    Ok(canonical)
}

pub(super) fn local_path(directory: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        components(name)?.count() == 1,
        "Укажите имя файла в cache/mcp"
    );
    local_destination(directory, &SftpString::from(name))
}

fn components(path: &str) -> Result<impl Iterator<Item = &str>> {
    ensure!(
        path == "."
            || (path.len() <= 2048
                && path.split('/').all(|part| {
                    !part.is_empty()
                        && part != "."
                        && part != ".."
                        && part.len() <= 255
                        && !part.contains(['\\', ':'])
                        && !part.chars().any(char::is_control)
                        && !part.ends_with(['.', ' '])
                })),
        "Укажите относительный путь внутри каталога MCP"
    );
    Ok(path.split('/').filter(|part| *part != "."))
}
