mod adb;
pub mod control;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use eframe::egui::{self, ColorImage};
use openh264::{decoder::Decoder, formats::YUVSource};
use tokio::{
    runtime::Handle,
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::config::vault::SharedVault;

pub use adb::devices;

pub const THIRD_PARTY_LICENSE: &str = include_str!("../../assets/scrcpy-LICENSE.txt");
pub const DECODER_LICENSE: &str = include_str!("../../assets/openh264-LICENSE.txt");
const SERVER: &[u8] = include_bytes!("../../assets/scrcpy-server-v3.3.4.jar");
const VERSION: &str = "3.3.4";
const MAX_PACKET: usize = 4 * 1024 * 1024;
const MAX_SIZE: usize = 1280;
const SIZE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone)]
pub enum Phase {
    Connecting,
    Authorizing,
    Starting,
    Streaming,
    Ended(String),
}

pub struct Session {
    pub phase: watch::Receiver<Phase>,
    pub frame: Arc<Mutex<Option<ColorImage>>>,
    pub input: mpsc::Sender<Vec<u8>>,
    pub cancel: CancellationToken,
    pub task: JoinHandle<()>,
}

struct Output {
    ctx: egui::Context,
    status: watch::Sender<Phase>,
    frame: Arc<Mutex<Option<ColorImage>>>,
}

impl Output {
    fn publish(&self, phase: Phase) {
        if self.status.send_if_modified(|current| {
            if matches!(current, Phase::Ended(_)) {
                return false;
            }
            *current = phase;
            true
        }) {
            self.ctx.request_repaint();
        }
    }
}

pub fn start(
    runtime: &Handle,
    ctx: egui::Context,
    device: nusb::DeviceInfo,
    vault: SharedVault,
) -> Session {
    let (status, phase) = watch::channel(Phase::Connecting);
    let frame = Arc::new(Mutex::new(None));
    let (input, commands) = mpsc::channel(64);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let output = Arc::new(Output {
        ctx,
        status,
        frame: frame.clone(),
    });
    let task = runtime.spawn(async move {
        let result = run(device, vault, &output, commands, &stop).await;
        let message = if stop.is_cancelled() {
            "Телефон отключён".to_owned()
        } else {
            match result {
                Ok(()) => "Трансляция завершена".to_owned(),
                Err(error) => {
                    tracing::warn!(причина = %error, "Сеанс Android завершился");
                    error.to_string()
                }
            }
        };
        output.publish(Phase::Ended(message));
    });
    Session {
        phase,
        frame,
        input,
        cancel,
        task,
    }
}

async fn run(
    device: nusb::DeviceInfo,
    vault: SharedVault,
    output: &Arc<Output>,
    commands: mpsc::Receiver<Vec<u8>>,
    cancel: &CancellationToken,
) -> Result<()> {
    let connect = async {
        let key = tokio::task::spawn_blocking(move || adb::load_key(&vault))
            .await
            .context("Не удалось подготовить ключ Android")??;
        adb::connect(&device, &key, || output.publish(Phase::Authorizing)).await
    };
    let (mut client, link) = tokio::select! {
        result = connect => result?,
        () = cancel.cancelled() => return Ok(()),
    };
    output.publish(Phase::Starting);
    let mut random = [0; 4];
    getrandom::fill(&mut random)
        .map_err(|_| anyhow!("Не удалось создать идентификатор сеанса Android"))?;
    let id = u32::from_le_bytes(random) & 0x7fff_ffff;
    let name = format!("/data/local/tmp/remote-nexus-{id:08x}.jar");
    let session = async {
        let result = tokio::select! {
            () = cancel.cancelled() => Ok(()),
            result = mirror(&mut client, output, commands, id, &name) => result,
        };
        // После закрытия видео и управления scrcpy завершает сеанс. Удаляем также
        // свой файл по точному имени, если запуск прервался до штатной очистки.
        let _ = timeout(Duration::from_millis(1200), async {
            if let Some(mut cleanup) = client.open(&format!("shell:rm -f {name}")).await? {
                while cleanup.read_chunk().await?.is_some() {}
            }
            Ok::<(), anyhow::Error>(())
        })
        .await;
        result
    };
    tokio::select! {
        result = session => result,
        result = link.run() => result,
    }
}

async fn mirror(
    client: &mut adb::Client,
    output: &Arc<Output>,
    mut commands: mpsc::Receiver<Vec<u8>>,
    id: u32,
    name: &str,
) -> Result<()> {
    timeout(Duration::from_secs(15), upload(client, name))
        .await
        .context("Не удалось вовремя передать компонент Android")??;
    let command = format!(
        "shell:CLASSPATH={name} app_process / com.genymobile.scrcpy.Server {VERSION} scid={id:08x} log_level=warn tunnel_forward=true audio=false video_codec=h264 max_size={MAX_SIZE} max_fps=30 video_bit_rate=4000000 control=true clipboard_autosync=false send_device_meta=false cleanup=true"
    );
    let mut shell = client
        .open(&command)
        .await?
        .context("Android не запустил компонент захвата")?;
    let supervise = async {
        while shell.read_chunk().await?.is_some() {}
        bail!(
            "Android завершил захват. Проверьте, что экран телефона разблокирован и управление через USB разрешено"
        )
    };
    let stream = async {
        let address = format!("localabstract:scrcpy_{id:08x}");
        let (video, mut control) = timeout(SIZE_TIMEOUT, sockets(client, &address))
            .await
            .context("Android не открыл каналы экрана и управления")??;
        let (packets, input) = mpsc::channel(2);
        let display = output.clone();
        let decoding = tokio::task::spawn_blocking(move || decode(input, &display));
        let read = video_packets(video, packets);
        let write = async {
            while let Some(bytes) = commands.recv().await {
                control.write_all(&bytes).await?;
            }
            Ok(())
        };
        tokio::select! {
            result = read => result,
            result = write => result,
            result = decoding => result.context("Декодер Android завершился")?,
        }
    };
    tokio::select! { result = supervise => result, result = stream => result }
}

async fn upload(client: &mut adb::Client, name: &str) -> Result<()> {
    let mut sync = client
        .open("sync:")
        .await?
        .context("На телефоне недоступна передача по ADB")?;
    // Классический протокол sync WRITE. Размер каждого блока не превышает 64 КиБ.
    let destination = format!("{name},{}", 0o100644);
    sync.write_all(&sync_record(b"SEND", destination.as_bytes()))
        .await?;
    for chunk in SERVER.chunks(64 * 1024) {
        sync.write_all(&sync_record(b"DATA", chunk)).await?;
    }
    let timestamp = time::OffsetDateTime::now_utc().unix_timestamp() as u32;
    let mut done = *b"DONE\0\0\0\0";
    done[4..].copy_from_slice(&timestamp.to_le_bytes());
    sync.write_all(&done).await?;
    let mut response = [0; 8];
    sync.read_exact(&mut response).await?;
    ensure!(
        &response[..4] == b"OKAY",
        "Телефон не принял компонент захвата"
    );
    Ok(())
}

fn sync_record(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(8 + data.len());
    record.extend_from_slice(kind);
    record.extend_from_slice(&(data.len() as u32).to_le_bytes());
    record.extend_from_slice(data);
    record
}

async fn sockets(client: &mut adb::Client, address: &str) -> Result<(adb::Stream, adb::Stream)> {
    let mut video = loop {
        if let Some(video) = client.open(address).await? {
            break video;
        }
        sleep(Duration::from_millis(120)).await;
    };
    let mut ready = [0xff];
    video.read_exact(&mut ready).await?;
    ensure!(ready == [0], "Телефон не подтвердил запуск потока");
    let control = client
        .open(address)
        .await?
        .context("Телефон отклонил канал управления")?;
    Ok((video, control))
}

struct VideoPacket {
    config: bool,
    payload: Vec<u8>,
}

fn packet_size(header: &[u8; 12]) -> Result<usize> {
    let size = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
    ensure!(
        (1..=MAX_PACKET).contains(&size),
        "Недопустимый размер кадра Android"
    );
    Ok(size)
}

async fn video_packets(mut video: adb::Stream, packets: mpsc::Sender<VideoPacket>) -> Result<()> {
    let mut codec = [0; 4];
    let mut dimensions = [0; 8];
    timeout(SIZE_TIMEOUT, video.read_exact(&mut codec))
        .await
        .context("Android не начал видеопоток")??;
    ensure!(&codec == b"h264", "Android не запустил кодировщик H.264");
    timeout(SIZE_TIMEOUT, video.read_exact(&mut dimensions))
        .await
        .context("Поток Android не прислал размер экрана")??;
    ensure!(
        dimensions
            .as_chunks::<4>()
            .0
            .iter()
            .all(|value| (1..=MAX_SIZE as u32).contains(&u32::from_be_bytes(*value))),
        "Недопустимое разрешение экрана Android"
    );
    loop {
        let mut header = [0; 12];
        video.read_exact(&mut header).await?;
        let mut payload = vec![0; packet_size(&header)?];
        timeout(SIZE_TIMEOUT, video.read_exact(&mut payload))
            .await
            .context("Прервалась передача кадра Android")??;
        let config = header[0] & 0x80 != 0;
        packets
            .send(VideoPacket { config, payload })
            .await
            .context("Декодер Android остановлен")?;
    }
}

fn decode(mut packets: mpsc::Receiver<VideoPacket>, output: &Output) -> Result<()> {
    let mut decoder = Decoder::new().context("Не удалось запустить декодер H.264")?;
    let mut rgb = Vec::new();
    let mut config = Vec::new();
    let mut first = true;
    let mut errors = 0;
    while let Some(packet) = packets.blocking_recv() {
        if packet.config {
            ensure!(
                config.len() + packet.payload.len() <= MAX_PACKET,
                "Недопустимая конфигурация видеопотока Android"
            );
            config.extend_from_slice(&packet.payload);
            continue;
        }
        let payload = if config.is_empty() {
            packet.payload
        } else {
            config.extend_from_slice(&packet.payload);
            std::mem::take(&mut config)
        };
        let frame = match decoder.decode(&payload) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(error) => {
                errors += 1;
                if errors >= 8 {
                    return Err(error).context("Не удалось декодировать видеопоток Android");
                }
                continue;
            }
        };
        errors = 0;
        let (width, height) = frame.dimensions();
        ensure!(
            (1..=MAX_SIZE).contains(&width) && (1..=MAX_SIZE).contains(&height),
            "Недопустимое разрешение кадра Android"
        );
        rgb.resize(width * height * 3, 0);
        frame.write_rgb8(&mut rgb);
        let image = ColorImage::from_rgb([width, height], &rgb);
        if let Ok(mut latest) = output.frame.lock() {
            *latest = Some(image);
        }
        if std::mem::take(&mut first) {
            output.publish(Phase::Streaming);
        } else {
            output.ctx.request_repaint();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_size_is_bounded_before_allocating() {
        let mut header = [0; 12];
        assert!(packet_size(&header).is_err());
        header[8..].copy_from_slice(&300u32.to_be_bytes());
        assert_eq!(packet_size(&header).unwrap(), 300);
        header[8..].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(packet_size(&header).is_err());
    }

    #[test]
    fn decoder_publishes_latest_frame_after_rotation() {
        use openh264::{
            encoder::Encoder,
            formats::{RgbSliceU8, YUVBuffer},
        };

        let (status, phase) = watch::channel(Phase::Starting);
        let output = Output {
            ctx: egui::Context::default(),
            status,
            frame: Arc::new(Mutex::new(None)),
        };
        let (tx, rx) = mpsc::channel(2);
        for dimensions in [(64, 128), (128, 64)] {
            let mut encoder = Encoder::new().unwrap();
            let rgb = vec![127; dimensions.0 * dimensions.1 * 3];
            let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, dimensions));
            let payload = encoder.encode(&yuv).unwrap().to_vec();
            tx.blocking_send(VideoPacket {
                config: false,
                payload,
            })
            .unwrap();
        }
        drop(tx);
        decode(rx, &output).unwrap();
        assert!(matches!(*phase.borrow(), Phase::Streaming));
        assert_eq!(
            output.frame.lock().unwrap().as_ref().unwrap().resolution(),
            [128, 64]
        );
        output.publish(Phase::Ended("Отключено".to_owned()));
        output.publish(Phase::Streaming);
        assert!(matches!(*phase.borrow(), Phase::Ended(_)));
    }

    #[test]
    fn official_server_digest_matches_pinned_release() {
        use sha2::{Digest, Sha256};
        assert_eq!(
            Sha256::digest(SERVER)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
            "8588238c9a5a00aa542906b6ec7e6d5541d9ffb9b5d0f6e1bc0e365e2303079e"
        );
    }
}
