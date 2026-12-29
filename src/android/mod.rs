mod adb;
pub(crate) mod bridge;
pub mod control;
pub(crate) mod exchange;
mod forward;
mod transport;
mod video;
pub mod wireless;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use eframe::egui::{self, ColorImage};
use tokio::{
    runtime::Handle,
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::config::vault::SharedVault;

pub use adb::devices;
pub use transport::Target;

pub const THIRD_PARTY_LICENSE: &str = include_str!("../../assets/scrcpy-LICENSE.txt");
pub const DECODER_LICENSE: &str = include_str!("../../assets/openh264-LICENSE.txt");
pub const WIFI_LICENSES: &str = concat!(
    "libadb\n",
    include_str!("../../assets/libadb-LICENSE.txt"),
    "\nmdns-sd\n",
    include_str!("../../assets/mdns-sd-LICENSE.txt"),
);
const SERVER: &[u8] = include_bytes!("../../assets/scrcpy-server-v3.3.4.jar");
const VERSION: &str = "3.3.4";
const SIZE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone)]
pub enum Phase {
    Connecting,
    Authorizing,
    Starting,
    Streaming,
    Recovering,
    Reconnecting,
    Ended(String),
}

pub struct Session {
    agent: mpsc::Sender<bridge::Job>,
    mcp_text: mpsc::Sender<bridge::TextJob>,
    visible: Arc<AtomicBool>,
    pub phase: watch::Receiver<Phase>,
    pub frame: Arc<Mutex<Option<ColorImage>>>,
    pub input: mpsc::Sender<Vec<u8>>,
    pub display_power: watch::Sender<Option<bool>>,
    pub cancel: CancellationToken,
    pub task: JoinHandle<()>,
}

impl Session {
    pub fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }
}

struct Commands {
    jobs: mpsc::Receiver<bridge::Job>,
    mcp_text: mpsc::Receiver<bridge::TextJob>,
    input: mpsc::Receiver<Vec<u8>>,
    display_power: watch::Receiver<Option<bool>>,
}

struct Output {
    visible: Arc<AtomicBool>,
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

fn start_with<T>(
    ctx: egui::Context,
    spawn: impl FnOnce(Commands, Arc<Output>, CancellationToken) -> (JoinHandle<()>, T),
) -> (Session, T) {
    let (status, phase) = watch::channel(Phase::Connecting);
    let frame = Arc::new(Mutex::new(None));
    let (input, input_rx) = mpsc::channel(64);
    let (agent, jobs) = mpsc::channel(2);
    let (mcp_text, text_rx) = mpsc::channel(1);
    let (display_power, display_power_rx) = watch::channel(None);
    let commands = Commands {
        jobs,
        mcp_text: text_rx,
        input: input_rx,
        display_power: display_power_rx,
    };
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let output = Arc::new(Output {
        ctx,
        status,
        frame: frame.clone(),
        visible: Arc::new(AtomicBool::new(false)),
    });
    let visible = output.visible.clone();
    let (task, result) = spawn(commands, output, stop);
    let session = Session {
        agent,
        mcp_text,
        phase,
        frame,
        input,
        display_power,
        cancel,
        visible,
        task,
    };
    (session, result)
}

pub fn start(runtime: &Handle, ctx: egui::Context, target: Target, vault: SharedVault) -> Session {
    let (session, ()) = start_with(ctx, |commands, output, stop| {
        let task = runtime.spawn(async move {
            let result = run(target, vault, &output, commands, &stop).await;
            let message = if stop.is_cancelled() {
                "Телефон отключён".to_owned()
            } else {
                match result {
                    Ok(()) => "Трансляция завершена".to_owned(),
                    Err(error) => {
                        tracing::warn!(причина = %format_args!("{error:#}"), "Сеанс Android завершился");
                        error.to_string()
                    }
                }
            };
            output.publish(Phase::Ended(message));
        });
        (task, ())
    });
    session
}

#[cfg(test)]
pub(crate) fn test_session() -> (Session, mpsc::Receiver<Vec<u8>>) {
    start_with(egui::Context::default(), |commands, output, stop| {
        output.publish(Phase::Streaming);
        let task = tokio::spawn(async move {
            stop.cancelled().await;
            output.publish(Phase::Ended("Отключён".to_owned()));
        });
        (task, commands.input)
    })
}

async fn run(
    mut target: Target,
    vault: SharedVault,
    output: &Arc<Output>,
    mut commands: Commands,
    cancel: &CancellationToken,
) -> Result<()> {
    let wifi = target.wifi();
    let mut retried = false;
    loop {
        let (mut client, link) = tokio::select! {
            result = target.clone().connect(vault.clone(), output) => result?,
            () = cancel.cancelled() => return Ok(()),
        };
        output.publish(Phase::Starting);
        let session = stream_profiles(&mut client, output, &mut commands, cancel, wifi);
        tokio::pin!(session);
        let result = tokio::select! {
            biased;
            result = link => result,
            result = &mut session => return result,
        };
        let was_live = matches!(
            *output.status.borrow(),
            Phase::Streaming | Phase::Recovering
        );
        if !wifi || retried || !was_live || cancel.is_cancelled() {
            return result;
        }
        // Дожидаемся старого декодера перед обновлением состояния сеанса.
        if timeout(Duration::from_secs(2), &mut session).await.is_err() {
            return result;
        }
        retried = true;
        if let Target::Wifi { address, .. } = &mut target {
            *address = None;
        }
        tracing::info!("Переподключаю Android после обрыва Wi‑Fi");
        output.publish(Phase::Reconnecting);
        tokio::select! {
            () = sleep(Duration::from_secs(1)) => {}
            () = cancel.cancelled() => return Ok(()),
        }
    }
}

async fn stream_profiles(
    client: &mut transport::Client,
    output: &Arc<Output>,
    commands: &mut Commands,
    cancel: &CancellationToken,
    wifi: bool,
) -> Result<()> {
    let mut previous = None;
    for profile in video::profiles(wifi) {
        while commands.input.try_recv().is_ok() {}
        while commands.mcp_text.try_recv().is_ok() {}
        while commands.jobs.try_recv().is_ok() {}
        let error = match try_profile(client, output, commands, cancel, profile).await {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        match error.downcast_ref::<video::VideoError>() {
            Some(video::VideoError::NoSoftwareEncoder) => return Err(previous.unwrap_or(error)),
            Some(_) if profile.encoder != video::Encoder::Software && !cancel.is_cancelled() => {
                tracing::info!(причина = %format_args!("{error:#}"), "Перезапускаю видео Android в режиме совместимости");
                previous = Some(error);
                output.publish(Phase::Recovering);
            }
            _ => return Err(error),
        }
    }
    Ok(())
}

async fn try_profile(
    client: &mut transport::Client,
    output: &Arc<Output>,
    commands: &mut Commands,
    cancel: &CancellationToken,
    profile: video::Profile,
) -> Result<()> {
    let mut random = [0; 4];
    getrandom::fill(&mut random)
        .map_err(|_| anyhow!("Не удалось создать идентификатор сеанса Android"))?;
    let id = u32::from_le_bytes(random) & 0x7fff_ffff;
    let name = format!("/data/local/tmp/remote-nexus-{id:08x}.jar");
    let result = tokio::select! {
        () = cancel.cancelled() => Ok(()),
        result = mirror(client, output, commands, id, &name, profile) => result,
    };
    // Удаляем свой файл по точному имени, если запуск прервался до штатной очистки.
    let _ = timeout(Duration::from_millis(1200), async {
        if let Some(mut cleanup) = client.open(&format!("shell:rm -f {name}")).await? {
            while cleanup.read_chunk().await?.is_some() {}
        }
        Ok::<(), anyhow::Error>(())
    })
    .await;
    result
}

async fn mirror(
    client: &mut transport::Client,
    output: &Arc<Output>,
    commands: &mut Commands,
    id: u32,
    name: &str,
    profile: video::Profile,
) -> Result<()> {
    timeout(Duration::from_secs(15), upload(client, name))
        .await
        .context("Не удалось вовремя передать компонент Android")??;
    let mut codec_options = String::new();
    if profile.encoder != video::Encoder::Default {
        // AVC Baseline, уровень 3.1 и ключевой кадр раз в секунду.
        codec_options
            .push_str(" video_codec_options=profile:int=1,level:int=512,i-frame-interval:int=1");
    }
    if profile.encoder == video::Encoder::Software {
        let encoder = software_encoder(client, name).await?;
        tracing::info!(
            кодировщик = encoder,
            "Запускаю программный кодировщик Android"
        );
        codec_options.push_str(" video_encoder=");
        codec_options.push_str(encoder);
    }
    let power_on = *commands.display_power.borrow() != Some(false);
    let command = format!(
        "shell:CLASSPATH={name} app_process / com.genymobile.scrcpy.Server {VERSION} scid={id:08x} log_level=warn tunnel_forward=true audio=false video_codec=h264 max_size={} max_fps={} video_bit_rate={} control=true clipboard_autosync=false send_device_meta=false cleanup=true power_on={power_on}{codec_options}",
        profile.size, profile.fps, profile.bit_rate,
    );
    let mut shell = client
        .open(&command)
        .await?
        .context("Android не запустил компонент захвата")?;
    let address = format!("localabstract:scrcpy_{id:08x}");
    let (video, control) = tokio::select! {
        result = timeout(SIZE_TIMEOUT, sockets(client, &address)) => result.context("Android не открыл каналы экрана и управления")??,
        result = supervise(&mut shell) => return result,
    };
    let (packets, input) = mpsc::channel(2);
    let (reset, resets) = mpsc::channel(1);
    let display = output.clone();
    let mut decoder =
        tokio::task::spawn_blocking(move || video::decode(input, reset, &display, profile));
    let result = tokio::select! {
        result = &mut decoder => return result.context("Декодер Android завершился")?,
        result = video::read(video, packets, profile) => result,
        result = video::control(control, &mut commands.input, &mut commands.mcp_text, &mut commands.display_power, resets, output) => result,
        () = bridge::serve(client, &mut commands.jobs, &output.status) => return Ok(()),
        result = supervise(&mut shell) => result,
    };
    decoder.await.context("Декодер Android завершился")??;
    result
}

async fn supervise(shell: &mut transport::Stream) -> Result<()> {
    while shell.read_chunk().await?.is_some() {}
    Err(video::VideoError::CaptureStopped.into())
}

async fn software_encoder(client: &mut transport::Client, name: &str) -> Result<&'static str> {
    let command = format!(
        "shell:CLASSPATH={name} app_process / com.genymobile.scrcpy.Server {VERSION} list_encoders=true cleanup=false"
    );
    let encoder = timeout(Duration::from_secs(5), async {
        let mut output = Vec::new();
        if let Some(mut stream) = client.open(&command).await? {
            while let Some(chunk) = stream.read_chunk().await? {
                if output.len() + chunk.len() > 16 * 1024 {
                    return Ok::<_, anyhow::Error>(None);
                }
                output.extend(chunk);
            }
        }
        Ok(choose_software_encoder(&String::from_utf8_lossy(&output)))
    })
    .await
    .context(video::VideoError::NoSoftwareEncoder)??;
    encoder.context(video::VideoError::NoSoftwareEncoder)
}

fn choose_software_encoder(output: &str) -> Option<&'static str> {
    ["c2.android.avc.encoder", "OMX.google.h264.encoder"]
        .into_iter()
        .find(|&encoder| {
            output.lines().any(|line| {
                let mut arguments = line.split_ascii_whitespace();
                arguments.any(|arg| arg == "--video-codec=h264")
                    && arguments.any(|arg| arg.strip_prefix("--video-encoder=") == Some(encoder))
            })
        })
}

async fn upload(client: &mut transport::Client, name: &str) -> Result<()> {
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

async fn sockets(
    client: &mut transport::Client,
    address: &str,
) -> Result<(transport::Stream, transport::Stream)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sessions_do_not_share_frames_input_or_cancellation() {
        let (first, mut first_input) = test_session();
        let (second, mut second_input) = test_session();
        first.set_visible(true);
        assert!(!second.visible.load(Ordering::Relaxed));
        first.input.try_send(vec![1]).unwrap();
        second.input.try_send(vec![2]).unwrap();
        assert_eq!(first_input.recv().await, Some(vec![1]));
        assert_eq!(second_input.recv().await, Some(vec![2]));
        assert!(!Arc::ptr_eq(&first.frame, &second.frame));
        first.cancel.cancel();
        first.task.await.unwrap();
        assert!(!second.cancel.is_cancelled());
        assert!(matches!(*second.phase.borrow(), Phase::Streaming));
        second.cancel.cancel();
        second.task.await.unwrap();
    }

    #[test]
    fn chooses_a_listed_software_avc_encoder() {
        let list = "[server] INFO: List of video encoders:\n    --video-codec=h264 --video-encoder=c2.vendor.avc.encoder (hw)\n    --video-codec=h264 --video-encoder=c2.android.avc.encoder (sw)\n";
        assert_eq!(
            choose_software_encoder(list),
            Some("c2.android.avc.encoder")
        );
        assert_eq!(
            choose_software_encoder("--video-codec=h265 --video-encoder=c2.android.avc.encoder"),
            None
        );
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
