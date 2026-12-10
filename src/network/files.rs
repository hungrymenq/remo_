use std::{
    future::Future,
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use russh_sftp::{
    client::{SftpSession, error::Error as SftpError},
    protocol::{OpenFlags, SftpString, StatusCode},
};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, SeekFrom},
    sync::mpsc,
    time::timeout,
};

use super::ssh_client::{Client, Event as SshEvent, Events, sftp};

pub struct Entry<T> {
    pub name: String,
    pub path: T,
    pub directory: bool,
    pub regular: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, PartialEq, Eq)]
pub enum Transfer {
    Upload { local: PathBuf, remote: SftpString },
    Download { remote: SftpString, local: PathBuf },
}

pub enum Command {
    Local(PathBuf),
    Remote(SftpString),
    Transfer { id: u64, transfer: Transfer },
}

pub enum Event {
    Local(PathBuf, Vec<Entry<PathBuf>>),
    Remote(SftpString, Vec<Entry<SftpString>>),
    Progress {
        id: u64,
        completed: u64,
        total: u64,
        speed: f64,
    },
    Done {
        id: u64,
        result: Result<(), String>,
    },
    LocalError(String),
    RemoteError(String),
}

pub(super) async fn run(
    client: &Client,
    commands: &mut mpsc::Receiver<Command>,
    events: &Events,
    host_id: &str,
    cache: &Path,
) {
    let send = |event| events.send(SshEvent::Files(event));
    run_transport(|| sftp(client), commands, &send, host_id, cache).await;
}

pub(super) async fn run_transport<F, Fut>(
    open: F,
    commands: &mut mpsc::Receiver<Command>,
    events: &(dyn Fn(Event) + Sync),
    host_id: &str,
    cache: &Path,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<SftpSession>>,
{
    let mut session = None;
    while let Some(command) = commands.recv().await {
        let needs_remote = !matches!(command, Command::Local(_));
        if session.is_none() && needs_remote {
            match open().await {
                Ok(connection) => session = Some(connection),
                Err(error) => {
                    match command {
                        Command::Transfer { id, .. } => events(Event::Done {
                            id,
                            result: Err(error.to_string()),
                        }),
                        _ => events(Event::RemoteError(error.to_string())),
                    }
                    continue;
                }
            }
        }
        let result = match command {
            Command::Local(path) => read_local(path).await,
            Command::Remote(path) => match session.as_ref() {
                Some(connection) => read_remote(connection, path).await,
                None => continue,
            },
            Command::Transfer { id, transfer } => {
                let Some(connection) = session.as_ref() else {
                    continue;
                };
                let progress = Progress {
                    id,
                    events,
                    last: Instant::now(),
                    offset: 0,
                };
                let result = match transfer {
                    Transfer::Upload { local, remote } => {
                        upload(connection, &local, remote, progress).await
                    }
                    Transfer::Download { remote, local } => {
                        download(connection, remote, &local, host_id, cache, progress).await
                    }
                };
                let failed = result.is_err();
                events(Event::Done {
                    id,
                    result: result.map_err(|error| error.to_string()),
                });
                if failed {
                    session = None;
                }
                continue;
            }
        };
        match result {
            Ok(event) => events(event),
            Err(error) => {
                let event = if needs_remote {
                    Event::RemoteError(error.to_string())
                } else {
                    Event::LocalError(error.to_string())
                };
                events(event);
                if needs_remote {
                    session = None;
                }
            }
        }
    }
    if let Some(session) = session {
        let _ = timeout(Duration::from_secs(2), session.close()).await;
    }
}

async fn read_local(path: PathBuf) -> Result<Event> {
    let path = fs::canonicalize(path)
        .await
        .context("Не удалось открыть локальный каталог")?;
    let mut iterator = fs::read_dir(&path)
        .await
        .context("Не удалось прочитать локальные файлы")?;
    let mut entries = Vec::new();
    while let Some(entry) = iterator
        .next_entry()
        .await
        .context("Не удалось прочитать локальные файлы")?
    {
        let file_type = entry
            .file_type()
            .await
            .context("Не удалось определить тип локального файла")?;
        let metadata = entry.metadata().await.ok();
        entries.push(Entry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path(),
            directory: file_type.is_dir(),
            regular: file_type.is_file(),
            size: metadata
                .as_ref()
                .filter(|_| file_type.is_file())
                .map(std::fs::Metadata::len),
            modified: metadata.and_then(|metadata| metadata.modified().ok()),
        });
    }
    sort(&mut entries);
    Ok(Event::Local(path, entries))
}

async fn read_remote(session: &SftpSession, path: SftpString) -> Result<Event> {
    let path = session
        .canonicalize(path)
        .await
        .context("Не удалось открыть удалённый каталог")?;
    let mut entries = Vec::new();
    for entry in session
        .read_dir(path.clone())
        .await
        .context("Не удалось прочитать удалённые файлы")?
    {
        let name = entry.file_name();
        if name.is_empty() || name.contains(&b'/') || name.contains(&0) {
            continue;
        }
        let metadata = entry.metadata();
        let file_type = metadata.file_type();
        entries.push(Entry {
            name: name.to_string_lossy().into_owned(),
            path: entry.path(),
            directory: file_type.is_dir(),
            regular: file_type.is_file(),
            size: metadata.size.filter(|_| file_type.is_file()),
            modified: metadata.modified().ok(),
        });
    }
    sort(&mut entries);
    Ok(Event::Remote(path, entries))
}

fn sort<T>(entries: &mut [Entry<T>]) {
    entries.sort_by(|left, right| {
        right
            .directory
            .cmp(&left.directory)
            .then_with(|| left.name.cmp(&right.name))
    });
}

pub fn local_destination(directory: &Path, remote: &SftpString) -> Result<PathBuf> {
    let name = remote
        .as_bytes()
        .rsplit(|byte| *byte == b'/')
        .next()
        .context("У удалённого файла отсутствует имя")?;
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(name)
    };
    #[cfg(windows)]
    let name = {
        let name = std::str::from_utf8(name).context("Имя файла не поддерживается Windows")?;
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        ensure!(
            !name.ends_with(['.', ' '])
                && !name.contains(['\\', ':', '"', '<', '>', '|', '?', '*'])
                && !name.chars().any(char::is_control),
            "Имя файла не поддерживается Windows"
        );
        ensure!(
            !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !["COM", "LPT"]
                    .iter()
                    .any(
                        |prefix| stem.strip_prefix(prefix).is_some_and(|number| matches!(
                            number,
                            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                        ))
                    ),
            "Имя файла зарезервировано Windows"
        );
        std::ffi::OsStr::new(name)
    };
    let name_path = Path::new(name);
    ensure!(
        matches!(name_path.components().next(), Some(Component::Normal(_)))
            && name_path.components().count() == 1,
        "Некорректное имя файла"
    );
    Ok(directory.join(name))
}

pub fn remote_destination(directory: &SftpString, local: &Path) -> Result<SftpString> {
    let name = local
        .file_name()
        .context("У локального файла отсутствует имя")?;
    #[cfg(unix)]
    let name = {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes()
    };
    #[cfg(windows)]
    let name = name
        .to_str()
        .context("Имя файла имеет неподдерживаемую кодировку")?
        .as_bytes();
    Ok(directory.join(name))
}

async fn upload(
    session: &SftpSession,
    local: &Path,
    remote: SftpString,
    progress: Progress<'_>,
) -> Result<()> {
    ensure_remote_absent(session, &remote).await?;
    let mut source = fs::File::open(local)
        .await
        .context("Не удалось открыть локальный файл")?;
    let before = source.metadata().await?;
    ensure!(before.is_file(), "Для передачи выберите обычный файл");
    let total = before.len();
    let key = transfer_key((&remote, local, total, before.modified().ok()));
    let directory_len = remote
        .as_bytes()
        .iter()
        .rposition(|byte| *byte == b'/')
        .map_or(0, |index| index + 1);
    let mut partial = SftpString::from(&remote.as_bytes()[..directory_len]);
    partial.push_str(format!(".remote-nexus-{key:016x}.part"));
    let flags = match session.symlink_metadata(partial.clone()).await {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_file(),
                "Временный путь на сервере занят другим объектом"
            );
            OpenFlags::READ | OpenFlags::WRITE
        }
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
            OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE
        }
        Err(error) => return Err(error).context("Не удалось проверить временный файл на сервере"),
    };
    let mut target = session
        .open_with_flags(partial.clone(), flags)
        .await
        .context("Не удалось открыть временный файл на сервере")?;
    let offset = target.metadata().await?.len();
    ensure!(
        offset <= total,
        "Временный удалённый файл длиннее исходного"
    );
    verify_prefix(&mut source, &mut target, offset).await?;
    target.seek(SeekFrom::Start(offset)).await?;
    copy_remaining(&mut source, &mut target, offset, total, progress).await?;
    let after = source.metadata().await?;
    ensure!(
        before.len() == after.len() && before.modified().ok() == after.modified().ok(),
        "Исходный файл изменился во время отправки"
    );
    target.sync_all().await?;
    target.shutdown().await?;
    ensure_remote_absent(session, &remote).await?;
    session
        .rename(partial, remote)
        .await
        .context("Не удалось опубликовать файл на сервере")
}

async fn download(
    session: &SftpSession,
    remote: SftpString,
    local: &Path,
    host: &str,
    cache: &Path,
    progress: Progress<'_>,
) -> Result<()> {
    ensure!(
        !fs::try_exists(local).await?,
        "Локальный файл с таким именем уже есть"
    );
    let mut source = session
        .open(remote.clone())
        .await
        .context("Не удалось открыть удалённый файл")?;
    let before = source.metadata().await?;
    ensure!(
        before.file_type().is_file(),
        "Для передачи выберите обычный файл"
    );
    let total = before.len();
    let partial = cache.join(format!(
        "sftp-{:016x}.part",
        transfer_key((host, &remote, local, total, before.modified().ok()))
    ));
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    match fs::symlink_metadata(&partial).await {
        Ok(metadata) => ensure!(
            metadata.is_file(),
            "Временный путь в кэше занят другим объектом"
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            options.create_new(true);
        }
        Err(error) => return Err(error).context("Не удалось проверить кэш передачи"),
    }
    #[cfg(unix)]
    options.mode(0o600);
    let mut target = options
        .open(&partial)
        .await
        .context("Не удалось открыть кэш передачи")?;
    let offset = target.metadata().await?.len();
    ensure!(
        offset <= total,
        "Временный локальный файл длиннее исходного"
    );
    verify_prefix(&mut source, &mut target, offset).await?;
    target.seek(SeekFrom::Start(offset)).await?;
    copy_remaining(&mut source, &mut target, offset, total, progress).await?;
    let after = source.metadata().await?;
    ensure!(
        before.len() == after.len() && before.modified().ok() == after.modified().ok(),
        "Исходный файл изменился во время загрузки"
    );
    target.sync_all().await?;
    drop(target);
    let folder = local
        .parent()
        .context("У файла назначения отсутствует каталог")?
        .to_owned();
    let destination = local.to_owned();
    let staged = partial.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let temporary = tempfile::NamedTempFile::new_in(folder)?;
        std::fs::copy(staged, temporary.path())?;
        temporary.as_file().sync_all()?;
        temporary.persist_noclobber(destination)?;
        Ok(())
    })
    .await?
    .context("Не удалось сохранить скачанный файл")?;
    if let Err(error) = fs::remove_file(partial).await {
        tracing::warn!(причина = %error, "Не удалось убрать завершённую передачу из кэша");
    }
    Ok(())
}

async fn ensure_remote_absent(session: &SftpSession, path: &SftpString) -> Result<()> {
    match session.symlink_metadata(path.clone()).await {
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(()),
        Err(error) => Err(error).context("Не удалось проверить удалённый путь"),
        Ok(_) => bail!("На сервере уже есть файл с таким именем"),
    }
}

fn transfer_key(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

struct Progress<'a> {
    id: u64,
    events: &'a (dyn Fn(Event) + Sync),
    last: Instant,
    offset: u64,
}

impl Progress<'_> {
    fn update(&mut self, completed: u64, total: u64, force: bool) {
        let interval = self.last.elapsed();
        if force || interval >= Duration::from_millis(200) {
            let speed =
                completed.saturating_sub(self.offset) as f64 / interval.as_secs_f64().max(0.001);
            (self.events)(Event::Progress {
                id: self.id,
                completed,
                total,
                speed,
            });
            self.offset = completed;
            self.last = Instant::now();
        }
    }
}

async fn verify_prefix<A: AsyncRead + Unpin, B: AsyncRead + Unpin>(
    source: &mut A,
    partial: &mut B,
    mut remaining: u64,
) -> Result<()> {
    let mut left = vec![0; 32 * 1024];
    let mut right = vec![0; left.len()];
    while remaining > 0 {
        let count = remaining.min(left.len() as u64) as usize;
        timeout(
            Duration::from_secs(15),
            source.read_exact(&mut left[..count]),
        )
        .await??;
        timeout(
            Duration::from_secs(15),
            partial.read_exact(&mut right[..count]),
        )
        .await??;
        ensure!(
            left[..count] == right[..count],
            "Частичный файл расходится с оригиналом. Удалите временную копию перед повтором"
        );
        remaining -= count as u64;
    }
    Ok(())
}

async fn copy_remaining<A: AsyncRead + Unpin, B: AsyncWrite + Unpin>(
    source: &mut A,
    target: &mut B,
    mut completed: u64,
    total: u64,
    mut progress: Progress<'_>,
) -> Result<()> {
    progress.offset = completed;
    progress.update(completed, total, true);
    let mut buffer = vec![0; 32 * 1024];
    while completed < total {
        let count = (total - completed).min(buffer.len() as u64) as usize;
        let read = timeout(Duration::from_secs(15), source.read(&mut buffer[..count])).await??;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Исходный файл закончился раньше ожидаемого",
            )
            .into());
        }
        timeout(Duration::from_secs(15), target.write_all(&buffer[..read])).await??;
        completed += read as u64;
        progress.update(completed, total, completed == total);
    }
    timeout(Duration::from_secs(15), target.flush()).await??;
    Ok(())
}
