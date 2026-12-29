use std::{
    net::{IpAddr, SocketAddr, SocketAddrV6},
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use libadb::{
    AdbKey, Connection, ConnectionConfig, HostBanner, Splittable, TlsClientConfig, TlsIdentity,
    TokioTcp,
    auth::Authenticator,
    channel::ChannelId,
    keys::{KeyName, rsa::rand_core::OsRng},
    pairing::{PairingError, pair},
    transport::tls::MaybeTls,
};
use mdns_sd::{ScopedIp, ServiceDaemon, ServiceEvent};
use rsa::pkcs8::EncodePrivateKey;
use rustls::{
    ClientConfig, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls13_signature},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::ParsedCertificate,
};
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use tokio::{net::TcpStream, time::timeout};

use crate::config::vault::{AndroidWifi, SharedVault};

use super::adb;

const SERVICE: &str = "_adb-tls-connect._tcp.local.";
const IO_TIMEOUT: Duration = Duration::from_secs(5);
type Tls = MaybeTls<TokioTcp>;
type Reader = libadb::Reader<<Tls as Splittable>::ReadHalf, <Tls as Splittable>::WriteHalf>;
type Writer = libadb::Writer<<Tls as Splittable>::WriteHalf>;

pub fn address(value: &str) -> Result<SocketAddr> {
    let address: SocketAddr = value
        .trim()
        .parse()
        .context("Введите IP-адрес и порт с экрана телефона")?;
    ensure!(
        address.port() != 0 && !address.ip().is_unspecified() && !address.ip().is_multicast(),
        "Недопустимый адрес Android"
    );
    Ok(address)
}

async fn key(vault: &SharedVault) -> Result<(AdbKey, TlsIdentity)> {
    let vault = vault.clone();
    tokio::task::spawn_blocking(move || {
        let key = adb::load_key(&vault)?;
        let der = key
            .to_pkcs8_der()
            .map_err(|_| anyhow!("Не удалось прочитать ключ ADB"))?;
        let key = AdbKey::from_pkcs8_der(der.as_bytes(), &mut OsRng, KeyName::new("remote-nexus")?)
            .context("Не удалось подготовить ключ для отладки по Wi‑Fi")?;
        let identity = TlsIdentity::from_key(&key, &mut OsRng)
            .context("Не удалось подготовить сертификат ADB")?;
        Ok((key, identity))
    })
    .await
    .context("Не удалось подготовить ключ Android")?
}

async fn dial(address: SocketAddr) -> Result<Tls> {
    let socket = timeout(IO_TIMEOUT, TcpStream::connect(address))
        .await
        .context("Телефон не ответил по Wi‑Fi")?
        .context("Не удалось подключиться к адресу Android")?;
    socket
        .set_nodelay(true)
        .context("Не удалось настроить соединение Android")?;
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(8))
        .with_interval(Duration::from_secs(3))
        .with_retries(3);
    if let Err(error) = socket2::SockRef::from(&socket).set_tcp_keepalive(&keepalive) {
        tracing::debug!(причина = %error, "Windows не настроила проверку соединения Android");
    }
    Ok(MaybeTls::plain(TokioTcp::new(socket)))
}

pub async fn pair_device(
    vault: SharedVault,
    address: SocketAddr,
    code: SecretString,
    session_address: Option<SocketAddr>,
    active: Vec<String>,
) -> Result<String> {
    let code = code.expose_secret();
    ensure!(
        code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()),
        "Код сопряжения состоит из шести цифр"
    );
    ensure!(
        session_address
            .is_none_or(|session| session.ip() == address.ip() && session.port() != address.port()),
        "Укажите адрес того же телефона с главным портом беспроводной отладки"
    );
    let (key, identity) = key(&vault).await?;
    let tls = TlsClientConfig::adb(&identity)
        .context("Не удалось настроить TLS для сопряжения Android")?;
    let mut transport = dial(address).await?;
    let paired = timeout(
        Duration::from_secs(12),
        pair(&mut transport, &tls, &key, code, &mut OsRng),
    )
    .await
    .context("Истекло время сопряжения. Откройте на телефоне окно с новым кодом")?
    .map_err(|error| match error {
        PairingError::WrongCode => anyhow!("Телефон отклонил код сопряжения"),
        _ => anyhow!(error)
            .context("Не удалось выполнить сопряжение. Проверьте адрес и код в окне телефона"),
    })?;
    let id = paired.guid;
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "Телефон прислал недопустимый идентификатор сопряжения"
    );
    ensure!(
        !active.contains(&id),
        "Сначала отключите этот телефон, затем повторите сопряжение"
    );
    let stored = id.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        vault
            .lock()
            .map_err(|_| anyhow!("Хранилище недоступно"))?
            .set_android_wifi(
                stored,
                Some(AndroidWifi {
                    name: format!("Android · {}", address.ip()),
                    paired_ip: address.ip(),
                    address: session_address,
                    public_key: None,
                }),
            )?;
        Ok(())
    })
    .await
    .context("Не удалось сохранить сопряжение Android")??;
    Ok(id)
}

struct Browse(ServiceDaemon);

impl Drop for Browse {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

fn service_matches(instance: &str, id: &str) -> bool {
    instance.split_once('.').is_some_and(|(name, suffix)| {
        name.eq_ignore_ascii_case(id) && suffix.eq_ignore_ascii_case(SERVICE)
    })
}

fn discovery_address(address: &ScopedIp, port: u16) -> Option<SocketAddr> {
    match address {
        ScopedIp::V4(ip) => Some(SocketAddr::new((*ip.addr()).into(), port)),
        ScopedIp::V6(ip) => Some(SocketAddr::V6(SocketAddrV6::new(
            *ip.addr(),
            port,
            0,
            ip.scope_id().index,
        ))),
        _ => None,
    }
}

async fn discover(id: &str, paired_ip: Option<IpAddr>) -> Option<SocketAddr> {
    let service = Browse(ServiceDaemon::new().ok()?);
    let events = service.0.browse(SERVICE).ok()?;
    timeout(Duration::from_secs(4), async {
        while let Ok(event) = events.recv_async().await {
            if let ServiceEvent::ServiceResolved(service) = event
                && service_matches(service.get_fullname(), id)
            {
                let found = service
                    .get_addresses()
                    .iter()
                    .filter_map(|ip| discovery_address(ip, service.get_port()))
                    .filter(|address| {
                        address.port() != 0
                            && !address.ip().is_unspecified()
                            && !address.ip().is_multicast()
                            && !address.ip().is_loopback()
                    })
                    .filter(|address| paired_ip.is_none_or(|expected| address.ip() == expected))
                    .min_by_key(|address| (address.is_ipv6(), *address));
                if found.is_some() {
                    return found;
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

pub async fn connect(
    vault: &SharedVault,
    id: &str,
    address: Option<SocketAddr>,
) -> Result<(Client, Link)> {
    let device = vault
        .lock()
        .map_err(|_| anyhow!("Хранилище недоступно"))?
        .android_wifi()
        .get(id)
        .cloned()
        .context("Сопряжение Android не найдено")?;
    if device.public_key.is_none()
        && address.is_some_and(|address| address.ip() != device.paired_ip)
    {
        bail!("При первом подключении используйте IP-адрес, по которому выполнено сопряжение")
    }
    let (key, identity) = key(vault).await?;
    let address = if let Some(manual) = address {
        manual
    } else {
        discover(id, device.public_key.is_none().then_some(device.paired_ip)).await.or(device.address)
            .context("Телефон не найден в локальной сети. Введите адрес с главного экрана беспроводной отладки")?
    };
    let observed = Arc::new(OnceLock::new());
    let profile = client_config(&key, &identity, device.public_key, observed.clone())?;
    let connection = timeout(
        IO_TIMEOUT,
        Connection::connect_tls(
            dial(address).await?,
            TlsOnly,
            HostBanner::Features(&[]),
            ConnectionConfig::new()
                .with_max_channels(8)
                .with_max_rx_per_channel(1024 * 1024),
            &profile,
        ),
    )
    .await
    .context("Телефон не завершил подключение по Wi‑Fi. Проверьте порт отладки")?;
    if let (Some(expected), Some(actual)) = (device.public_key, observed.get())
        && expected != *actual
    {
        bail!("Ключ беспроводной отладки изменился. Выполните сопряжение телефона заново")
    }
    let connection = connection.context("Не удалось открыть защищённое подключение. Проверьте порт и список сопряжённых устройств на телефоне")?;
    ensure!(
        connection.transport().is_tls(),
        "Указанный порт Android не поддерживает защищённую беспроводную отладку"
    );
    let fingerprint = *observed
        .get()
        .context("Телефон не предоставил ключ для TLS")?;
    let title: String = connection
        .device_banner_parsed()
        .product_model()
        .into_iter()
        .flat_map(str::chars)
        .filter(|ch| !ch.is_control())
        .take(64)
        .collect();
    let id = id.to_owned();
    let vault = vault.clone();
    tokio::task::spawn_blocking(move || {
        save_connection(&vault, id, device, title, fingerprint, address)
    })
    .await
    .context("Не удалось сохранить подключение Android")??;
    let (reader, writer) = connection
        .split()
        .context("Не удалось открыть каналы Android по Wi‑Fi")?;
    Ok((Client(writer), Link(reader)))
}

fn save_connection(
    vault: &SharedVault,
    id: String,
    mut original: AndroidWifi,
    title: String,
    fingerprint: [u8; 32],
    address: SocketAddr,
) -> Result<()> {
    // Пока шёл обмен TLS, владелец мог удалить пару или подключить её заново.
    // Проверка и запись должны выполняться под одной блокировкой.
    let mut vault = vault.lock().map_err(|_| anyhow!("Хранилище недоступно"))?;
    let current = vault
        .android_wifi()
        .get(&id)
        .context("Сопряжение Android удалено во время подключения")?;
    ensure!(
        current.public_key == original.public_key
            && current.paired_ip == original.paired_ip
            && current.address == original.address
            && current.name == original.name,
        "Сопряжение Android изменилось. Подключитесь заново"
    );
    if !title.is_empty() {
        original.name = title;
    }
    original.public_key = Some(fingerprint);
    original.address = Some(address);
    vault.set_android_wifi(id, Some(original))?;
    Ok(())
}

struct TlsOnly;

impl Authenticator for TlsOnly {
    type Error = &'static str;

    async fn sign(&mut self, _token: &[u8]) -> Result<Vec<u8>, Self::Error> {
        Err("Беспроводная отладка требует TLS")
    }

    fn public_key(&self) -> &[u8] {
        &[]
    }

    fn offer_public_key(&self) -> bool {
        false
    }
}

fn client_config(
    key: &AdbKey,
    identity: &TlsIdentity,
    expected: Option<[u8; 32]>,
    observed: Arc<OnceLock<[u8; 32]>>,
) -> Result<TlsClientConfig> {
    let base = TlsClientConfig::adb(identity).context("Не удалось настроить TLS для Android")?;
    let provider = base.rustls().crypto_provider().clone();
    let verifier = PeerKey {
        provider: provider.clone(),
        expected,
        observed,
    };
    let der = key
        .to_pkcs8_der()
        .context("Не удалось загрузить закрытый ключ ADB")?;
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(
            vec![CertificateDer::from(identity.certificate_der().to_vec())],
            PrivatePkcs8KeyDer::from(der.as_bytes().to_vec()).into(),
        )?;
    config.enable_sni = false;
    config.resumption = rustls::client::Resumption::disabled();
    Ok(TlsClientConfig::from_rustls(
        Arc::new(config),
        ServerName::try_from("adb").unwrap(),
    ))
}

#[derive(Debug)]
struct PeerKey {
    provider: Arc<CryptoProvider>,
    expected: Option<[u8; 32]>,
    observed: Arc<OnceLock<[u8; 32]>>,
}

impl ServerCertVerifier for PeerKey {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let public_key = ParsedCertificate::try_from(certificate)?.subject_public_key_info();
        let actual = Sha256::digest(public_key.as_ref()).into();
        let _ = self.observed.set(actual);
        if self.expected.is_some_and(|expected| expected != actual) {
            return Err(rustls::Error::General(
                "Ключ беспроводной отладки изменился".into(),
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOffered,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Clone)]
pub struct Client(Writer);
pub struct Link(Reader);

impl Link {
    pub async fn run(self) -> Result<()> {
        self.0
            .run()
            .await
            .map(|_| ())
            .context("Соединение Android по Wi‑Fi прервалось")
    }
}

impl Client {
    pub async fn open(&self, service: &str) -> Result<Option<Stream>> {
        match timeout(IO_TIMEOUT, self.0.open_channel(service.as_bytes()))
            .await
            .context("Телефон не открыл канал ADB по Wi‑Fi")?
        {
            Ok(id) => Ok(Some(Stream {
                id,
                writer: self.0.clone(),
            })),
            Err(libadb::Error::ChannelClosed) => Ok(None),
            Err(error) => Err(error).context("Не удалось открыть канал Android по Wi‑Fi"),
        }
    }
}

pub struct Stream {
    id: ChannelId,
    writer: Writer,
}

impl Stream {
    pub(super) async fn forward(
        &self,
        socket: TcpStream,
        stop: tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        use libadb::channel::SelectResult;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (mut read, mut write) = socket.into_split();
        // Не прерываем отправку пакетов libadb при завершении соседней
        // задачи. В частности, select_channel дожидается отправки OKAY.
        let from_phone = async {
            let _guard = stop.drop_guard_ref();
            let mut bytes = vec![0; 32 * 1024];
            while !stop.is_cancelled() {
                let count = match self
                    .writer
                    .select_channel(self.id, &mut bytes, stop.cancelled())
                    .await
                {
                    Ok(SelectResult::Data(count)) if count > 0 => count,
                    Ok(_) | Err(libadb::Error::ChannelClosed) => break,
                    Err(error) => return Err(error).context("Ошибка чтения канала SSH по Wi‑Fi"),
                };
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    result = timeout(IO_TIMEOUT, write.write_all(&bytes[..count])) => {
                        result.context("Клиент SSH не принимает данные")??;
                    }
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let to_phone = async {
            let _guard = stop.drop_guard_ref();
            let mut bytes = vec![0; 32 * 1024];
            loop {
                let count = tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    result = read.read(&mut bytes) => result?,
                };
                if count == 0 {
                    break;
                }
                self.write_all(&bytes[..count]).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let (incoming, outgoing) = tokio::join!(from_phone, to_phone);
        incoming.and(outgoing)
    }

    async fn read(&self, buffer: &mut [u8]) -> Result<Option<usize>> {
        match self.writer.read_channel(self.id, buffer).await {
            Ok(count) => Ok(Some(count)),
            Err(libadb::Error::ChannelClosed) => Ok(None),
            Err(error) => Err(error).context("Не удалось прочитать данные Android по Wi‑Fi"),
        }
    }

    pub async fn read_chunk(&self) -> Result<Option<Vec<u8>>> {
        let mut buffer = vec![0; 4096];
        let Some(count) = self.read(&mut buffer).await? else {
            return Ok(None);
        };
        buffer.truncate(count);
        Ok(Some(buffer))
    }

    pub async fn read_exact(&self, mut buffer: &mut [u8]) -> Result<()> {
        while !buffer.is_empty() {
            let count = self
                .read(buffer)
                .await?
                .context("Телефон закрыл канал Android по Wi‑Fi")?;
            ensure!(count != 0, "Телефон прислал пустой блок Android по Wi‑Fi");
            buffer = &mut buffer[count..];
        }
        Ok(())
    }

    pub async fn write_all(&self, data: &[u8]) -> Result<()> {
        timeout(IO_TIMEOUT, self.writer.write_channel(self.id, data))
            .await
            .context("Телефон перестал принимать данные по Wi‑Fi")?
            .context("Не удалось передать данные Android по Wi‑Fi")
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let writer = self.writer.clone();
        let id = self.id;
        tokio::spawn(async move {
            let _ = timeout(IO_TIMEOUT, writer.close_channel(id)).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_connection_cannot_restore_or_overwrite_a_replaced_pair() {
        use crate::config::vault::UnlockedVault;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.enc");
        let password: SecretString = "Пароль тестового профиля".to_owned().into();
        let vault = Arc::new(Mutex::new(UnlockedVault::create(&path, &password).unwrap()));
        let address: SocketAddr = "127.0.0.1:4321".parse().unwrap();
        let original = AndroidWifi {
            name: "Телефон".to_owned(),
            paired_ip: address.ip(),
            address: Some(address),
            public_key: Some([1; 32]),
        };
        let late = || {
            save_connection(
                &vault,
                "adb-test".into(),
                original.clone(),
                "Старый".into(),
                [1; 32],
                address,
            )
        };
        let replace = |record| {
            vault
                .lock()
                .unwrap()
                .set_android_wifi("adb-test".into(), record)
                .unwrap()
        };
        replace(Some(original.clone()));
        replace(None);
        assert!(late().is_err());
        assert!(
            !vault
                .lock()
                .unwrap()
                .android_wifi()
                .contains_key("adb-test")
        );
        replace(Some(AndroidWifi {
            public_key: Some([2; 32]),
            ..original.clone()
        }));
        assert!(late().is_err());
        let vault = vault.lock().unwrap();
        let current = &vault.android_wifi()["adb-test"];
        assert_eq!(current.public_key, Some([2; 32]));
        assert_eq!(current.name, "Телефон");
    }

    #[test]
    fn matches_only_the_paired_device_discovery_record() {
        assert!(service_matches(
            "adb-id._adb-tls-connect._tcp.local.",
            "adb-ID"
        ));
        assert!(!service_matches(
            "adb-id-other._adb-tls-connect._tcp.local.",
            "adb-id"
        ));
        assert!(!service_matches(
            "adb-id._adb-tls-pairing._tcp.local.",
            "adb-id"
        ));
    }

    #[test]
    fn permits_the_saved_device_public_key_and_rejects_a_different_one() {
        let key = AdbKey::generate(&mut OsRng, KeyName::new("remote-nexus").unwrap()).unwrap();
        let identity = TlsIdentity::from_key(&key, &mut OsRng).unwrap();
        let provider = TlsClientConfig::adb(&identity)
            .unwrap()
            .rustls()
            .crypto_provider()
            .clone();
        let cert = CertificateDer::from(identity.certificate_der());
        let observed = Arc::new(OnceLock::new());
        let mut verifier = PeerKey {
            provider,
            expected: None,
            observed: observed.clone(),
        };
        let check = |verifier: &PeerKey| {
            verifier.verify_server_cert(
                &cert,
                &[],
                &ServerName::try_from("adb").unwrap(),
                &[],
                UnixTime::now(),
            )
        };
        assert!(check(&verifier).is_ok());
        let mut key = *observed.get().unwrap();
        verifier.expected = Some(key);
        assert!(check(&verifier).is_ok());
        key[0] ^= 1;
        verifier.expected = Some(key);
        assert!(check(&verifier).is_err());
    }

    #[tokio::test]
    async fn reconnects_over_tls_with_the_saved_phone_record() {
        use crate::config::vault::UnlockedVault;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.enc");
        let password: SecretString = "Пароль тестового профиля".to_owned().into();
        let vault = Arc::new(Mutex::new(UnlockedVault::create(&path, &password).unwrap()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        vault
            .lock()
            .unwrap()
            .set_android_wifi(
                "adb-test".to_owned(),
                Some(AndroidWifi {
                    name: "Android".to_owned(),
                    paired_ip: address.ip(),
                    address: Some(address),
                    public_key: None,
                }),
            )
            .unwrap();

        let key = AdbKey::generate(&mut OsRng, KeyName::new("android-test").unwrap()).unwrap();
        let identity = TlsIdentity::from_key(&key, &mut OsRng).unwrap();
        let provider = TlsClientConfig::adb(&identity)
            .unwrap()
            .rustls()
            .crypto_provider()
            .clone();
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(identity.certificate_der().to_vec())],
                    PrivatePkcs8KeyDer::from(key.to_pkcs8_der().unwrap().as_bytes().to_vec())
                        .into(),
                )
                .unwrap(),
        );
        let server = async {
            for _ in 0..2 {
                let (socket, _) = timeout(Duration::from_secs(20), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                let socket = socket.into_std().unwrap();
                let config = config.clone();
                tokio::task::spawn_blocking(move || fake_phone(socket, config))
                    .await
                    .unwrap();
            }
        };
        let application = async {
            let (client, link) = connect(&vault, "adb-test", Some(address)).await.unwrap();
            drop((client, link, vault));
            let vault = Arc::new(Mutex::new(UnlockedVault::open(&path, &password).unwrap()));
            {
                let vault = vault.lock().unwrap();
                let device = &vault.android_wifi()["adb-test"];
                assert_eq!(device.name, "Тестовый телефон");
                assert!(device.public_key.is_some());
                assert_eq!(device.address, Some(address));
            }
            connect(&vault, "adb-test", Some(address)).await.unwrap();
        };
        tokio::join!(server, application);
    }

    fn fake_phone(mut socket: std::net::TcpStream, config: Arc<rustls::ServerConfig>) {
        use libadb::protocol::constant::{ADB_VERSION, MAX_PAYLOAD, STLS_VERSION};
        use std::io::{Read, Write};

        fn command(socket: &mut impl Read) -> [u8; 4] {
            let mut header = [0; 24];
            socket.read_exact(&mut header).unwrap();
            let payload = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
            assert!(payload < 1024);
            socket.read_exact(&mut vec![0; payload]).unwrap();
            header[..4].try_into().unwrap()
        }

        fn send(socket: &mut impl Write, name: [u8; 4], first: u32, second: u32, payload: &[u8]) {
            let command = u32::from_le_bytes(name);
            for word in [command, first, second, payload.len() as u32, 0, !command] {
                socket.write_all(&word.to_le_bytes()).unwrap();
            }
            socket.write_all(payload).unwrap();
            socket.flush().unwrap();
        }

        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        socket.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        assert_eq!(&command(&mut socket), b"CNXN");
        send(&mut socket, *b"STLS", STLS_VERSION, 0, &[]);
        assert_eq!(&command(&mut socket), b"STLS");
        let mut tls =
            rustls::StreamOwned::new(rustls::ServerConnection::new(config).unwrap(), socket);
        send(
            &mut tls,
            *b"CNXN",
            ADB_VERSION,
            MAX_PAYLOAD,
            "device::ro.product.model=Тестовый телефон;".as_bytes(),
        );
    }
}
