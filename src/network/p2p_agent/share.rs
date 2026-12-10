use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use russh_sftp::{
    protocol::{
        Attrs, Data, File as Entry, FileAttributes, Handle, Name, OpenFlags, SftpHandle,
        SftpString, Status, StatusCode,
    },
    server::{Handler, StatusReply},
};
use tokio::{
    fs::{self, File, OpenOptions, ReadDir},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom},
    sync::OwnedSemaphorePermit,
};

use crate::network::files::local_destination;

type Result<T> = std::result::Result<T, StatusReply>;
const CHUNK: usize = 128 * 1024;

enum Open {
    File {
        file: File,
        writable: bool,
        path: PathBuf,
    },
    Directory(Box<ReadDir>),
}

pub struct Share {
    root: Arc<PathBuf>,
    entries: HashMap<SftpHandle, Open>,
    sequence: u64,
    _stream: OwnedSemaphorePermit,
}

impl Share {
    pub fn new(root: Arc<PathBuf>, stream: OwnedSemaphorePermit) -> Self {
        Self {
            root,
            entries: HashMap::new(),
            sequence: 0,
            _stream: stream,
        }
    }

    fn insert(&mut self, id: u32, entry: Open) -> Result<Handle> {
        if self.entries.len() >= 32 {
            return Err(status(StatusCode::Failure, "Слишком много открытых файлов"));
        }
        let handle = SftpHandle::from(self.sequence.to_string());
        self.sequence += 1;
        self.entries.insert(handle.clone(), entry);
        Ok(Handle { id, handle })
    }

    fn file(&mut self, handle: &SftpHandle) -> Result<(&mut File, bool)> {
        match self.entries.get_mut(handle) {
            Some(Open::File { file, writable, .. }) => Ok((file, *writable)),
            _ => Err(status(StatusCode::Failure, "Файл закрыт")),
        }
    }

    async fn resolve(&self, remote: &SftpString, missing: bool) -> Result<(PathBuf, String)> {
        let text = remote.to_str().map_err(|_| denied())?;
        if text.len() > 2048 {
            return Err(denied());
        }
        let relative = if text == "." {
            ""
        } else {
            text.strip_prefix('/').unwrap_or(text)
        };
        let mut path = self.root.as_ref().clone();
        let relative = relative.trim_end_matches('/');
        let mut parts = relative.split('/').peekable();
        while let Some(name) = parts.next() {
            if name.is_empty() {
                continue;
            }
            if name.contains(['\\', ':']) || name.chars().any(char::is_control) {
                return Err(denied());
            }
            path = local_destination(&path, &SftpString::from(name)).map_err(|_| denied())?;
            match fs::symlink_metadata(&path).await {
                Ok(metadata) if metadata.is_file() || metadata.is_dir() => {
                    let canon = fs::canonicalize(&path).await.map_err(from_io)?;
                    if !canon.starts_with(self.root.as_ref()) {
                        return Err(denied());
                    }
                    path = canon;
                }
                Err(error)
                    if missing
                        && parts.peek().is_none()
                        && error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => return Err(denied()),
                Err(error) => return Err(from_io(error)),
            }
        }
        Ok((path, format!("/{relative}")))
    }
}

impl Handler for Share {
    type Error = StatusReply;

    fn unimplemented(&self) -> StatusReply {
        status(
            StatusCode::OpUnsupported,
            "Операция недоступна в общей папке",
        )
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name> {
        let (_, path) = self.resolve(&path, false).await?;
        Ok(Name {
            id,
            files: vec![Entry::dummy(path)],
        })
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle> {
        let (path, _) = self.resolve(&path, false).await?;
        let directory = fs::read_dir(path).await.map_err(from_io)?;
        self.insert(id, Open::Directory(Box::new(directory)))
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name> {
        let Some(Open::Directory(directory)) = self.entries.get_mut(&handle) else {
            return Err(status(StatusCode::Failure, "Папка закрыта"));
        };
        let mut files = Vec::new();
        while files.len() < 64 {
            let Some(entry) = directory.next_entry().await.map_err(from_io)? else {
                break;
            };
            if partial(&entry.path()) {
                continue;
            }
            let kind = entry.file_type().await.map_err(from_io)?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if kind.is_file() || kind.is_dir() {
                let metadata = entry.metadata().await.map_err(from_io)?;
                files.push(Entry {
                    filename: SftpString::from(name),
                    longname: String::new(),
                    attrs: FileAttributes::from(&metadata),
                });
            }
        }
        if files.is_empty() {
            Err(status(StatusCode::Eof, "Конец списка"))
        } else {
            Ok(Name { id, files })
        }
    }

    async fn open(
        &mut self,
        id: u32,
        path: SftpString,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle> {
        let writable = flags.contains(OpenFlags::WRITE);
        let create = flags.contains(OpenFlags::CREATE | OpenFlags::EXCLUDE);
        let allowed = OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
        let (path, _) = self.resolve(&path, create).await?;
        if !(allowed.contains(flags) && (flags.contains(OpenFlags::READ) || writable))
            || (flags.intersects(OpenFlags::CREATE | OpenFlags::EXCLUDE) && !(create && writable))
            || (writable && !partial(&path))
        {
            return Err(denied());
        }
        let file = OpenOptions::new()
            .read(flags.contains(OpenFlags::READ))
            .write(writable)
            .create_new(create)
            .open(&path)
            .await
            .map_err(from_io)?;
        if !file.metadata().await.map_err(from_io)?.is_file() {
            return Err(denied());
        }
        self.insert(
            id,
            Open::File {
                file,
                writable,
                path,
            },
        )
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status> {
        let Some(entry) = self.entries.remove(&handle) else {
            return Err(status(StatusCode::Failure, "Объект закрыт"));
        };
        if let Open::File {
            file,
            writable: true,
            ..
        } = entry
        {
            file.sync_data().await.map_err(from_io)?;
        }
        Ok(ok(id))
    }

    async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Result<Data> {
        let (file, _) = self.file(&handle)?;
        let mut data = vec![0; (len as usize).min(CHUNK)];
        file.seek(SeekFrom::Start(offset)).await.map_err(from_io)?;
        let read = file.read(&mut data).await.map_err(from_io)?;
        if read == 0 {
            return Err(status(StatusCode::Eof, "Конец файла"));
        }
        data.truncate(read);
        Ok(Data { id, data })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status> {
        let (file, writable) = self.file(&handle)?;
        if !writable || data.len() > CHUNK || offset > file.metadata().await.map_err(from_io)?.len()
        {
            return Err(denied());
        }
        file.seek(SeekFrom::Start(offset)).await.map_err(from_io)?;
        file.write_all(&data).await.map_err(from_io)?;
        file.flush().await.map_err(from_io)?;
        Ok(ok(id))
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs> {
        let (path, _) = self.resolve(&path, false).await?;
        let metadata = fs::symlink_metadata(path).await.map_err(from_io)?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&metadata),
        })
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs> {
        self.stat(id, path).await
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs> {
        let (file, _) = self.file(&handle)?;
        let metadata = file.metadata().await.map_err(from_io)?;
        Ok(Attrs {
            id,
            attrs: FileAttributes::from(&metadata),
        })
    }

    async fn rename(&mut self, id: u32, old: SftpString, new: SftpString) -> Result<Status> {
        let (old, _) = self.resolve(&old, false).await?;
        let (new, _) = self.resolve(&new, true).await?;
        if !partial(&old) || partial(&new) || old.parent() != new.parent() {
            return Err(denied());
        }
        if self
            .entries
            .values()
            .any(|entry| matches!(entry, Open::File { path, .. } if path == &old))
        {
            return Err(status(
                StatusCode::Failure,
                "Закройте временный файл перед сохранением",
            ));
        }
        tokio::task::spawn_blocking(move || {
            let mut partial = tempfile::TempPath::try_from_path(old)?;
            partial.disable_cleanup(true);
            partial.persist_noclobber(new).map_err(|error| error.error)
        })
        .await
        .map_err(|_| status(StatusCode::Failure, "Не удалось завершить передачу"))?
        .map_err(from_io)?;
        Ok(ok(id))
    }
}

fn partial(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(".remote-nexus-")?.strip_suffix(".part"))
        .is_some_and(|key| key.len() == 16 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn status(code: StatusCode, message: &'static str) -> StatusReply {
    code.with_message(message).with_language_tag("ru")
}

fn denied() -> StatusReply {
    status(
        StatusCode::PermissionDenied,
        "Доступ ограничен общей папкой",
    )
}

fn from_io(error: io::Error) -> StatusReply {
    match error.kind() {
        io::ErrorKind::NotFound => status(StatusCode::NoSuchFile, "Файл или папка отсутствуют"),
        io::ErrorKind::PermissionDenied => denied(),
        io::ErrorKind::AlreadyExists => {
            status(StatusCode::Failure, "Файл назначения уже существует")
        }
        _ => status(
            StatusCode::Failure,
            "Не удалось выполнить операцию с файлом",
        ),
    }
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: "ru".to_owned(),
    }
}
