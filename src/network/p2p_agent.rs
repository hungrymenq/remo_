#[cfg(all(windows, feature = "remote-screen"))]
pub mod desktop;
mod protocol;
mod share;
#[cfg(test)]
mod tests;

use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use quinn::{Connection, Endpoint};
use russh_sftp::client::SftpSession;
use secrecy::{ExposeSecret, SecretString};
use subtle::ConstantTimeEq;
use tokio::{fs, io::join, sync::Semaphore, task::JoinHandle, time::timeout};

use crate::config::{
    devices::{Peer, Trusted},
    hosts::new_id,
    vault::SharedVault as Vault,
};

use self::protocol::{Auth, Invitation, Remembered, Reply, device_name, local_name, verifier};

pub const LIFETIME: Duration = Duration::from_secs(300);
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

pub enum HostEvent {
    Connected {
        name: String,
        used_invite: bool,
    },
    #[cfg(all(windows, feature = "remote-screen"))]
    Desktop(Option<bool>),
    Disconnected,
}

pub struct Listener {
    endpoint: Endpoint,
    shared: Arc<HostState>,
    fingerprint: [u8; 32],
    task: Option<JoinHandle<()>>,
}

struct HostState {
    vault: Vault,
    root: Arc<PathBuf>,
    invite: Mutex<Option<Pending>>,
    active: Mutex<Option<Active>>,
    attempts: Mutex<Rate>,
    name: String,
    event: Arc<dyn Fn(HostEvent) + Send + Sync>,
}

struct Pending {
    verifier: [u8; 32],
    expires: Instant,
    remember: bool,
}

struct Active {
    id: Option<String>,
    link: Connection,
    #[cfg(all(windows, feature = "remote-screen"))]
    desktop: Option<tokio_util::sync::CancellationToken>,
}

struct Rate {
    started: Instant,
    count: u8,
}

impl Listener {
    pub async fn start(
        vault: Vault,
        root: PathBuf,
        port: u16,
        event: impl Fn(HostEvent) + Send + Sync + 'static,
    ) -> Result<Self> {
        let identity = identity(vault.clone()).await?;
        let (config, fingerprint) = protocol::server_config(&identity)?;
        fs::create_dir_all(&root)
            .await
            .context("Не удалось создать общую папку")?;
        let root = fs::canonicalize(root)
            .await
            .context("Не удалось открыть общую папку")?;
        let endpoint = Endpoint::server(
            config,
            SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into(),
        )
        .context("Не удалось открыть порт для подключения по токену")?;
        let shared = Arc::new(HostState {
            vault,
            root: Arc::new(root),
            invite: Mutex::new(None),
            active: Mutex::new(None),
            attempts: Mutex::new(Rate {
                started: Instant::now(),
                count: 0,
            }),
            name: local_name(),
            event: Arc::new(event),
        });
        let listening = endpoint.clone();
        let state = shared.clone();
        let task = tokio::spawn(async move {
            let handshakes = Arc::new(Semaphore::new(8));
            while let Some(incoming) = listening.accept().await {
                let Ok(slot) = handshakes.clone().try_acquire_owned() else {
                    incoming.refuse();
                    continue;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let Ok(Ok(link)) = timeout(AUTH_TIMEOUT, incoming).await else {
                        return;
                    };
                    let authenticated = timeout(AUTH_TIMEOUT, authenticate(&state, &link)).await;
                    drop(slot);
                    if let Ok(Ok(Some(streams))) = authenticated {
                        serve_channels(&state, &link, streams).await;
                    } else {
                        // Дать QUIC доставить ответ перед закрытием при ошибке входа.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        link.close(1_u8.into(), b"");
                    }
                });
            }
            listening.wait_idle().await;
        });
        Ok(Self {
            endpoint,
            shared,
            fingerprint,
            task: Some(task),
        })
    }

    pub fn invite(&self, ip: Ipv4Addr, remember: bool) -> Result<SecretString> {
        let address = SocketAddrV4::new(ip, self.endpoint.local_addr()?.port());
        protocol::validate_address(address)?;
        let secret = protocol::new_secret()?;
        let pending = Pending {
            verifier: verifier(&secret),
            expires: Instant::now() + LIFETIME,
            remember,
        };
        let code = Invitation {
            address,
            fingerprint: self.fingerprint,
            secret,
        }
        .encode()?;
        let mut invite = self
            .shared
            .invite
            .lock()
            .map_err(|_| anyhow::anyhow!("Ожидание токена недоступно"))?;
        *invite = Some(pending);
        Ok(code)
    }

    pub fn cancel_invitation(&self) {
        if let Ok(mut invite) = self.shared.invite.lock() {
            *invite = None;
        }
    }

    pub fn disconnect(&self, id: &str) {
        if let Ok(active) = self.shared.active.lock()
            && let Some(connected) = active.as_ref()
            && connected.id.as_deref() == Some(id)
        {
            connected.link.close(1_u8.into(), b"");
        }
    }

    #[cfg(all(windows, feature = "remote-screen"))]
    pub fn stop_desktop(&self, device: Option<&str>) {
        if let Ok(active) = self.shared.active.lock()
            && let Some(active) = active.as_ref()
            && device.is_none_or(|id| active.id.as_deref() == Some(id))
            && let Some(view) = &active.desktop
        {
            view.cancel();
        }
    }

    pub fn shutdown(mut self) -> Option<JoinHandle<()>> {
        self.endpoint.close(0_u8.into(), b"");
        self.task.take()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.endpoint.close(0_u8.into(), b"");
    }
}

async fn identity(vault: Vault) -> Result<crate::config::devices::Identity> {
    tokio::task::spawn_blocking(move || {
        let mut vault = lock_vault(&vault)?;
        if let Some(identity) = &vault.devices().identity {
            return Ok(identity.clone());
        }
        let identity = protocol::make_identity()?;
        vault.update_devices(|state| state.identity = Some(identity.clone()))?;
        Ok(identity)
    })
    .await?
}

fn lock_vault(
    vault: &Vault,
) -> Result<std::sync::MutexGuard<'_, crate::config::vault::UnlockedVault>> {
    vault
        .lock()
        .map_err(|_| anyhow::anyhow!("Хранилище устройств недоступно"))
}

async fn authenticate(state: &Arc<HostState>, link: &Connection) -> Result<Option<bool>> {
    let (mut output, mut input) = link.accept_bi().await?;
    let auth: Auth = protocol::read_frame(&mut input).await?;
    let streams = auth.streams;
    let owned = state.clone();
    let link_copy = link.clone();
    let (reply, notice) =
        tokio::task::spawn_blocking(move || authorize(&owned, link_copy, auth)).await??;
    let result = protocol::write_frame(&mut output, &reply).await;
    if let Some(event) = notice {
        if result.is_err() {
            clear_active(state, link);
            return Ok(None);
        }
        (state.event)(event);
        Ok(Some(streams))
    } else {
        result?;
        Ok(None)
    }
}

fn authorize(
    state: &HostState,
    link: Connection,
    auth: Auth,
) -> Result<(Reply, Option<HostEvent>)> {
    let allow = no_more_than_allowed(state);
    if !allow || auth.secret.expose_secret().len() != 43 {
        return Ok((Reply::Denied, None));
    }
    let delivered = verifier(&auth.secret);
    let mut invite = state
        .invite
        .lock()
        .map_err(|_| anyhow::anyhow!("Ожидание токена недоступно"))?;
    let mut vault = lock_vault(&state.vault)?;
    let mut active = state
        .active
        .lock()
        .map_err(|_| anyhow::anyhow!("Сессия устройства недоступна"))?;
    let name = device_name(&auth.name);
    let used_invite = auth.remembered_id.is_none();
    let mut remembered = None;
    let id = if let Some(id) = auth.remembered_id {
        if !vault
            .devices()
            .incoming
            .get(&id)
            .is_some_and(|entry| bool::from(entry.verifier.ct_eq(&delivered)))
        {
            return Ok((Reply::Denied, None));
        }
        Some(id)
    } else {
        let Some(pending) = invite
            .as_ref()
            .filter(|pending| pending.expires > Instant::now())
        else {
            return Ok((Reply::Denied, None));
        };
        if !bool::from(pending.verifier.ct_eq(&delivered)) {
            return Ok((Reply::Denied, None));
        }
        if pending.remember && auth.remember {
            let record = Remembered {
                id: new_id()?,
                secret: protocol::new_secret()?,
            };
            let id = record.id.clone();
            remembered = Some(record);
            Some(id)
        } else {
            None
        }
    };
    if active
        .as_ref()
        .is_some_and(|active| active.link.close_reason().is_none())
    {
        return Ok((Reply::Busy, None));
    }
    if let Some(record) = &remembered {
        let trusted = Trusted {
            name: name.clone(),
            verifier: verifier(&record.secret),
            desktop: Default::default(),
        };
        vault.update_devices(|devices| devices.incoming.insert(record.id.clone(), trusted))?;
    }
    if used_invite {
        *invite = None;
    }
    *active = Some(Active {
        id,
        link,
        #[cfg(all(windows, feature = "remote-screen"))]
        desktop: None,
    });
    Ok((
        Reply::Accepted {
            name: state.name.clone(),
            remembered,
            streams: auth.streams,
            desktop: auth.streams && cfg!(all(windows, feature = "remote-screen")),
        },
        Some(HostEvent::Connected { name, used_invite }),
    ))
}

fn no_more_than_allowed(state: &HostState) -> bool {
    let Ok(mut rate) = state.attempts.lock() else {
        return false;
    };
    if rate.started.elapsed() > Duration::from_secs(30) {
        rate.started = Instant::now();
        rate.count = 0;
    }
    if rate.count >= 20 {
        return false;
    }
    rate.count += 1;
    true
}

const FILE_STREAM: u8 = 1;
#[cfg(all(windows, feature = "remote-screen"))]
pub const DESKTOP_STREAM: u8 = 2;

async fn serve_channels(state: &Arc<HostState>, link: &Connection, streams: bool) {
    let stream = Arc::new(Semaphore::new(1));
    while let Ok((mut output, mut input)) = link.accept_bi().await {
        if streams {
            let mut kind = [0];
            if !matches!(
                timeout(Duration::from_secs(3), input.read_exact(&mut kind)).await,
                Ok(Ok(()))
            ) {
                let _ = output.reset(1_u8.into());
                continue;
            }
            #[cfg(all(windows, feature = "remote-screen"))]
            if kind[0] == DESKTOP_STREAM {
                desktop::start_host(state.clone(), link.clone(), input, output);
                continue;
            }
            if kind[0] != FILE_STREAM {
                let _ = output.reset(1_u8.into());
                continue;
            }
        }
        let Ok(lease) = stream.clone().try_acquire_owned() else {
            let _ = output.reset(1_u8.into());
            let _ = input.stop(1_u8.into());
            continue;
        };
        let share = share::Share::new(state.root.clone(), lease);
        russh_sftp::server::run(join(input, output), share).await;
    }
    clear_active(state, link);
}

fn clear_active(state: &HostState, link: &Connection) {
    if let Ok(mut active) = state.active.lock()
        && active
            .as_ref()
            .is_some_and(|active| active.link.stable_id() == link.stable_id())
    {
        #[cfg(all(windows, feature = "remote-screen"))]
        if let Some(view) = active.as_ref().and_then(|active| active.desktop.as_ref()) {
            view.cancel();
        }
        *active = None;
        (state.event)(HostEvent::Disconnected);
    }
}

pub enum Target {
    Code { text: SecretString, remember: bool },
    Saved { id: String, peer: Peer },
}

pub struct Client {
    _endpoint: Endpoint,
    pub link: Connection,
    pub name: String,
    pub id: Option<String>,
    cache_id: String,
    streams: bool,
    #[cfg(all(windows, feature = "remote-screen"))]
    desktop: bool,
}

impl Client {
    pub async fn transfer_loop(
        &self,
        receiver: &mut tokio::sync::mpsc::Receiver<super::files::Command>,
        events: &(dyn Fn(super::files::Event) + Sync),
        cache: &std::path::Path,
    ) {
        tokio::select! {
            _ = self.link.closed() => {}
            _ = super::files::run_transport(|| self.files(), receiver, events, &self.cache_id, cache) => {}
        }
    }

    pub async fn connect(target: Target, vault: Vault) -> Result<Self> {
        let (address, fingerprint, auth) = match target {
            Target::Code { text, remember } => {
                let invite = Invitation::parse(text.expose_secret())?;
                (
                    invite.address,
                    invite.fingerprint,
                    Auth {
                        name: local_name(),
                        remembered_id: None,
                        remember,
                        streams: true,
                        secret: invite.secret,
                    },
                )
            }
            Target::Saved { id, peer } => {
                protocol::validate_address(peer.address)?;
                (
                    peer.address,
                    peer.fingerprint,
                    Auth {
                        name: local_name(),
                        remembered_id: Some(id),
                        remember: true,
                        streams: true,
                        secret: peer.secret,
                    },
                )
            }
        };
        let mut endpoint = Endpoint::client(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())
            .context("Не удалось открыть локальный UDP-сокет")?;
        endpoint.set_default_client_config(protocol::client_config(fingerprint)?);
        let (link, reply) = timeout(AUTH_TIMEOUT, async {
            let link = endpoint
                .connect(address.into(), "remote-nexus")?
                .await
                .context("Не удалось подтвердить устройство по QUIC")?;
            let (mut output, mut input) = link.open_bi().await?;
            protocol::write_frame(&mut output, &auth).await?;
            let reply: Reply = protocol::read_frame(&mut input).await?;
            Ok::<_, anyhow::Error>((link, reply))
        })
        .await
        .context("Устройство не ответило. Проверьте сеть и UDP-порт")??;
        let (name, remembered, streams, _desktop) = match reply {
            Reply::Accepted {
                name,
                remembered,
                streams,
                desktop,
            } => (device_name(&name), remembered, streams, desktop),
            Reply::Denied => bail!("Токен недействителен, истёк или доступ отозван"),
            Reply::Busy => bail!("Второй компьютер уже обслуживает подключение"),
        };
        let id = tokio::task::spawn_blocking({
            let name = name.clone();
            move || -> Result<Option<String>> {
                let mut vault = lock_vault(&vault)?;
                if let Some(Remembered { id, secret }) = remembered {
                    ensure!(
                        auth.remember && auth.remembered_id.is_none(),
                        "Некорректный ответ устройства"
                    );
                    vault.update_devices(|devices| {
                        devices.peers.insert(
                            id.clone(),
                            Peer {
                                name,
                                address,
                                fingerprint,
                                secret,
                            },
                        );
                        devices.last_peer = Some(id.clone());
                    })?;
                    Ok(Some(id))
                } else {
                    if auth.remembered_id.is_some()
                        && vault.devices().last_peer != auth.remembered_id
                    {
                        vault.update_devices(|data| data.last_peer = auth.remembered_id.clone())?;
                    }
                    Ok(auth.remembered_id)
                }
            }
        })
        .await??;
        Ok(Self {
            _endpoint: endpoint,
            link,
            name,
            id,
            cache_id: URL_SAFE_NO_PAD.encode(fingerprint),
            streams,
            #[cfg(all(windows, feature = "remote-screen"))]
            desktop: _desktop && streams,
        })
    }

    #[cfg(all(windows, feature = "remote-screen"))]
    pub fn desktop_link(&self) -> Option<Connection> {
        self.desktop.then(|| self.link.clone())
    }

    pub async fn files(&self) -> Result<SftpSession> {
        timeout(AUTH_TIMEOUT, async {
            let (mut output, input) = self.link.open_bi().await?;
            if self.streams {
                output.write_all(&[FILE_STREAM]).await?;
            }
            Ok(SftpSession::new(join(input, output)).await?)
        })
        .await
        .context("Не удалось открыть файловый канал устройства")?
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.link.close(0_u8.into(), b"");
    }
}

pub fn lan_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // UDP connect определяет локальный маршрут без передачи пакета.
    socket.connect((Ipv4Addr::new(1, 1, 1, 1), 9)).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(address) => Some(*address.ip()),
        SocketAddr::V6(_) => None,
    }
}
