mod native;
pub(crate) use native::{clipboard_sequence, write_copy};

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
use crate::config::DesktopQuality;

const MESSAGE: u8 = 1;
const PICTURE: u8 = 2;
const PASTE: u8 = 3;
const PASTE_PNG: u8 = 4;
const COPIED: u8 = 5;
const AUTO_PASTE: u8 = 6;
const AUTO_PASTE_PNG: u8 = 7;
const ID_SIZE: usize = size_of::<u64>();
const MAX_PNG: usize = 16 * 1024 * 1024;
const LEGACY_FRAME: usize = 4 * 1024 * 1024;
const MAX_FRAME: usize = 12 * 1024 * 1024;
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
        #[serde(default)]
        copy_text: bool,
        #[serde(default)]
        clipboard_changes: bool,
        #[serde(default)]
        quality_profiles: bool,
    },
    #[serde(skip)]
    Copied(u64, String),
    ClipboardChanged {
        revision: u64,
        // Снимок номера на ПК 1 в момент получения, не передаётся по сети.
        #[serde(skip)]
        local_sequence: u32,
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
    Quality(DesktopQuality),
    Copy {
        request: u64,
        cut: bool,
    },
    Select(u16),
    Control(bool),
    ControlWithClipboard,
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
        revision: Option<u64>,
    },
    #[serde(skip)]
    EncodeImage(Arc<egui::ColorImage>, Option<u64>),
    #[serde(skip)]
    PastePng(Vec<u8>, Option<u64>),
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

    pub fn set_visible(&self, visible: bool) -> bool {
        self.visible.swap(visible, Ordering::Relaxed) != visible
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
                Command::EncodeImage(image, revision) => {
                    match tokio::task::spawn_blocking(move || encode_png(&image)).await? {
                        Ok(bytes) => write_paste(&mut output, PASTE_PNG, revision, &bytes).await?,
                        Err(_) => {
                            let _ = notices.send(Notice::PasteError);
                            gui.request_repaint();
                        }
                    }
                }
                Command::Paste {
                    text,
                    clipboard,
                    revision,
                } => {
                    if clipboard {
                        write_paste(&mut output, PASTE, revision, text.as_bytes()).await?;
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
                    let mut notice: Notice = serde_json::from_slice(&bytes)?;
                    if let Notice::ClipboardChanged { local_sequence, .. } = &mut notice {
                        *local_sequence = clipboard_sequence();
                    }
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
                COPIED => {
                    let (request, text) = copied_text(&bytes)?;
                    if visible.load(Ordering::Relaxed) {
                        let _ = notices.send(Notice::Copied(request, text.to_owned()));
                        gui.request_repaint();
                    }
                    continue;
                }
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

pub(crate) fn text_hash(text: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.replace("\r\n", "\n").as_bytes()).into()
}

fn copied_text(bytes: &[u8]) -> Result<(u64, &str)> {
    ensure!(
        (ID_SIZE + 1..=ID_SIZE + MAX_PASTE).contains(&bytes.len()),
        "Недопустимый размер копии"
    );
    let (id, text) = bytes.split_at(ID_SIZE);
    let text = std::str::from_utf8(text)?;
    ensure!(!text.contains('\0'), "Некорректный текст буфера");
    Ok((u64::from_be_bytes(id.try_into()?), text))
}

#[derive(Clone, Copy)]
struct CopyRequest {
    id: u64,
    after: u32,
    last_write: Option<(u32, [u8; 32])>,
}

#[derive(Clone)]
struct CopyReply {
    sequence: u32,
    packet: Vec<u8>,
}

async fn read_copies(
    mut requests: watch::Receiver<Option<CopyRequest>>,
    replies: watch::Sender<Option<CopyReply>>,
) {
    while requests.changed().await.is_ok() {
        let Some(request) = *requests.borrow_and_update() else {
            continue;
        };
        let Ok(Some((sequence, text))) =
            tokio::task::spawn_blocking(move || native::read_copy(request.after)).await
        else {
            continue;
        };
        if !matches!(requests.has_changed(), Ok(false))
            || request.last_write == Some((sequence, text_hash(&text)))
        {
            continue;
        }
        let mut packet = request.id.to_be_bytes().to_vec();
        packet.extend_from_slice(text.as_bytes());
        replies.send_replace(Some(CopyReply { sequence, packet }));
    }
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
    let jpeg =
        || image::ImageReader::with_format(Cursor::new(&bytes[2..]), image::ImageFormat::Jpeg);
    let (width, height) = jpeg().into_dimensions()?;
    ensure!(
        width <= 3840 && height <= 3840 && width * height <= 9_000_000,
        "Кадр превышает размер 4K"
    );
    let mut reader = jpeg();
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(3840);
    limits.max_image_height = Some(3840);
    limits.max_alloc = Some(64 * 1024 * 1024);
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
    pub max_bytes: usize,
}

fn profile(mode: Option<DesktopQuality>, level: usize) -> Quality {
    // До согласования сохраняем пределы декодера прежних версий.
    let levels = match mode {
        None => [(800, 10, 55), (1280, 18, 65), (1920, 24, 75)],
        Some(DesktopQuality::Economy) => [(800, 6, 58), (1024, 10, 66), (1280, 14, 72)],
        Some(DesktopQuality::Balanced) => [(1600, 10, 80), (1920, 18, 86), (2560, 24, 88)],
        Some(DesktopQuality::Sharp) => [(3840, 5, 90), (3840, 12, 93), (3840, 20, 95)],
    };
    let (side, fps, jpeg) = levels[level.min(2)];
    let limit = if mode.is_some() {
        MAX_FRAME
    } else {
        LEGACY_FRAME
    };
    Quality {
        side,
        fps,
        jpeg,
        max_bytes: limit - 2,
    }
}

// Номер Windows остаётся на ПК 2. В сеть уходит только счётчик изменений
// данного сеанса, без форматов, содержимого или хеша буфера.
#[derive(Default)]
struct ClipboardTracker {
    sequence: Option<u32>,
    revision: u64,
}

impl ClipboardTracker {
    fn check(
        &mut self,
        confirmed: &watch::Receiver<Option<CopyReply>>,
        changed: &watch::Sender<Option<u64>>,
    ) {
        if self.sequence.is_none() {
            return;
        }
        let copied = confirmed.borrow().as_ref().map(|copy| copy.sequence);
        if let Some(revision) = self.observe(clipboard_sequence(), copied) {
            changed.send_replace(Some(revision));
        }
    }

    fn observe(&mut self, sequence: u32, copied: Option<u32>) -> Option<u64> {
        let previous = self.sequence?;
        if sequence == 0 || sequence == previous {
            return None;
        }
        self.sequence = Some(sequence);
        // Ответ Ctrl+C уже указывает источник. Повторное уведомление через
        // 75 мс могло бы отменить более свежее копирование на основном ПК.
        if copied == Some(sequence) {
            return None;
        }
        self.revision = self.revision.wrapping_add(1);
        Some(self.revision)
    }

    fn expected(&self, revision: u64) -> Option<u32> {
        self.sequence
            .filter(|&s| s != 0 && self.revision == revision)
    }

    fn recorded_write(&mut self, sequence: u32) {
        if self.sequence.is_some() {
            self.sequence = Some(sequence);
        }
    }

    fn paste(
        &mut self,
        keys: &native::Input,
        revision: Option<u64>,
        data: native::PasteData<'_>,
    ) -> Result<Option<u32>> {
        let expected = match revision {
            Some(id) => {
                let Some(sequence) = self.expected(id) else {
                    keys.press_paste()?;
                    return Ok(None);
                };
                Some(sequence)
            }
            None => None,
        };
        let written = keys.set_and_paste(expected, data)?;
        if let Some(sequence) = written {
            self.recorded_write(sequence);
        }
        Ok(written)
    }
}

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
        copy_text: control,
        clipboard_changes: control,
        quality_profiles: true,
    };
    write_json(output, &ready).await?;

    let (selection, selected) = watch::channel(0_u16);
    let (quality, target_quality) = watch::channel(profile(None, 1));
    let (profiles, mut changes) = watch::channel(None);
    let (latest, mut frames) = watch::channel(None::<Capture>);
    let source = screens.clone();
    let clock = frames.clone();
    let cancel = stop.clone();
    let mut capture = tokio::task::spawn_blocking(move || {
        native::capture(source, selected, target_quality, latest, cancel)
    });

    let mut keys = native::Input::default();
    let (requests, pending) = watch::channel(None::<CopyRequest>);
    let (responses, mut replies) = watch::channel(None::<CopyReply>);
    let confirmed = replies.clone();
    let (changed_clipboard, mut revisions) = watch::channel(None::<u64>);
    let current = requests.subscribe();
    let receive = async {
        let mut last_write = None;
        let mut tracker = ClipboardTracker::default();
        let mut poll = tokio::time::interval(Duration::from_millis(75));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut enabled = false;
        let mut display = 0_u16;
        let mut input_failed = false;
        loop {
            // Таймер не должен обрывать чтение уже начатого пакета QUIC.
            let receiving = packet(
                &mut input,
                if enabled {
                    MAX_PNG + ID_SIZE
                } else {
                    MAX_PASTE
                },
            );
            tokio::pin!(receiving);
            let (kind, bytes) = loop {
                tokio::select! {
                    result = &mut receiving => break result?,
                    _ = poll.tick(), if tracker.sequence.is_some() => {
                        if matches!(*clock.borrow(), Some(Capture::Picture { .. })) {
                            tracker.check(&confirmed, &changed_clipboard);
                        }
                    }
                }
            };
            let command = read_command(kind, bytes)?;
            let outcome = match command {
                Command::Quality(mode) => {
                    profiles.send_if_modified(|current| {
                        if *current == Some(mode) {
                            return false;
                        }
                        *current = Some(mode);
                        true
                    });
                    continue;
                }
                Command::Select(index) if usize::from(index) < screens.len() => {
                    requests.send_replace(None);
                    keys.release();
                    display = index;
                    selection.send_replace(index);
                    continue;
                }
                Command::Control(_) | Command::ControlWithClipboard => {
                    enabled = control && !matches!(command, Command::Control(false));
                    let track = enabled && matches!(command, Command::ControlWithClipboard);
                    tracker = ClipboardTracker {
                        sequence: track.then(clipboard_sequence),
                        revision: 0,
                    };
                    // Подтвердить начало нового периода управления после всех
                    // уведомлений, уже отправленных для предыдущего периода.
                    changed_clipboard.send_replace(track.then_some(0));
                    if !enabled {
                        requests.send_replace(None);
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
                    match event {
                        Command::Copy { request, cut } => {
                            let after = clipboard_sequence();
                            keys.copy(cut).map(|()| {
                                requests.send_replace(Some(CopyRequest {
                                    id: request,
                                    after,
                                    last_write,
                                }));
                            })
                        }
                        Command::PastePng(bytes, revision) => {
                            requests.send_replace(None);
                            tracker.check(&confirmed, &changed_clipboard);
                            match tokio::task::spawn_blocking(move || decode_png(bytes)).await? {
                                Ok(image) => tracker
                                    .paste(&keys, revision, native::PasteData::Image(image))
                                    .map(|_| ()),
                                Err(error) => Err(error),
                            }
                        }
                        Command::Paste { text, revision, .. } => {
                            requests.send_replace(None);
                            tracker.check(&confirmed, &changed_clipboard);
                            tracker
                                .paste(&keys, revision, native::PasteData::Text(&text))
                                .map(|written| {
                                    if let Some(sequence) = written {
                                        last_write = Some((sequence, text_hash(&text)));
                                    }
                                })
                        }
                        event => keys.apply(&screens[usize::from(display)], display, event),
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
        let mut mode = None;
        let mut level = 1_usize;
        let mut quick = 0;
        let mut slow = 0;
        loop {
            tokio::select! {
                biased;
                changed = changes.changed() => {
                    if changed.is_err() { break }
                    mode = *changes.borrow_and_update();
                    level = 1;
                    slow = 0;
                    quick = 0;
                    quality.send_replace(profile(mode, level));
                    continue;
                }
                changed = revisions.changed() => {
                    if changed.is_err() { break }
                    let revision = *revisions.borrow_and_update();
                    if let Some(revision) = revision {
                        write_json(output, &Notice::ClipboardChanged {revision, local_sequence: 0}).await?;
                    }
                    continue;
                }
                changed = replies.changed() => {
                    if changed.is_err() { break }
                    let Some(reply) = replies.borrow_and_update().clone() else { continue };
                    if current.borrow().is_some_and(|copy| reply.packet.starts_with(&copy.id.to_be_bytes()))
                        && matches!(*frames.borrow(), Some(Capture::Picture { .. })) {
                        write_packet(output, COPIED, &reply.packet).await?;
                    }
                    continue;
                }
                changed = frames.changed() => if changed.is_err() { break },
            }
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
                            level = (level + 1).min(2);
                            quick = 0;
                        }
                    } else {
                        slow = 0;
                        quick = 0;
                    }
                    quality.send_if_modified(|current| {
                        let target = profile(mode, level);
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
        _ = read_copies(pending, responses) => Ok(()),
        result = &mut capture => result.context("Захват экрана прерван")?,
        result = receive => result,
        result = send => result,
    };
    stop.cancel();
    drop(keys);
    result
}

fn packet_limit(kind: u8) -> usize {
    match kind {
        MESSAGE => MAX_MESSAGE,
        PASTE => MAX_PASTE,
        PICTURE => MAX_FRAME,
        PASTE_PNG => MAX_PNG,
        AUTO_PASTE => MAX_PASTE + ID_SIZE,
        AUTO_PASTE_PNG => MAX_PNG + ID_SIZE,
        COPIED => MAX_PASTE + ID_SIZE,
        _ => 0,
    }
}

async fn header(output: &mut SendStream, kind: u8, len: usize) -> Result<()> {
    ensure!(
        len <= packet_limit(kind),
        "Пакет рабочего стола слишком велик"
    );
    AsyncWriteExt::write_u8(output, kind).await?;
    AsyncWriteExt::write_u32(output, len as u32).await?;
    Ok(())
}

async fn write_paste(
    output: &mut SendStream,
    kind: u8,
    revision: Option<u64>,
    data: &[u8],
) -> Result<()> {
    let Some(revision) = revision else {
        return write_packet(output, kind, data).await;
    };
    let kind = if kind == PASTE {
        AUTO_PASTE
    } else {
        AUTO_PASTE_PNG
    };
    timeout(TIMEOUT, async {
        header(output, kind, ID_SIZE + data.len()).await?;
        output.write_all(&revision.to_be_bytes()).await?;
        output.write_all(data).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("Не удалось передать вставку")?
}

fn read_command(kind: u8, mut bytes: Vec<u8>) -> Result<Command> {
    let (kind, revision) = if matches!(kind, AUTO_PASTE | AUTO_PASTE_PNG) {
        ensure!(bytes.len() > ID_SIZE, "Пустой пакет вставки");
        let revision = u64::from_be_bytes(bytes[..ID_SIZE].try_into()?);
        bytes.drain(..ID_SIZE);
        (
            if kind == AUTO_PASTE { PASTE } else { PASTE_PNG },
            Some(revision),
        )
    } else {
        (kind, None)
    };
    match kind {
        MESSAGE if bytes.len() <= MAX_MESSAGE => Ok(serde_json::from_slice(&bytes)?),
        PASTE_PNG if (1..=MAX_PNG).contains(&bytes.len()) => Ok(Command::PastePng(bytes, revision)),
        PASTE if (1..=MAX_PASTE).contains(&bytes.len()) => Ok(Command::Paste {
            text: String::from_utf8(bytes)?,
            clipboard: true,
            revision,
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
    let limit = limit.min(packet_limit(kind));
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
    fn decoder_accepts_wide_frames_and_rejects_excessive_width() -> Result<()> {
        let wide = |width: u32| -> Result<Vec<u8>> {
            let mut frame = 3_u16.to_be_bytes().to_vec();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut frame, 92).encode(
                &vec![117; width as usize * 8 * 3],
                width,
                8,
                image::ExtendedColorType::Rgb8,
            )?;
            Ok(frame)
        };
        let frame = decode(wide(3840)?)?;
        assert_eq!(frame.display, 3);
        assert_eq!(frame.image.resolution(), [3840, 8]);
        assert!(decode(wide(3841)?).is_err());
        Ok(())
    }

    #[test]
    fn negotiated_quality_preserves_native_detail_and_legacy_limits() {
        for level in 0..=2 {
            let legacy = profile(None, level);
            assert!(legacy.side <= 1920 && legacy.max_bytes + 2 <= LEGACY_FRAME);
            let sharp = profile(Some(DesktopQuality::Sharp), level);
            assert_eq!(sharp.side, 3840);
            assert!(sharp.jpeg >= 90);
            assert!(sharp.fps >= 5);
            assert!(
                profile(Some(DesktopQuality::Economy), level).side
                    < profile(Some(DesktopQuality::Balanced), level).side
            );
        }
        assert!(
            profile(Some(DesktopQuality::Sharp), 0).fps
                < profile(Some(DesktopQuality::Sharp), 1).fps
        );
    }

    #[test]
    fn copied_text_is_bounded_and_tied_to_request() -> Result<()> {
        let mut packet = 42_u64.to_be_bytes().to_vec();
        assert!(copied_text(&packet).is_err());
        packet.extend_from_slice("Привет\nмир".as_bytes());
        assert_eq!(copied_text(&packet)?, (42, "Привет\nмир"));
        packet.push(0xff);
        assert!(copied_text(&packet).is_err());
        assert!(copied_text(&vec![1; MAX_PASTE + ID_SIZE + 1]).is_err());
        assert_eq!(text_hash("А\nБ"), text_hash("А\r\nБ"));
        assert_eq!(packet_limit(PASTE_PNG), MAX_PNG);
        Ok(())
    }

    #[test]
    fn screenshot_preserves_pixels_and_rejects_invalid_data() -> Result<()> {
        let pixels = [255, 0, 0, 255, 0, 17, 240, 255];
        let image = egui::ColorImage::from_rgba_unmultiplied([2, 1], &pixels);
        let Command::PastePng(png, None) = read_command(PASTE_PNG, encode_png(&image)?)? else {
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
            revision: None,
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
    fn only_remote_changes_advance_the_session_revision() {
        let mut tracker = ClipboardTracker::default();
        assert_eq!(tracker.observe(12, None), None);
        assert_eq!(tracker.expected(0), None);
        tracker.sequence = Some(12);
        assert_eq!(tracker.observe(12, None), None);
        assert_eq!(tracker.observe(0, None), None);
        assert_eq!(tracker.expected(0), Some(12));
        assert_eq!(tracker.observe(14, None), Some(1));
        assert_eq!(tracker.expected(0), None);
        assert_eq!(tracker.expected(1), Some(14));
        tracker.recorded_write(18);
        assert_eq!(tracker.observe(18, None), None);
        assert_eq!(tracker.expected(1), Some(18));
        assert_eq!(tracker.observe(19, Some(19)), None);
        assert_eq!(tracker.expected(1), Some(19));
        assert_eq!(tracker.observe(20, Some(19)), Some(2));
        assert_eq!(tracker.expected(1), None);
    }

    #[test]
    fn clipboard_notifications_contain_no_local_sequence_or_text() -> Result<()> {
        let bytes = serde_json::to_vec(&Notice::ClipboardChanged {
            revision: 8,
            local_sequence: 9987,
        })?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes)?,
            serde_json::json!({"ClipboardChanged": {"revision": 8}})
        );
        Ok(())
    }

    #[test]
    fn conditional_pastes_keep_the_revision_and_payload_limits() -> Result<()> {
        let revision = 25_u64.to_be_bytes();
        let bytes = [revision.as_slice(), "Проверка".as_bytes()].concat();
        assert!(
            matches!(read_command(AUTO_PASTE, bytes)?, Command::Paste {text, revision: Some(25), ..} if text == "Проверка")
        );
        let bytes = [revision.as_slice(), &[5, 9]].concat();
        assert!(
            matches!(read_command(AUTO_PASTE_PNG, bytes)?, Command::PastePng(data, Some(25)) if data == [5, 9])
        );
        assert!(read_command(AUTO_PASTE_PNG, revision.to_vec()).is_err());
        assert!(read_command(AUTO_PASTE, vec![0; ID_SIZE - 1]).is_err());
        assert!(read_command(AUTO_PASTE, vec![0; ID_SIZE + MAX_PASTE + 1]).is_err());
        assert_eq!(packet_limit(AUTO_PASTE_PNG), MAX_PNG + ID_SIZE);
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
                copy_text: false,
                clipboard_changes: false,
                quality_profiles: false,
                ..
            }
        ));
        Ok(())
    }
}
