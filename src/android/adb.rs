use std::{collections::HashMap, io::Cursor, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use nusb::{
    DeviceInfo, Endpoint,
    descriptors::TransferType,
    transfer::{Buffer, Bulk, Direction, In, Out},
};
use rsa::{
    Pkcs1v15Sign, PrivateKey,
    pkcs8::{DecodePrivateKey, EncodePrivateKey},
    traits::PublicKeyParts,
};
use secrecy::ExposeSecret;
use tokio::{sync::mpsc, time::timeout};
use zeroize::Zeroizing;

use crate::config::vault::SharedVault;

const HEADER: usize = 24;
const MAX_DATA: usize = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION: u32 = 0x0100_0001;
const CNXN: u32 = u32::from_le_bytes(*b"CNXN");
const AUTH: u32 = u32::from_le_bytes(*b"AUTH");
const OPEN: u32 = u32::from_le_bytes(*b"OPEN");
const OKAY: u32 = u32::from_le_bytes(*b"OKAY");
const CLSE: u32 = u32::from_le_bytes(*b"CLSE");
const WRTE: u32 = u32::from_le_bytes(*b"WRTE");
type UsbIn = Endpoint<Bulk, In>;
type UsbOut = Endpoint<Bulk, Out>;

fn is_adb(class: u8, subclass: u8, protocol: u8) -> bool {
    (class, subclass, protocol) == (0xff, 0x42, 1)
}

pub async fn devices() -> Result<Vec<DeviceInfo>> {
    Ok(nusb::list_devices()
        .await
        .context("Не удалось перечислить устройства USB")?
        .filter(|device| {
            device.interfaces().any(|interface| {
                is_adb(
                    interface.class(),
                    interface.subclass(),
                    interface.protocol(),
                )
            })
        })
        .collect())
}

pub async fn connect(
    device: &DeviceInfo,
    key: &PrivateKey,
    authorize: impl FnOnce(),
) -> Result<(Client, Link)> {
    let number = device
        .interfaces()
        .find(|interface| {
            is_adb(
                interface.class(),
                interface.subclass(),
                interface.protocol(),
            )
        })
        .context("Интерфейс отладки Android недоступен")?
        .interface_number();
    let device = device
        .open()
        .await
        .context("Телефон отключён или драйвер USB недоступен")?;
    let interface = device.claim_interface(number).await.context(
        "Не удалось открыть ADB. Проверьте драйвер телефона и закройте другие программы отладки",
    )?;
    let alternate = interface
        .descriptor()
        .context("Не удалось прочитать интерфейс ADB")?;
    let endpoint = |direction| {
        alternate
            .endpoints()
            .find(|ep| ep.transfer_type() == TransferType::Bulk && ep.direction() == direction)
            .map(|ep| ep.address())
            .context("Не найдены каналы ADB")
    };
    let mut input = interface.endpoint::<Bulk, In>(endpoint(Direction::In)?)?;
    let mut output = interface.endpoint::<Bulk, Out>(endpoint(Direction::Out)?)?;

    send_packet(
        &mut output,
        &Packet::new(CNXN, VERSION, MAX_DATA as u32, b"host::\0".to_vec()),
        true,
    )
    .await?;
    let mut response = timeout(IO_TIMEOUT, read_packet(&mut input))
        .await
        .context("Телефон не ответил на запрос ADB")??;
    if response.command == AUTH {
        ensure!(
            response.first == 1 && response.data.len() == 20,
            "Неверный запрос авторизации ADB"
        );
        let signature = key
            .sign_with_rng(
                &mut rand::rngs::SysRng,
                Pkcs1v15Sign::new::<sha1::Sha1>(),
                &response.data,
            )
            .map_err(|_| anyhow!("Не удалось подписать запрос ADB"))?;
        send_packet(&mut output, &Packet::new(AUTH, 2, 0, signature), true).await?;
        response = timeout(IO_TIMEOUT, read_packet(&mut input))
            .await
            .context("Телефон не ответил на подпись ADB")??;
        if response.command == AUTH && response.first == 1 {
            authorize();
            let public = android_public_key(key)?;
            send_packet(&mut output, &Packet::new(AUTH, 3, 0, public), true).await?;
            response = timeout(Duration::from_secs(90), read_packet(&mut input))
                .await
                .context(
                    "Подтвердите отладку USB на разблокированном телефоне и повторите подключение",
                )??;
        }
    }
    ensure!(
        response.command == CNXN && response.data.starts_with(b"device::"),
        "Телефон отклонил подключение ADB"
    );
    let limit = (response.second as usize).min(MAX_DATA);
    ensure!(limit >= 1024, "Недопустимый размер пакетов ADB");
    let (send, requests) = mpsc::channel(16);
    Ok((
        Client {
            send,
            next_id: 1,
            limit,
        },
        Link {
            input,
            output,
            requests,
            checksum: response.first < VERSION,
        },
    ))
}

pub fn load_key(vault: &SharedVault) -> Result<PrivateKey> {
    let saved = vault
        .lock()
        .map_err(|_| anyhow!("Хранилище недоступно"))?
        .android_key()
        .cloned();
    if let Some(saved) = saved {
        return decode_key(&saved);
    }
    let key = PrivateKey::new(&mut rand::rngs::SysRng, 2048)
        .map_err(|_| anyhow!("Не удалось создать ключ ADB"))?;
    let der = key
        .to_pkcs8_der()
        .map_err(|_| anyhow!("Не удалось сохранить ключ ADB"))?;
    let mut vault = vault.lock().map_err(|_| anyhow!("Хранилище недоступно"))?;
    if let Some(saved) = vault.android_key().cloned() {
        drop(vault);
        return decode_key(&saved);
    }
    vault.store_android_key(STANDARD.encode(der.as_bytes()).into())?;
    Ok(key)
}

fn decode_key(saved: &secrecy::SecretString) -> Result<PrivateKey> {
    let der = Zeroizing::new(
        STANDARD
            .decode(saved.expose_secret())
            .context("Ключ ADB повреждён")?,
    );
    PrivateKey::from_pkcs8_der(&der).map_err(|_| anyhow!("Ключ ADB повреждён"))
}

fn android_public_key(key: &PrivateKey) -> Result<Vec<u8>> {
    // Формат RSAPublicKey из AOSP. rr = R² mod n, R = 2^2048.
    let mut modulus = key.n_bytes();
    let exponent = key.e_bytes();
    ensure!(
        modulus.len() == 256 && exponent.len() <= 4 && key.n_bits_precision() == 2048,
        "Неверный размер ключа ADB"
    );
    let mut exp = [0; 4];
    exp[4 - exponent.len()..].copy_from_slice(&exponent);
    modulus.reverse();
    let montgomery = key.n_params().as_ref();
    let inverse = montgomery.mod_neg_inv().0 as u32;
    let mut public = Vec::with_capacity(524);
    public.extend_from_slice(&64u32.to_le_bytes());
    public.extend_from_slice(&inverse.to_le_bytes());
    public.extend_from_slice(&modulus);
    public.extend_from_slice(&montgomery.r2().to_le_bytes());
    public.extend_from_slice(&u32::from_be_bytes(exp).to_le_bytes());
    let mut public = STANDARD.encode(public).into_bytes();
    public.extend_from_slice(b" remote-nexus\0");
    Ok(public)
}

struct Packet {
    command: u32,
    first: u32,
    second: u32,
    data: Vec<u8>,
}

impl Packet {
    fn new(command: u32, first: u32, second: u32, data: Vec<u8>) -> Self {
        Self {
            command,
            first,
            second,
            data,
        }
    }

    fn header(&self, checksum: bool) -> [u8; HEADER] {
        let check = if checksum { sum(&self.data) } else { 0 };
        let mut header = [0; HEADER];
        for (word, value) in header.as_chunks_mut::<4>().0.iter_mut().zip([
            self.command,
            self.first,
            self.second,
            self.data.len() as u32,
            check,
            !self.command,
        ]) {
            word.copy_from_slice(&value.to_le_bytes());
        }
        header
    }
}

fn sum(data: &[u8]) -> u32 {
    data.iter().map(|&byte| u32::from(byte)).sum()
}

async fn read_packet(input: &mut UsbIn) -> Result<Packet> {
    let mut header = read_transfer(input, HEADER).await?;
    if header.is_empty() {
        // adbd может завершить предыдущую передачу нулевым USB-пакетом.
        header = read_transfer(input, HEADER).await?;
    }
    ensure!(header.len() == HEADER, "Неполный заголовок ADB");
    let word = |index: usize| u32::from_le_bytes(header[index..index + 4].try_into().unwrap());
    let command = word(0);
    let len = word(12) as usize;
    ensure!(
        word(20) == !command && len <= MAX_DATA,
        "Недопустимый заголовок ADB"
    );
    let mut data = Vec::new();
    if len != 0 {
        data = read_transfer(input, len).await?;
        ensure!(data.len() == len, "Неполные данные ADB");
        ensure!(
            word(16) == 0 || word(16) == sum(&data),
            "Контрольная сумма ADB не совпадает"
        );
    }
    Ok(Packet::new(command, word(4), word(8), data))
}

async fn read_transfer(input: &mut UsbIn, length: usize) -> Result<Vec<u8>> {
    let size = input.max_packet_size();
    input.submit(Buffer::new(length.div_ceil(size) * size));
    Ok(input
        .next_complete()
        .await
        .into_result()
        .context("Прервалось чтение по USB")?
        .into_vec())
}

async fn write_transfer(output: &mut UsbOut, data: &[u8]) -> Result<()> {
    let mut buffer = Buffer::new(data.len());
    buffer.extend_from_slice(data);
    output.submit(buffer);
    let completed = timeout(IO_TIMEOUT, output.next_complete())
        .await
        .context("Телефон перестал принимать данные по USB")?;
    completed.status.context("Прервалась запись по USB")?;
    ensure!(completed.actual_len == data.len(), "Неполная запись в USB");
    Ok(())
}

async fn send_packet(output: &mut UsbOut, packet: &Packet, checksum: bool) -> Result<()> {
    write_transfer(output, &packet.header(checksum)).await?;
    if !packet.data.is_empty() {
        write_transfer(output, &packet.data).await?;
        if packet.data.len().is_multiple_of(output.max_packet_size()) {
            write_transfer(output, &[]).await?;
        }
    }
    Ok(())
}

enum Request {
    Open(Packet, mpsc::Sender<Packet>),
    Send(Packet),
    Close(u32, u32),
}

pub struct Link {
    input: UsbIn,
    output: UsbOut,
    requests: mpsc::Receiver<Request>,
    checksum: bool,
}

impl Link {
    pub async fn run(mut self) -> Result<()> {
        let (send, mut incoming) = mpsc::channel(4);
        let receive = async {
            loop {
                let packet = read_packet(&mut self.input).await?;
                if send.send(packet).await.is_err() {
                    return Ok(());
                }
            }
        };
        let route = async {
            let mut channels = HashMap::<u32, mpsc::Sender<Packet>>::new();
            loop {
                tokio::select! {
                    request = self.requests.recv() => {
                        let packet = match request {
                            Some(Request::Open(packet, tx)) => {
                                channels.insert(packet.first, tx);
                                packet
                            }
                            Some(Request::Send(packet)) => packet,
                            Some(Request::Close(local, remote)) => {
                                if channels.remove(&local).is_none() || remote == 0 {
                                    continue;
                                }
                                Packet::new(CLSE, local, remote, Vec::new())
                            }
                            None => return Ok(()),
                        };
                        send_packet(&mut self.output, &packet, self.checksum).await?;
                    }
                    Some(packet) = incoming.recv() => {
                        if packet.command == CLSE {
                            if let Some(channel) = channels.remove(&packet.second) {
                                if packet.first != 0 {
                                    let close = Packet::new(CLSE, packet.second, packet.first, Vec::new());
                                    send_packet(&mut self.output, &close, self.checksum).await?;
                                }
                                let _ = channel.try_send(packet);
                            }
                        } else if let Some(channel) = channels.get(&packet.second) {
                            match channel.try_send(packet) {
                                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => bail!("Переполнен канал ADB"),
                            }
                        } else if packet.command == OKAY && packet.first != 0 {
                            let close = Packet::new(CLSE, packet.second, packet.first, Vec::new());
                            send_packet(&mut self.output, &close, self.checksum).await?;
                        }
                    }
                }
            }
        };
        tokio::select! { result = receive => result, result = route => result }
    }
}

pub struct Client {
    send: mpsc::Sender<Request>,
    next_id: u32,
    limit: usize,
}

impl Client {
    pub fn open<'a>(
        &mut self,
        service: &'a str,
    ) -> impl Future<Output = Result<Option<Stream>>> + Send + use<'a> {
        let id = self.next_id;
        self.next_id += 1;
        let (tx, rx) = mpsc::channel(4);
        let mut stream = Stream {
            id,
            remote: 0,
            send: self.send.clone(),
            rx,
            buffered: Cursor::new(Vec::new()),
            limit: self.limit,
        };
        async move {
            let mut data = service.as_bytes().to_vec();
            data.push(0);
            stream
                .send
                .send(Request::Open(Packet::new(OPEN, id, 0, data), tx))
                .await
                .map_err(|_| anyhow!("Сеанс ADB завершён"))?;
            let response = timeout(IO_TIMEOUT, stream.receive())
                .await
                .context("ADB не открыл канал вовремя")??;
            if response.command == CLSE && response.first == 0 {
                return Ok(None);
            }
            ensure!(
                response.command == OKAY && response.first != 0,
                "ADB не открыл канал"
            );
            stream.remote = response.first;
            Ok(Some(stream))
        }
    }
}

pub struct Stream {
    id: u32,
    remote: u32,
    send: mpsc::Sender<Request>,
    rx: mpsc::Receiver<Packet>,
    buffered: Cursor<Vec<u8>>,
    limit: usize,
}

impl Stream {
    // В потоке SSH телефон может прислать WRTE до ответа OKAY на нашу
    // передачу. Разрешаем чтение в это время, но не вторую запись.
    pub(super) async fn forward(&mut self, mut socket: tokio::net::TcpStream) -> Result<()> {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            time::{Instant, sleep_until},
        };
        let mut buffer = vec![0; self.limit.min(32 * 1024)];
        let mut ack_due = None;
        loop {
            tokio::select! {
                packet = self.receive() => {
                    let packet = packet?;
                    match packet.command {
                        WRTE => {
                            timeout(IO_TIMEOUT, socket.write_all(&packet.data)).await
                                .context("Клиент SSH не принимает данные")??;
                            self.send(OKAY, Vec::new()).await?;
                        }
                        OKAY if ack_due.is_some() => ack_due = None,
                        CLSE => return Ok(()),
                        _ => bail!("Неожиданный ответ в канале SSH"),
                    }
                }
                count = socket.read(&mut buffer), if ack_due.is_none() => {
                    let count = count?;
                    if count == 0 { return Ok(()) }
                    self.send(WRTE, buffer[..count].to_vec()).await?;
                    ack_due = Some(Instant::now() + IO_TIMEOUT);
                }
                () = async { if let Some(when) = ack_due { sleep_until(when).await } }, if ack_due.is_some() => {
                    bail!("Телефон не подтвердил данные SSH");
                }
            }
        }
    }

    async fn receive(&mut self) -> Result<Packet> {
        let packet = self.rx.recv().await.context("Канал ADB закрыт")?;
        ensure!(
            self.remote == 0 || packet.first == self.remote,
            "ADB прислал данные другого канала"
        );
        Ok(packet)
    }

    async fn send(&self, command: u32, data: Vec<u8>) -> Result<()> {
        self.send
            .send(Request::Send(Packet::new(
                command,
                self.id,
                self.remote,
                data,
            )))
            .await
            .map_err(|_| anyhow!("Сеанс ADB завершён"))
    }

    pub async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        for chunk in data.chunks(self.limit) {
            self.send(WRTE, chunk.to_vec()).await?;
            let packet = timeout(IO_TIMEOUT, self.receive())
                .await
                .context("Телефон не подтвердил запись ADB")??;
            ensure!(packet.command == OKAY, "Телефон закрыл канал записи ADB");
        }
        Ok(())
    }

    pub async fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        let packet = self.receive().await?;
        match packet.command {
            WRTE => {
                self.send(OKAY, Vec::new()).await?;
                Ok(Some(packet.data))
            }
            CLSE => Ok(None),
            _ => bail!("Неожиданные данные канала ADB"),
        }
    }

    pub async fn read_exact(&mut self, mut output: &mut [u8]) -> Result<()> {
        while !output.is_empty() {
            let start = self.buffered.position() as usize;
            let pending = &self.buffered.get_ref()[start..];
            let count = pending.len().min(output.len());
            if count == 0 {
                self.buffered =
                    Cursor::new(self.read_chunk().await?.context("Канал ADB завершён")?);
            } else {
                output[..count].copy_from_slice(&pending[..count]);
                self.buffered.set_position((start + count) as u64);
                output = &mut output[count..];
            }
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.send.try_send(Request::Close(self.id, self.remote));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_identity_survives_unlocking_the_vault() {
        use crate::config::vault::UnlockedVault;
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.enc");
        let password = "пароль для тестового хранилища".to_owned().into();
        let initial = {
            let vault = Arc::new(Mutex::new(UnlockedVault::create(&path, &password).unwrap()));
            let key = load_key(&vault).unwrap();
            android_public_key(&key).unwrap()
        };
        let vault = Arc::new(Mutex::new(UnlockedVault::open(&path, &password).unwrap()));
        let key = load_key(&vault).unwrap();
        assert_eq!(android_public_key(&key).unwrap(), initial);
        let encoded = initial.split(|&byte| byte == b' ').next().unwrap();
        let public = STANDARD.decode(encoded).unwrap();
        assert_eq!(public.len(), 524);
        assert_eq!(&public[..4], &64u32.to_le_bytes());
        assert_eq!(&public[520..], &65537u32.to_le_bytes());
    }

    #[tokio::test]
    async fn termux_forward_accepts_data_before_usb_ack() -> Result<()> {
        use crate::android::{forward::Forward, transport};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpStream,
        };
        use tokio_util::sync::CancellationToken;

        let (send, mut requests) = mpsc::channel(16);
        let mut client = transport::Client::Usb(Client {
            send,
            next_id: 21,
            limit: 4096,
        });
        let mut forward = Forward::default();
        let access = CancellationToken::new();
        let port = forward.start(&mut client, access.clone()).await?;
        timeout(IO_TIMEOUT, async {
            let mut socket = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
            forward.serve(&mut client).await;
            let Some(Request::Open(open, incoming)) = requests.recv().await else {
                bail!("Канал SSH не открыт");
            };
            assert_eq!(open.data, b"tcp:8022\0");
            assert_eq!(open.first, 21);
            incoming.send(Packet::new(OKAY, 7, 21, vec![])).await.unwrap();
            socket.write_all(b"a").await?;
            let Some(Request::Send(write)) = requests.recv().await else {
                bail!("Нет запроса на запись");
            };
            assert_eq!(write.command, WRTE);
            assert_eq!(write.data, b"a");
            incoming.send(Packet::new(WRTE, 7, 21, b"reply".to_vec())).await.unwrap();
            let mut response = [0; 5];
            socket.read_exact(&mut response).await?;
            assert_eq!(&response, b"reply");
            assert!(matches!(requests.recv().await, Some(Request::Send(packet)) if packet.command == OKAY));
            incoming.send(Packet::new(OKAY, 7, 21, vec![])).await.unwrap();
            socket.write_all(b"x").await?;
            assert!(matches!(requests.recv().await, Some(Request::Send(packet)) if packet.command == WRTE && packet.data == b"x"));
            access.cancel();
            assert!(matches!(requests.recv().await, Some(Request::Close(21, 7))));
            Ok::<_, anyhow::Error>(())
        }).await?
    }

    #[tokio::test]
    async fn stream_reassembles_data_split_across_usb_packets() {
        let (send, mut requests) = mpsc::channel(16);
        let mut client = Client {
            send,
            next_id: 1,
            limit: 4096,
        };
        let application = async {
            let mut stream = client
                .open("localabstract:scrcpy_00000001")
                .await
                .unwrap()
                .unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).await.unwrap();
            assert_eq!(&header, b"h264");
            let mut body = [0; 2];
            stream.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"ab");
        };
        let phone = async {
            let Some(Request::Open(open, incoming)) = requests.recv().await else {
                panic!("Клиент не открыл канал ADB");
            };
            assert_eq!(open.command, OPEN);
            let id = open.first;
            incoming
                .send(Packet::new(OKAY, 7, id, Vec::new()))
                .await
                .unwrap();
            for part in [b"h2".as_slice(), b"64ab".as_slice()] {
                incoming
                    .send(Packet::new(WRTE, 7, id, part.to_vec()))
                    .await
                    .unwrap();
                let Some(Request::Send(ack)) = requests.recv().await else {
                    panic!("Клиент не подтвердил пакет ADB");
                };
                assert_eq!((ack.command, ack.first, ack.second), (OKAY, id, 7));
            }
            assert!(matches!(requests.recv().await, Some(Request::Close(local, 7)) if local == id));
        };
        timeout(IO_TIMEOUT, async {
            tokio::join!(application, phone);
        })
        .await
        .unwrap();
    }
}
