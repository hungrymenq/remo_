use std::{
    path::PathBuf,
    sync::{Arc, mpsc as std_mpsc},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use eframe::egui;
use russh::{
    Channel, ChannelMsg, Disconnect, client,
    keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key},
};
use russh_sftp::client::SftpSession;
use secrecy::ExposeSecret;
use tokio::{
    net::TcpStream,
    runtime::Handle,
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};

use super::{files, monitor};
use crate::config::{
    hosts::{Host, KnownHosts},
    vault::Credentials,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Offline,
    Connecting,
    Online(u64),
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Offline => "Не в сети",
            Self::Connecting => "Подключение",
            Self::Online(ms) if ms > 150 => "Высокая задержка",
            Self::Online(_) => "В сети",
        }
    }
}

pub struct TrustRequest {
    pub endpoint: String,
    pub fingerprint: String,
    pub response: oneshot::Sender<bool>,
}

pub enum Event {
    Status(Status),
    Trust(TrustRequest),
    Warning(String),
    Monitor(Result<monitor::Sample, String>),
    Files(files::Event),
}

#[derive(Clone)]
pub struct Events {
    queue: std_mpsc::Sender<Event>,
    ui: egui::Context,
}

impl Events {
    pub fn send(&self, event: Event) {
        let _ = self.queue.send(event);
        self.ui.request_repaint();
    }
}

pub enum Input {
    Bytes(Vec<u8>),
    Resize { columns: u32, rows: u32 },
}

pub enum Output {
    Reset,
    Bytes(Vec<u8>),
}

pub struct Session {
    pub events: std_mpsc::Receiver<Event>,
    pub output: mpsc::Receiver<Output>,
    pub input: mpsc::Sender<Input>,
    pub files: mpsc::Sender<files::Command>,
    _stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Session {
    pub fn start(
        runtime: &Handle,
        ui: egui::Context,
        host: Host,
        credentials: Credentials,
        known: Arc<KnownHosts>,
        cache: PathBuf,
    ) -> Self {
        let (queue, events) = std_mpsc::channel();
        let (output_tx, output) = mpsc::channel(64);
        let (input, input_rx) = mpsc::channel(128);
        let (files, files_rx) = mpsc::channel(32);
        let (stop_tx, stop) = oneshot::channel();
        let worker = Worker {
            events: Events { queue, ui },
            output: output_tx,
            input: input_rx,
            files: files_rx,
            stop,
            size: (80, 24),
        };
        let task = runtime.spawn(worker.run(host, credentials, known, cache));
        Self {
            events,
            output,
            input,
            files,
            _stop: stop_tx,
            task,
        }
    }

    pub fn close(self) -> tokio::task::JoinHandle<()> {
        self.task
    }
}

struct Worker {
    events: Events,
    output: mpsc::Sender<Output>,
    input: mpsc::Receiver<Input>,
    files: mpsc::Receiver<files::Command>,
    stop: oneshot::Receiver<()>,
    size: (u32, u32),
}

impl Worker {
    async fn run(
        mut self,
        host: Host,
        credentials: Credentials,
        known: Arc<KnownHosts>,
        cache: PathBuf,
    ) {
        let mut retries = 0;
        loop {
            self.events.send(Event::Status(Status::Connecting));
            let handler = Handler {
                endpoint: host.endpoint(),
                known: known.clone(),
                events: Some(self.events.clone()),
            };
            let connected = tokio::select! {
                _ = &mut self.stop => break,
                result = connect(&host, &credentials, handler) => result,
            };
            let (client, latency) = match connected {
                Ok(connection) => connection,
                Err(error) => {
                    self.report(&host, &error);
                    if retries > 0 && retries < 3 {
                        retries += 1;
                        if self.backoff(retries).await {
                            continue;
                        }
                    }
                    break;
                }
            };
            let shell = tokio::select! {
                _ = &mut self.stop => { disconnect(&client).await; break; }
                result = open_shell(&client, self.size) => result,
            };
            let mut shell = match shell {
                Ok(shell) => shell,
                Err(error) => {
                    self.report(&host, &error);
                    disconnect(&client).await;
                    break;
                }
            };
            let connected_at = Instant::now();
            if self.output.send(Output::Reset).await.is_err() {
                disconnect(&client).await;
                break;
            }
            self.events.send(Event::Status(Status::Online(latency)));
            let file_worker = files::run(&client, &mut self.files, &self.events, &host.id, &cache);
            let metrics = monitor::run(&client, &self.events, host.os);
            let outcome = tokio::select! {
                _ = &mut self.stop => None,
                result = handle_terminal(&mut shell, &mut self.input, &self.output, &self.events.ui, &mut self.size) => Some(result),
                _ = file_worker => None,
                _ = metrics => None,
            };
            let _ = timeout(Duration::from_secs(1), shell.close()).await;
            disconnect(&client).await;
            if let Some(Err(error)) = outcome {
                self.report(&host, &error);
                if connected_at.elapsed() > Duration::from_secs(30) {
                    retries = 0;
                }
                if retries < 3 {
                    retries += 1;
                    if self.backoff(retries).await {
                        continue;
                    }
                }
            }
            break;
        }
        self.events.send(Event::Status(Status::Offline));
    }

    async fn backoff(&mut self, step: u8) -> bool {
        self.events.send(Event::Status(Status::Connecting));
        tokio::select! {
            _ = &mut self.stop => false,
            _ = sleep(Duration::from_secs(1 << (step - 1))) => true,
        }
    }

    fn report(&self, host: &Host, error: &anyhow::Error) {
        tracing::warn!(хост = %host.endpoint(), причина = %format_args!("{error:#}"), "Ошибка SSH-сессии");
        self.events.send(Event::Warning(error.to_string()));
    }
}

pub(crate) type Client = client::Handle<Handler>;

pub(crate) struct Handler {
    endpoint: String,
    known: Arc<KnownHosts>,
    events: Option<Events>,
}

impl client::Handler for Handler {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        if let Some(known) = self.known.fingerprint(&self.endpoint)? {
            ensure!(
                known == fingerprint,
                "Изменился SSH-ключ для {}. Сохранённый отпечаток {}. Получен {}. Подключение заблокировано.",
                self.endpoint,
                known,
                fingerprint
            );
            return Ok(true);
        }
        let events = self
            .events
            .as_ref()
            .context("Сначала подтвердите SSH-ключ хоста в приложении")?;
        let (response, answer) = oneshot::channel();
        events.send(Event::Trust(TrustRequest {
            endpoint: self.endpoint.clone(),
            fingerprint: fingerprint.clone(),
            response,
        }));
        ensure!(
            matches!(timeout(Duration::from_secs(70), answer).await, Ok(Ok(true))),
            "Доверие к SSH-ключу не подтверждено"
        );
        let endpoint = self.endpoint.clone();
        let known = self.known.clone();
        tokio::task::spawn_blocking(move || known.trust(&endpoint, &fingerprint)).await??;
        Ok(true)
    }
}

async fn connect(
    host: &Host,
    credentials: &Credentials,
    handler: Handler,
) -> Result<(Client, u64)> {
    let started = Instant::now();
    let stream = timeout(
        REQUEST_TIMEOUT,
        TcpStream::connect((host.address.as_str(), host.port)),
    )
    .await
    .context("Истекло время подключения к хосту")?
    .context("Не удалось подключиться к адресу SSH")?;
    let latency = started.elapsed().as_millis() as u64;
    let config = client::Config {
        keepalive_interval: Some(Duration::from_secs(15)),
        keepalive_max: 3,
        inactivity_timeout: None,
        ..Default::default()
    };
    let mut session = timeout(
        Duration::from_secs(90),
        client::connect_stream(Arc::new(config), stream, handler),
    )
    .await
    .context("Истекло время согласования SSH")??;
    let auth = timeout(
        REQUEST_TIMEOUT,
        authenticate(&mut session, &host.user, credentials),
    )
    .await
    .context("Истекло время входа по SSH")??;
    ensure!(
        auth.success(),
        "Сервер отклонил имя пользователя или данные входа"
    );
    Ok((session, latency))
}

pub(crate) async fn connect_trusted(
    host: &Host,
    credentials: &Credentials,
    known: Arc<KnownHosts>,
) -> Result<Client> {
    let endpoint = host.endpoint();
    ensure!(
        known.fingerprint(&endpoint)?.is_some(),
        "Сначала подтвердите SSH-ключ хоста в приложении"
    );
    let handler = Handler {
        endpoint,
        known,
        events: None,
    };
    Ok(connect(host, credentials, handler).await?.0)
}

async fn authenticate(
    session: &mut Client,
    user: &str,
    credentials: &Credentials,
) -> Result<client::AuthResult> {
    match credentials {
        Credentials::Password(password) => Ok(session
            .authenticate_password(user, password.expose_secret())
            .await?),
        Credentials::Key {
            private_key,
            passphrase,
        } => {
            let private_key = private_key.clone();
            let passphrase = passphrase.clone();
            let key = tokio::task::spawn_blocking(move || {
                let phrase = passphrase.expose_secret();
                decode_secret_key(
                    private_key.expose_secret(),
                    (!phrase.is_empty()).then_some(phrase),
                )
            })
            .await?
            .context("Не удалось прочитать приватный ключ. Проверьте формат и кодовую фразу")?;
            let hash = if key.algorithm().is_rsa() {
                let preferred = session.best_supported_rsa_hash().await?;
                Some(preferred.flatten().unwrap_or(HashAlg::Sha256))
            } else {
                None
            };
            Ok(session
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await?)
        }
    }
}

async fn open_shell(client: &Client, (columns, rows): (u32, u32)) -> Result<Channel<client::Msg>> {
    timeout(REQUEST_TIMEOUT, async {
        let mut shell = client.channel_open_session().await?;
        shell
            .request_pty(true, "xterm-256color", columns, rows, 0, 0, &[])
            .await?;
        confirm(&mut shell)
            .await
            .context("Сервер не выделил терминал PTY")?;
        shell.request_shell(true).await?;
        Ok(shell)
    })
    .await
    .context("Истекло время открытия терминала")?
}

pub(crate) async fn sftp(client: &Client) -> Result<SftpSession> {
    timeout(REQUEST_TIMEOUT, async {
        let mut channel = client.channel_open_session().await?;
        channel.request_subsystem(true, "sftp").await?;
        confirm(&mut channel)
            .await
            .context("Сервер не открыл SFTP")?;
        let session = SftpSession::new(channel.into_stream()).await?;
        session.set_timeout(12);
        Ok(session)
    })
    .await
    .context("Истекло время открытия SFTP")?
}

async fn confirm(channel: &mut Channel<client::Msg>) -> Result<()> {
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Success => return Ok(()),
            ChannelMsg::Failure | ChannelMsg::Close | ChannelMsg::Eof => break,
            _ => {}
        }
    }
    bail!("Сервер отклонил запрос канала SSH")
}

pub(crate) async fn collect(client: &Client, command: &str) -> Result<Vec<u8>> {
    timeout(REQUEST_TIMEOUT, async {
        let mut channel = client.channel_open_session().await?;
        channel.exec(true, command).await?;
        let mut output = Vec::new();
        let mut success = false;
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    ensure!(
                        output.len().saturating_add(data.len()) <= 64 * 1024,
                        "Ответ мониторинга слишком велик"
                    );
                    output.extend_from_slice(&data);
                }
                ChannelMsg::ExitStatus { exit_status } => success = exit_status == 0,
                ChannelMsg::Failure | ChannelMsg::Close => break,
                _ => {}
            }
        }
        ensure!(success, "Сервер не вернул данные мониторинга");
        Ok(output)
    })
    .await
    .context("Сервер не ответил на запрос мониторинга")?
}

pub(super) async fn latency(client: &Client) -> Option<u64> {
    let start = Instant::now();
    let channel = timeout(Duration::from_secs(3), client.channel_open_session())
        .await
        .ok()?
        .ok()?;
    let elapsed = start.elapsed().as_millis() as u64;
    let _ = timeout(Duration::from_secs(1), channel.close()).await;
    Some(elapsed)
}

async fn handle_terminal(
    shell: &mut Channel<client::Msg>,
    input: &mut mpsc::Receiver<Input>,
    output: &mpsc::Sender<Output>,
    ui: &egui::Context,
    size: &mut (u32, u32),
) -> Result<()> {
    let mut exited = false;
    loop {
        tokio::select! {
            message = shell.wait() => match message {
                Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                    ui.request_repaint();
                    if output.send(Output::Bytes(data.to_vec())).await.is_err() { return Ok(()); }
                    ui.request_repaint();
                }
                Some(ChannelMsg::ExitStatus { .. }) => exited = true,
                Some(ChannelMsg::Failure) => bail!("Сервер отклонил запуск оболочки SSH"),
                Some(ChannelMsg::Close) | None if exited => return Ok(()),
                Some(ChannelMsg::Close) | None => bail!("Соединение с терминалом прервано"),
                _ => {}
            },
            command = input.recv() => match command {
                Some(Input::Bytes(bytes)) => timeout(REQUEST_TIMEOUT, shell.data_bytes(bytes)).await??,
                Some(Input::Resize { columns, rows }) => {
                    *size = (columns, rows);
                    timeout(REQUEST_TIMEOUT, shell.window_change(columns, rows, 0, 0)).await??;
                }
                None => return Ok(()),
            },
        }
    }
}

async fn disconnect(client: &Client) {
    let _ = timeout(
        Duration::from_secs(1),
        client.disconnect(Disconnect::ByApplication, "Завершение сессии", "ru"),
    )
    .await;
}
