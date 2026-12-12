mod native;

use std::{
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc as sync,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use eframe::egui;
use quinn::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{DESKTOP_STREAM, HostEvent, HostState, lock_vault};

const MESSAGE: u8 = 1;
const PICTURE: u8 = 2;
const PASTE: u8 = 3;
const PASTE_PNG: u8 = 4;
const MAX_PNG: usize = 16 * 1024 * 1024;
const MAX_FRAME: usize = 4 * 1024 * 1024;
const MAX_MESSAGE: usize = 8192;
pub const MAX_PASTE: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Serialize, Deserialize)]
pub struct Display {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Serialize, Deserialize)]
pub enum Notice {
    Ready {
        displays: Vec<Display>,
        control: bool,
        #[serde(default)]
        clipboard: bool,
        #[serde(default)]
        clipboard_png: bool,
    },
    #[serde(skip)]
    PasteError,
    Status(String),
    End(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Serialize, Deserialize)]
pub enum Command {
    Select(u16),
    Control(bool),
    Move {
        display: u16,
        x: u16,
        y: u16,
    },
    Button {
        display: u16,
        x: u16,
        y: u16,
        button: Button,
        down: bool,
    },
    Scroll {
        display: u16,
        x: u16,
        y: u16,
        horizontal: i16,
        vertical: i16,
    },
    Key {
        code: u16,
        extended: bool,
        down: bool,
    },
    Text(String),
    #[serde(skip)]
    Paste {
        text: String,
        clipboard: bool,
    },
    #[serde(skip)]
    EncodeImage(Arc<egui::ColorImage>),
    #[serde(skip)]
    PastePng(Vec<u8>),
    Release,
}

pub struct Frame {
    pub display: u16,
    pub image: egui::ColorImage,
}

pub enum Picture {
    Frame(Frame),
    Paused(String),
}

pub struct Viewer {
    commands: mpsc::Sender<Command>,
    pub notices: sync::Receiver<Notice>,
    picture: Arc<Mutex<Option<Picture>>>,
    visible: Arc<AtomicBool>,
    stop: CancellationToken,
}

impl Viewer {
    #[cfg(test)]
    pub(crate) fn for_input_test() -> (Self, mpsc::Receiver<Command>) {
        let (commands, receiver) = mpsc::channel(16);
        (
            Self {
                commands,
                notices: sync::channel().1,
                picture: Arc::new(Mutex::new(None)),
                visible: Arc::new(AtomicBool::new(true)),
                stop: CancellationToken::new(),
            },
            receiver,
        )
    }

    pub fn start(link: Connection, runtime: &tokio::runtime::Handle, ctx: egui::Context) -> Self {
        let stop = CancellationToken::new();
        let cancel = stop.clone();
        let picture = Arc::new(Mutex::new(None));
        let latest = picture.clone();
        let visible = Arc::new(AtomicBool::new(true));
        let repaint = visible.clone();
        let (commands, mut incoming) = mpsc::channel(128);
        let (notices, receiver) = sync::channel();
        runtime.spawn(async move {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                result = view(link, &mut incoming, &notices, &latest, &repaint, &ctx) => result,
            };
            if let Err(error) = result {
                let _ = notices.send(Notice::End(error.to_string()));
                ctx.request_repaint();
            }
        });
        Self {
            commands,
            notices: receiver,
            picture,
            visible,
            stop,
        }
    }

    pub fn take_picture(&self) -> Option<Picture> {
        self.picture.try_lock().ok()?.take()
    }

    pub fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Relaxed);
    }

    pub fn send(&self, command: Command) -> bool {
        match self.commands.try_send(command) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(Command::Move { .. })) => true,
            Err(_) => {
                self.stop.cancel();
                false
            }
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn view(
    link: Connection,
    commands: &mut mpsc::Receiver<Command>,
    notices: &sync::Sender<Notice>,
    picture: &Mutex<Option<Picture>>,
    visible: &AtomicBool,
    gui: &egui::Context,
) -> Result<()> {
    let (mut output, mut input) = timeout(TIMEOUT, link.open_bi())
        .await
        .context("Не удалось открыть поток рабочего стола")??;
    output.write_all(&[DESKTOP_STREAM]).await?;
    let send = async {
        while let Some(command) = commands.recv().await {
            match command {
                Command::EncodeImage(image) => {
                    match tokio::task::spawn_blocking(move || encode_png(&image)).await? {
                        Ok(bytes) => write_packet(&mut output, PASTE_PNG, &bytes).await?,
                        Err(_) => {
                            let _ = notices.send(Notice::PasteError);
                            gui.request_repaint();
                        }
                    }
                }
                Command::Paste { text, clipboard } => {
                    if clipboard {
                        write_packet(&mut output, PASTE, text.as_bytes()).await?;
                    } else {
                        let mut remaining = text.as_str();
                        while !remaining.is_empty() {
                            let end = remaining.floor_char_boundary(remaining.len().min(1200));
                            let (chunk, rest) = remaining.split_at(end);
                            write_json(&mut output, &Command::Text(chunk.to_owned())).await?;
                            remaining = rest;
                        }
                    }
                }
                command => write_json(&mut output, &command).await?,
            }
        }
        output.finish()?;
        Ok::<_, anyhow::Error>(())
    };
    let receive = async {
        loop {
            let (kind, bytes) = packet(&mut input, MAX_FRAME)
                .await
                .context("Поток рабочего стола завершён")?;
            let update = match kind {
                MESSAGE => {
                    ensure!(
                        bytes.len() <= MAX_MESSAGE,
                        "Сообщение рабочего стола слишком велико"
                    );
                    let notice: Notice = serde_json::from_slice(&bytes)?;
                    match notice {
                        Notice::Status(text) => Picture::Paused(text),
                        notice => {
                            let terminal = matches!(notice, Notice::End(_));
                            let _ = notices.send(notice);
                            gui.request_repaint();
                            if terminal {
                                return Ok(());
                            }
                            continue;
                        }
                    }
                }
                PICTURE => match tokio::task::spawn_blocking(move || decode(bytes)).await? {
                    Ok(frame) => Picture::Frame(frame),
                    Err(error) => {
                        tracing::debug!(причина = %error, "Кадр рабочего стола пропущен");
                        continue;
                    }
                },
                _ => bail!("Неизвестное сообщение рабочего стола"),
            };
            if let Ok(mut latest) = picture.lock() {
                *latest = Some(update);
            }
            if visible.load(Ordering::Relaxed) {
                gui.request_repaint();
            }
        }
    };
    tokio::select! { result = send => result, result = receive => result }
}

fn valid_dimensions(width: u32, height: u32) -> bool {
    (1..=8192).contains(&width)
        && (1..=8192).contains(&height)
        && width * height <= 16 * 1024 * 1024
}

fn encode_png(image: &egui::ColorImage) -> Result<Vec<u8>> {
    use image::ImageEncoder;
    let [width, height] = image.resolution();
    ensure!(
        valid_dimensions(width as u32, height as u32),
        "Слишком большой снимок"
    );
    let rgba: Vec<u8> = image
        .pixels()
        .iter()
        .flat_map(|p| p.to_srgba_unmultiplied())
        .collect();
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes).write_image(
        &rgba,
        width as u32,
        height as u32,
        image::ExtendedColorType::Rgba8,
    )?;
    ensure!(bytes.len() <= MAX_PNG, "Снимок превышает 16 МиБ");
    Ok(bytes)
}

fn decode_png(bytes: Vec<u8>) -> Result<arboard::ImageData<'static>> {
    let reader = || image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Png);
    let (width, height) = reader().into_dimensions()?;
    ensure!(
        valid_dimensions(width, height),
        "Недопустимый размер снимка"
    );
    let mut decoder = reader();
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    decoder.limits(limits);
    let rgba = decoder.decode()?.into_rgba8();
    Ok(arboard::ImageData {
        width: width as usize,
        height: height as usize,
        bytes: rgba.into_raw().into(),
    })
}

fn decode(bytes: Vec<u8>) -> Result<Frame> {
    ensure!(bytes.len() > 2, "Кадр рабочего стола повреждён");
    let display = u16::from_be_bytes([bytes[0], bytes[1]]);
    let mut reader =
        image::ImageReader::with_format(Cursor::new(&bytes[2..]), image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1920);
    limits.max_image_height = Some(1920);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let rgb = reader.decode()?.into_rgb8();
    let size = [rgb.width() as usize, rgb.height() as usize];
    Ok(Frame {
        display,
        image: egui::ColorImage::from_rgb(size, rgb.as_raw()),
    })
}

pub(super) fn start_host(
    state: Arc<HostState>,
    link: Connection,
    input: RecvStream,
    mut output: SendStream,
) {
    tokio::spawn(async move {
        let Some((stop, control)) = desktop_access(&state, &link) else {
            let notice = Notice::End(
                "Разрешите просмотр этому устройству в настройках второго ПК".to_owned(),
            );
            let _ = write_json(&mut output, &notice).await;
            let _ = output.finish();
            return;
        };
        (state.event)(HostEvent::Desktop(Some(control)));
        let result = transmit(input, &mut output, control, stop.clone(), &link).await;
        stop.cancel();
        if let Err(error) = result {
            tracing::debug!(причина = %error, "Поток рабочего стола завершён");
        }
        let _ = output.finish();
        if let Ok(mut active) = state.active.lock()
            && let Some(active) = active.as_mut()
            && active.link.stable_id() == link.stable_id()
        {
            active.desktop = None;
            (state.event)(HostEvent::Desktop(None));
        }
    });
}

fn desktop_access(state: &HostState, link: &Connection) -> Option<(CancellationToken, bool)> {
    // Порядок блокировок совпадает с проверкой доверенной пары.
    let vault = lock_vault(&state.vault).ok()?;
    let mut active = state.active.lock().ok()?;
    let active = active.as_mut()?;
    if active.link.stable_id() != link.stable_id() || active.desktop.is_some() {
        return None;
    }
    let grant = vault.devices().incoming.get(active.id.as_deref()?)?.desktop;
    if !grant.view {
        return None;
    }
    let stop = CancellationToken::new();
    active.desktop = Some(stop.clone());
    Some((stop, grant.control))
}

#[derive(Clone)]
pub(super) enum Capture {
    Picture { display: u16, jpeg: Arc<[u8]> },
    Paused,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Quality {
    pub side: u32,
    pub fps: u8,
    pub jpeg: u8,
}

const QUALITY: [Quality; 3] = [
    Quality {
        side: 800,
        fps: 10,
        jpeg: 55,
    },
    Quality {
        side: 1280,
        fps: 18,
        jpeg: 65,
    },
    Quality {
        side: 1920,
        fps: 24,
        jpeg: 75,
    },
];

async fn transmit(
    mut input: RecvStream,
    output: &mut SendStream,
    control: bool,
    stop: CancellationToken,
    link: &Connection,
) -> Result<()> {
    let screens = tokio::task::spawn_blocking(native::displays).await??;
    let ready = Notice::Ready {
        displays: screens
            .iter()
            .map(|source| source.display.clone())
            .collect(),
        control,
        clipboard: true,
        clipboard_png: true,
    };
    write_json(output, &ready).await?;

    let (selection, selected) = watch::channel(0_u16);
    let (quality, target_quality) = watch::channel(QUALITY[1]);
    let (latest, mut frames) = watch::channel(None::<Capture>);
    let source = screens.clone();
    let clock = frames.clone();
    let cancel = stop.clone();
    let mut capture = tokio::task::spawn_blocking(move || {
        native::capture(source, selected, target_quality, latest, cancel)
    });

    let mut keys = native::Input::default();
    let receive = async {
        let mut enabled = false;
        let mut display = 0_u16;
        let mut input_failed = false;
        loop {
            let (kind, bytes) =
                packet(&mut input, if enabled { MAX_PNG } else { MAX_PASTE }).await?;
            let command = read_command(kind, bytes)?;
            let outcome = match command {
                Command::Select(index) if usize::from(index) < screens.len() => {
                    keys.release();
                    display = index;
                    selection.send_replace(index);
                    continue;
                }
                Command::Control(on) => {
                    enabled = on && control;
                    if !enabled {
                        keys.release();
                    }
                    continue;
                }
                Command::Release => {
                    keys.release();
                    continue;
                }
                event
                    if enabled
                        && matches!(clock.borrow().as_ref(), Some(Capture::Picture{ display: visible, .. }) if *visible == display) =>
                {
                    if let Command::PastePng(bytes) = event {
                        match tokio::task::spawn_blocking(move || decode_png(bytes)).await? {
                            Ok(image) => keys.paste_image(image),
                            Err(error) => Err(error),
                        }
                    } else {
                        keys.apply(&screens[usize::from(display)], display, event)
                    }
                }
                _ => continue,
            };
            if let Err(error) = outcome {
                keys.release();
                if !input_failed {
                    tracing::debug!(причина = %error, "Ввод временно недоступен, просмотр продолжается");
                }
                input_failed = true;
            } else {
                input_failed = false;
            }
        }
    };
    let send = async {
        let mut level = 1_usize;
        let mut quick = 0;
        let mut slow = 0;
        while frames.changed().await.is_ok() {
            let frame = frames.borrow_and_update().clone();
            match frame {
                Some(Capture::Picture { display, jpeg }) => {
                    let started = Instant::now();
                    timeout(TIMEOUT, async {
                        header(output, PICTURE, jpeg.len() + 2).await?;
                        output.write_all(&display.to_be_bytes()).await?;
                        output.write_all(&jpeg).await?;
                        Ok::<_, anyhow::Error>(())
                    })
                    .await
                    .context("Второй ПК перестал получать изображение")??;
                    let elapsed = started.elapsed();
                    let rtt = link.rtt();
                    if elapsed > Duration::from_millis(90) || rtt > Duration::from_millis(120) {
                        quick = 0;
                        slow += 1;
                        if slow == 3 {
                            level = level.saturating_sub(1);
                            slow = 0;
                        }
                    } else if elapsed < Duration::from_millis(20) && rtt < Duration::from_millis(80)
                    {
                        slow = 0;
                        quick += 1;
                        if quick == 90 {
                            level = (level + 1).min(QUALITY.len() - 1);
                            quick = 0;
                        }
                    } else {
                        slow = 0;
                        quick = 0;
                    }
                    quality.send_if_modified(|current| {
                        let target = QUALITY[level];
                        if *current == target {
                            false
                        } else {
                            *current = target;
                            true
                        }
                    });
                }
                Some(Capture::Paused) => {
                    write_json(
                        output,
                        &Notice::Status("Ожидаю доступный рабочий стол Windows".to_owned()),
                    )
                    .await?;
                }
                None => {}
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    let result = tokio::select! {
        biased;
        _ = stop.cancelled() => Ok(()),
        _ = link.closed() => Ok(()),
        result = &mut capture => result.context("Захват экрана прерван")?,
        result = receive => result,
        result = send => result,
    };
    stop.cancel();
    drop(keys);
    result
}

async fn header(output: &mut SendStream, kind: u8, len: usize) -> Result<()> {
    ensure!(len <= MAX_FRAME, "Кадр рабочего стола слишком велик");
    AsyncWriteExt::write_u8(output, kind).await?;
    AsyncWriteExt::write_u32(output, len as u32).await?;
    Ok(())
}

fn read_command(kind: u8, bytes: Vec<u8>) -> Result<Command> {
    match kind {
        MESSAGE if bytes.len() <= MAX_MESSAGE => Ok(serde_json::from_slice(&bytes)?),
        PASTE_PNG if (1..=MAX_PNG).contains(&bytes.len()) => Ok(Command::PastePng(bytes)),
        PASTE if (1..=MAX_PASTE).contains(&bytes.len()) => Ok(Command::Paste {
            text: String::from_utf8(bytes)?,
            clipboard: true,
        }),
        _ => bail!("Некорректная команда рабочего стола"),
    }
}

async fn write_json(output: &mut SendStream, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_MESSAGE,
        "Сообщение рабочего стола слишком велико"
    );
    write_packet(output, MESSAGE, &bytes).await
}

async fn write_packet(output: &mut SendStream, kind: u8, bytes: &[u8]) -> Result<()> {
    timeout(TIMEOUT, async {
        header(output, kind, bytes.len()).await?;
        output.write_all(bytes).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Поток рабочего стола не отвечает")?
}

async fn packet(input: &mut RecvStream, limit: usize) -> Result<(u8, Vec<u8>)> {
    let kind = AsyncReadExt::read_u8(input).await?;
    let limit = limit.min(match kind {
        MESSAGE => MAX_MESSAGE,
        PASTE => MAX_PASTE,
        PICTURE => MAX_FRAME,
        PASTE_PNG => MAX_PNG,
        _ => 0,
    });
    let len = AsyncReadExt::read_u32(input).await? as usize;
    ensure!(
        len > 0 && len <= limit,
        "Недопустимый размер сообщения рабочего стола"
    );
    let mut bytes = vec![0; len];
    timeout(TIMEOUT, input.read_exact(&mut bytes))
        .await
        .context("Поток рабочего стола оборвался")??;
    Ok((kind, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshot_preserves_pixels_and_rejects_invalid_data() -> Result<()> {
        let pixels = [255, 0, 0, 255, 0, 17, 240, 255];
        let image = egui::ColorImage::from_rgba_unmultiplied([2, 1], &pixels);
        let Command::PastePng(png) = read_command(PASTE_PNG, encode_png(&image)?)? else {
            bail!("Ожидался снимок");
        };
        let result = decode_png(png)?;
        assert_eq!((result.width, result.height), (2, 1));
        assert_eq!(&*result.bytes, &pixels);
        assert!(decode_png(vec![1, 2, 3]).is_err());
        assert!(read_command(PASTE_PNG, vec![]).is_err());
        assert!(read_command(PASTE_PNG, vec![0; MAX_PNG + 1]).is_err());
        assert!(valid_dimensions(3840, 2160));
        assert!(!valid_dimensions(8192, 4096));
        assert!(!valid_dimensions(8193, 1));
        assert!(!valid_dimensions(1, 0));
        Ok(())
    }

    #[test]
    fn clipboard_packets_preserve_multiline_utf8_and_enforce_limits() -> Result<()> {
        let text = "Привет, Windows! 🖥\n\tвторая строка\n".repeat(1024);
        let Command::Paste {
            text: decoded,
            clipboard: true,
        } = read_command(PASTE, text.clone().into_bytes())?
        else {
            bail!("Ожидался пакет вставки");
        };
        assert_eq!(decoded, text);
        assert!(read_command(PASTE, vec![b'a'; MAX_PASTE + 1]).is_err());
        assert!(read_command(PASTE, vec![255]).is_err());
        assert!(read_command(MESSAGE, vec![b'a'; MAX_MESSAGE + 1]).is_err());
        Ok(())
    }

    #[test]
    fn ready_from_an_older_pc_disables_clipboard_packets() -> Result<()> {
        let old = serde_json::from_str(r#"{"Ready":{"displays":[],"control":true}}"#)?;
        assert!(matches!(
            old,
            Notice::Ready {
                control: true,
                clipboard: false,
                clipboard_png: false,
                ..
            }
        ));
        Ok(())
    }
}
