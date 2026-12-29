use std::{
    collections::HashSet,
    mem::size_of,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use arboard::SetExtWindows;
use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use windows_capture::{
    dxgi_duplication_api::{
        DxgiDuplicationApi, DxgiDuplicationFormat, DxgiDuplicationFrame, Error as DxgiError,
    },
    monitor::Monitor,
};
use windows_sys::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO},
    System::DataExchange::GetClipboardSequenceNumber,
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        },
    },
};

use super::{Button, Capture, Command, Display, MAX_PASTE, Quality};

pub(crate) fn clipboard_sequence() -> u32 {
    // Ноль означает отсутствие доступа к буферу Windows.
    unsafe { GetClipboardSequenceNumber() }
}

fn same_clipboard(expected: u32, current: u32) -> bool {
    expected != 0 && expected == current
}

pub(super) fn read_copy(after: u32) -> Option<(u32, String)> {
    if after == 0 {
        return None;
    }
    let mut clipboard = arboard::Clipboard::new().ok()?;
    let deadline = Instant::now() + Duration::from_millis(700);
    while Instant::now() < deadline {
        let current = clipboard_sequence();
        if current != 0 && current != after {
            // Приложение может опубликовать несколько форматов за одно открытие.
            let reader = clipboard.get();
            let sequence = clipboard_sequence();
            let result = reader.text();
            // Отложенное формирование текста само может изменить номер.
            // В этом случае читаем заново, не продлевая исходный таймаут.
            if sequence != after
                && same_clipboard(sequence, clipboard_sequence())
                && Instant::now() < deadline
            {
                match result {
                    Ok(text) => return Some((sequence, copy_text(text)?)),
                    Err(arboard::Error::ClipboardOccupied) => {}
                    Err(_) => return None,
                }
            }
        }
        thread::sleep(
            Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    None
}

fn copy_text(text: String) -> Option<String> {
    if text.is_empty() || text.len() > MAX_PASTE || text.contains('\0') {
        return None;
    }
    Some(text.replace("\r\n", "\n"))
}

pub(crate) fn write_copy(expected: u32, text: &str) -> Result<u32> {
    ensure!(
        (1..=MAX_PASTE).contains(&text.len()) && !text.contains('\0'),
        "Некорректный текст буфера обмена"
    );
    let text = windows_lines(text);
    let mut clipboard = arboard::Clipboard::new().context("Буфер обмена Windows недоступен")?;
    // На Windows arboard открывает и удерживает буфер уже при вызове set().
    let writer = clipboard.set().exclude_from_monitoring();
    ensure!(
        same_clipboard(expected, clipboard_sequence()),
        "Содержимое буфера обмена уже изменилось"
    );
    writer
        .text(text.as_str())
        .context("Не удалось записать текст в буфер обмена")?;
    // После text() блокировка снята. Проверяем, что номер относится к нашей записи.
    let reader = clipboard.get();
    let sequence = clipboard_sequence();
    ensure!(
        sequence != 0 && reader.text().is_ok_and(|saved| saved == text),
        "Не удалось подтвердить запись в буфер обмена"
    );
    Ok(sequence)
}

#[derive(Clone)]
pub struct Source {
    monitor: usize,
    pub display: Display,
}

pub fn displays() -> Result<Vec<Source>> {
    // Этот вызов выполняется на рабочем потоке. Восстанавливаем его предыдущий контекст.
    let dpi = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let result = enumerate_displays();
    if !dpi.is_null() {
        unsafe { SetThreadDpiAwarenessContext(dpi) };
    }
    result
}

fn enumerate_displays() -> Result<Vec<Source>> {
    let mut monitors = Monitor::enumerate()?;
    if let Ok(primary) = Monitor::primary() {
        monitors.sort_by_key(|monitor| monitor.as_raw_hmonitor() != primary.as_raw_hmonitor());
    }
    let mut result = Vec::new();
    for (index, monitor) in monitors.into_iter().take(16).enumerate() {
        let handle = monitor.as_raw_hmonitor() as usize;
        let area = monitor_area(handle)?;
        let name = monitor.name().unwrap_or_default();
        let name = name
            .chars()
            .filter(|character| !character.is_control())
            .take(48)
            .collect::<String>();
        result.push(Source {
            monitor: handle,
            display: Display {
                name: if name.is_empty() {
                    format!("Монитор {}", index + 1)
                } else {
                    format!("{} · {}", index + 1, name)
                },
                width: (area.right - area.left) as u32,
                height: (area.bottom - area.top) as u32,
            },
        });
    }
    ensure!(
        !result.is_empty(),
        "Windows не обнаружила активных мониторов"
    );
    Ok(result)
}

fn monitor_area(monitor: usize) -> Result<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // HMONITOR получен от Windows при перечислении, буфер MONITORINFO имеет точный размер.
    let success = unsafe { GetMonitorInfoW(monitor as HMONITOR, &mut info) };
    let area = info.rcMonitor;
    ensure!(
        success != 0 && area.right > area.left && area.bottom > area.top,
        "Выбранный монитор недоступен"
    );
    Ok(area)
}

pub fn capture(
    screens: Vec<Source>,
    selected: watch::Receiver<u16>,
    target: watch::Receiver<Quality>,
    latest: watch::Sender<Option<Capture>>,
    stop: CancellationToken,
) -> Result<()> {
    // Рабочий поток выдаёт физические координаты при любом масштабе Windows.
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mut selection = u16::MAX;
    let mut capture = None;
    let mut desktop = DesktopImage::default();
    let mut pointer = None;
    let mut stale = false;
    while !stop.is_cancelled() {
        let display = *selected.borrow();
        if display != selection {
            capture = None;
            pointer = None;
            desktop = DesktopImage::default();
            selection = display;
        }
        if capture.is_none() {
            let monitor =
                Monitor::from_raw_hmonitor(screens[usize::from(display)].monitor as *mut _);
            match DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Bgra8]) {
                Ok(api) => capture = Some(api),
                Err(_) => {
                    if !stale {
                        latest.send_replace(Some(Capture::Paused));
                        stale = true;
                    }
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }
        let started = Instant::now();
        let quality = *target.borrow();
        let Some(api) = capture.as_mut() else {
            continue;
        };
        let rotation = api.duplication_desc().Rotation.0;
        match grab(api, rotation, quality, &mut desktop, &mut pointer) {
            Ok(Some(jpeg)) => {
                stale = false;
                latest.send_replace(Some(Capture::Picture {
                    display,
                    jpeg: Arc::from(jpeg),
                }));
            }
            Ok(None) => {}
            Err(_) => {
                if !stale {
                    latest.send_replace(Some(Capture::Paused));
                    stale = true;
                }
                capture = None;
                pointer = None;
                desktop = DesktopImage::default();
                thread::sleep(Duration::from_millis(250));
            }
        }
        let period = Duration::from_millis(1000 / u64::from(quality.fps));
        thread::sleep(period.saturating_sub(started.elapsed()));
    }
    Ok(())
}

fn grab(
    api: &mut DxgiDuplicationApi,
    rotation: i32,
    quality: Quality,
    desktop: &mut DesktopImage,
    pointer: &mut Option<(i32, i32)>,
) -> Result<Option<Vec<u8>>> {
    let mut frame = match api.acquire_next_frame(90) {
        Ok(frame) => frame,
        // На неподвижном рабочем столе DXGI не выдаёт кадры. Новый профиль
        // применяем к сохранённым пикселям, не дожидаясь движения мыши.
        Err(DxgiError::Timeout) => return desktop.refresh(*pointer, quality, false),
        Err(error) => return Err(error.into()),
    };
    let info = frame.frame_info();
    let previous = *pointer;
    if info.LastMouseUpdateTime != 0 {
        let cursor = info.PointerPosition;
        *pointer = cursor
            .Visible
            .as_bool()
            .then_some((cursor.Position.x, cursor.Position.y));
    }
    if info.LastPresentTime != 0 {
        desktop.update(&mut frame, rotation)?;
    }
    desktop.refresh(*pointer, quality, *pointer != previous)
}

const MAX_SIDE: u32 = 3840;
const MAX_PIXELS: u32 = 9_000_000;

fn fit([width, height]: [u32; 2], side: u32) -> [u32; 2] {
    let factor = (f64::from(side.clamp(1, MAX_SIDE)) / f64::from(width.max(height)))
        .min((f64::from(MAX_PIXELS) / (f64::from(width) * f64::from(height))).sqrt())
        .min(1.0);
    let w = (f64::from(width) * factor).round().max(1.0) as u32;
    let h = (f64::from(height) * factor).round().max(1.0) as u32;
    [w, h.min(MAX_PIXELS / w)]
}

// Доля исходного пикселя, которую покрывает выходной пиксель.
// Общий знаменатель для одной оси — размер исходного изображения.
fn coverage(index: u32, source: u32, target: u32) -> impl Iterator<Item = (u32, u64)> {
    let start = index * source;
    let end = start + source;
    (start / target..end.div_ceil(target)).map(move |i| {
        let overlap = end.min((i + 1) * target) - start.max(i * target);
        (i, u64::from(overlap))
    })
}

fn sample_rgb(
    rgb: &mut Vec<u8>,
    source: [u32; 2],
    [width, height]: [u32; 2],
    pixel: impl Fn(u32, u32) -> [u8; 3],
) {
    rgb.clear();
    rgb.reserve((width * height * 3) as usize);
    if source == [width, height] {
        for y in 0..height {
            for x in 0..width {
                rgb.extend_from_slice(&pixel(x, y));
            }
        }
        return;
    }
    // Усредняем всю площадь пикселя, включая неполные строки и столбцы.
    let area = u64::from(source[0]) * u64::from(source[1]);
    for y in 0..height {
        for x in 0..width {
            let mut sum = [area / 2; 3];
            for (sy, wy) in coverage(y, source[1], height) {
                for (sx, wx) in coverage(x, source[0], width) {
                    for (total, color) in sum.iter_mut().zip(pixel(sx, sy)) {
                        *total += u64::from(color) * wx * wy;
                    }
                }
            }
            rgb.extend_from_slice(&sum.map(|value| (value / area) as u8));
        }
    }
}

#[derive(Default)]
struct DesktopImage {
    source: [u32; 2],
    full: [u32; 2],
    rgb: Vec<u8>,
    scaled: Vec<u8>,
    size: [u32; 2],
    profile: Option<(u32, u8, usize)>,
}

impl DesktopImage {
    fn update(&mut self, frame: &mut DxgiDuplicationFrame<'_>, rotation: i32) -> Result<()> {
        let mut buffer = frame.buffer()?;
        let (width, height, pitch) = (buffer.width(), buffer.height(), buffer.row_pitch() as usize);
        let format = buffer.format();
        self.update_pixels(
            buffer.as_raw_buffer(),
            [width, height],
            pitch,
            rotation,
            format == DxgiDuplicationFormat::Bgra8,
        )
    }

    fn update_pixels(
        &mut self,
        raw: &[u8],
        [width, height]: [u32; 2],
        pitch: usize,
        rotation: i32,
        bgra: bool,
    ) -> Result<()> {
        ensure!(width > 0 && height > 0, "Кадр монитора пуст");
        ensure!(
            width <= 16384
                && height <= 16384
                && pitch >= width as usize * 4
                && raw.len() / pitch >= height as usize,
            "Повреждён буфер захвата"
        );
        self.source = if matches!(rotation, 2 | 4) {
            [height, width]
        } else {
            [width, height]
        };
        self.full = fit(self.source, MAX_SIDE);
        sample_rgb(&mut self.rgb, self.source, self.full, |x, y| {
            let (source_x, source_y) = match rotation {
                2 => (y, height - 1 - x),
                3 => (width - 1 - x, height - 1 - y),
                4 => (width - 1 - y, x),
                _ => (x, y),
            };
            let at = source_y as usize * pitch + source_x as usize * 4;
            if bgra {
                [raw[at + 2], raw[at + 1], raw[at]]
            } else {
                [raw[at], raw[at + 1], raw[at + 2]]
            }
        });
        self.size = [0; 2];
        self.profile = None;
        Ok(())
    }

    fn refresh(
        &mut self,
        pointer: Option<(i32, i32)>,
        quality: Quality,
        moved: bool,
    ) -> Result<Option<Vec<u8>>> {
        let profile = (quality.side, quality.jpeg, quality.max_bytes);
        if self.rgb.is_empty() || (!moved && self.profile == Some(profile)) {
            return Ok(None);
        }
        let size = fit(self.full, quality.side);
        if self.size != size && size != self.full {
            sample_rgb(&mut self.scaled, self.full, size, |x, y| {
                let at = ((y * self.full[0] + x) * 3) as usize;
                [self.rgb[at], self.rgb[at + 1], self.rgb[at + 2]]
            });
        }
        self.size = size;
        self.profile = Some(profile);
        let [width, height] = size;
        let rgb = if size == self.full {
            &mut self.rgb
        } else {
            &mut self.scaled
        };
        // DXGI задаёт позицию относительно уже повёрнутого монитора.
        // Сохраняем только затронутые пиксели, не копируя целый кадр.
        let mut saved = Vec::new();
        if let Some((x, y)) = pointer {
            saved.reserve(14 * 11);
            let x = (i64::from(x) * i64::from(width)).div_euclid(i64::from(self.source[0])) as i32;
            let y = (i64::from(y) * i64::from(height)).div_euclid(i64::from(self.source[1])) as i32;
            draw_pointer(rgb, width, height, x, y, &mut saved);
        }
        let result = encode_frame(rgb, size, quality);
        for (at, color) in saved {
            rgb[at..at + 3].copy_from_slice(&color);
        }
        result
    }
}

fn encode_frame(
    rgb: &[u8],
    [width, height]: [u32; 2],
    quality: Quality,
) -> Result<Option<Vec<u8>>> {
    let mut jpeg = Vec::new();
    let mut level = quality.jpeg;
    loop {
        jpeg.clear();
        JpegEncoder::new_with_quality(&mut jpeg, level).encode(
            rgb,
            width,
            height,
            ExtendedColorType::Rgb8,
        )?;
        if jpeg.len() <= quality.max_bytes {
            return Ok(Some(jpeg));
        }
        if level <= 25 {
            return Ok(None);
        }
        level = level.saturating_sub(15).max(25);
    }
}

fn draw_pointer(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    saved: &mut Vec<(usize, [u8; 3])>,
) {
    for row in 0..14 {
        let edge = row.min(20 - row);
        for column in 0..=edge {
            let (px, py) = ((x + column) as u32, (y + row) as u32);
            if px < width && py < height {
                let shade = if column == 0 || column == edge || row == 13 {
                    20
                } else {
                    250
                };
                let at = (py * width + px) as usize * 3;
                saved.push((at, [rgb[at], rgb[at + 1], rgb[at + 2]]));
                rgb[at..at + 3].fill(shade);
            }
        }
    }
}

#[derive(Default)]
pub struct Input {
    keys: HashSet<(u16, bool)>,
    buttons: HashSet<Button>,
}

pub(super) enum PasteData<'a> {
    Text(&'a str),
    Image(arboard::ImageData<'a>),
}

impl Input {
    pub fn apply(&mut self, screen: &Source, selected: u16, event: Command) -> Result<()> {
        match event {
            Command::Move { display, x, y } if display == selected => {
                send(&[position(screen, x, y)?])?;
            }
            Command::Button {
                display,
                x,
                y,
                button,
                down,
            } if display == selected => {
                if down {
                    self.buttons.insert(button);
                }
                send(&[position(screen, x, y)?, button_input(button, down)])?;
                if !down {
                    self.buttons.remove(&button);
                }
            }
            Command::Scroll {
                display,
                x,
                y,
                horizontal,
                vertical,
            } if display == selected => {
                let mut events = vec![position(screen, x, y)?];
                if vertical != 0 {
                    events.push(mouse(MOUSEEVENTF_WHEEL, vertical as i32 as u32, 0, 0));
                }
                if horizontal != 0 {
                    events.push(mouse(MOUSEEVENTF_HWHEEL, horizontal as i32 as u32, 0, 0));
                }
                send(&events)?;
            }
            Command::Key {
                code,
                extended,
                down,
            } if (8..=254).contains(&code) => {
                if down {
                    self.keys.insert((code, extended));
                }
                if self.keys.contains(&(code, extended)) {
                    send(&[key(code, 0, extended, down, false)])?;
                    if !down {
                        self.keys.remove(&(code, extended));
                    }
                }
            }
            Command::Text(text) if text.len() <= 4096 => {
                let mut events = Vec::new();
                for unit in text.replace("\r\n", "\n").encode_utf16() {
                    let code = match unit {
                        9 => VK_TAB,
                        10 | 13 => VK_RETURN,
                        _ => 0,
                    };
                    for down in [true, false] {
                        events.push(key(
                            code,
                            if code == 0 { unit } else { 0 },
                            false,
                            down,
                            code == 0,
                        ));
                    }
                }
                self.without_modifiers(events)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn set_and_paste(
        &self,
        expected: Option<u32>,
        data: PasteData<'_>,
    ) -> Result<Option<u32>> {
        let mut clipboard = arboard::Clipboard::new().context("Буфер обмена Windows недоступен")?;
        let writer = clipboard.set().exclude_from_monitoring();
        // Проверяем номер под блокировкой. До Ctrl+V обязательно освобождаем буфер.
        let written = if expected.is_none_or(|id| same_clipboard(id, clipboard_sequence())) {
            match data {
                PasteData::Text(text) => writer
                    .text(windows_lines(text))
                    .context("Не удалось записать текст в буфер второго компьютера")?,
                PasteData::Image(image) => writer
                    .image(image)
                    .context("Не удалось записать снимок в буфер второго компьютера")?,
            }
            Some(clipboard_sequence())
        } else {
            drop(writer);
            None
        };
        self.press_paste()?;
        Ok(written)
    }

    pub(super) fn press_paste(&self) -> Result<()> {
        self.ctrl_shortcut(VK_V)
    }

    pub(super) fn copy(&self, cut: bool) -> Result<()> {
        self.ctrl_shortcut(if cut { VK_X } else { VK_C })
    }

    fn ctrl_shortcut(&self, code: u16) -> Result<()> {
        let result = self.without_modifiers([
            key(VK_CONTROL, 0, false, true, false),
            key(code, 0, false, true, false),
            key(code, 0, false, false, false),
            key(VK_CONTROL, 0, false, false, false),
        ]);
        if result.is_err() {
            let _ = send(&[
                key(code, 0, false, false, false),
                key(VK_CONTROL, 0, false, false, false),
            ]);
        }
        result
    }

    fn without_modifiers(&self, input: impl IntoIterator<Item = INPUT>) -> Result<()> {
        let modifiers = self.keys.iter().copied().filter(|(code, _)| {
            matches!(
                *code,
                VK_CONTROL
                    | VK_LCONTROL
                    | VK_RCONTROL
                    | VK_SHIFT
                    | VK_LSHIFT
                    | VK_RSHIFT
                    | VK_MENU
                    | VK_LMENU
                    | VK_RMENU
                    | VK_LWIN
                    | VK_RWIN
            )
        });
        let events: Vec<_> = modifiers
            .clone()
            .map(|(code, extended)| key(code, 0, extended, false, false))
            .chain(input)
            .chain(modifiers.map(|(code, extended)| key(code, 0, extended, true, false)))
            .collect();
        send(&events)
    }

    pub fn release(&mut self) {
        let mut events: Vec<_> = self
            .keys
            .drain()
            .map(|(code, extended)| key(code, 0, extended, false, false))
            .collect();
        events.extend(
            self.buttons
                .drain()
                .map(|button| button_input(button, false)),
        );
        let _ = send(&events);
    }
}

fn windows_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

impl Drop for Input {
    fn drop(&mut self) {
        self.release();
    }
}

fn position(source: &Source, x: u16, y: u16) -> Result<INPUT> {
    // Сохраняем контекст DPI асинхронного потока Tokio и восстанавливаем его в том же вызове.
    let dpi = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let area = monitor_area(source.monitor);
    // Системные метрики не требуют буферов, контекст DPI восстановлен до возврата.
    let (left, top, width, height) = unsafe {
        let dimensions = (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        );
        if !dpi.is_null() {
            SetThreadDpiAwarenessContext(dpi);
        }
        dimensions
    };
    let area = area?;
    ensure!(width > 0 && height > 0, "Область рабочего стола недоступна");
    let normalize = |value: u16, start: i32, span: i32, origin: i32, extent: i32| -> i32 {
        let pixel = i64::from(start - origin) + i64::from(value) * i64::from(span - 1) / 65535;
        ((pixel * 65536 + 32768) / i64::from(extent)).clamp(0, 65535) as i32
    };
    Ok(mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        0,
        normalize(x, area.left, area.right - area.left, left, width),
        normalize(y, area.top, area.bottom - area.top, top, height),
    ))
}

fn button_input(button: Button, down: bool) -> INPUT {
    let (press, release, data) = match button {
        Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        Button::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
        Button::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
    };
    mouse(if down { press } else { release }, data, 0, 0)
}

fn mouse(flags: u32, data: u32, dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                mouseData: data,
                dx,
                dy,
                ..Default::default()
            },
        },
    }
}

fn key(code: u16, unit: u16, extended: bool, down: bool, unicode: bool) -> INPUT {
    let mut flags = if down { 0 } else { KEYEVENTF_KEYUP };
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if unicode {
        flags |= KEYEVENTF_UNICODE;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: code,
                wScan: unit,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn send(events: &[INPUT]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let expected = events.len() as u32;
    // Массив INPUT жив до завершения синхронного системного вызова.
    let sent = unsafe { SendInput(expected, events.as_ptr(), size_of::<INPUT>() as i32) };
    ensure!(
        sent == expected,
        "Windows не приняла удалённый ввод в этом окне"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_QUALITY: Quality = Quality {
        side: 3840,
        fps: 20,
        jpeg: 95,
        max_bytes: 12 * 1024 * 1024 - 2,
    };

    #[test]
    fn clipboard_write_requires_a_known_unchanged_sequence() {
        assert!(same_clipboard(9, 9));
        assert!(!same_clipboard(9, 10));
        assert!(!same_clipboard(9, 0));
        assert!(!same_clipboard(0, 9));
        assert!(!same_clipboard(0, 0));
    }

    #[test]
    fn copy_text_checks_utf8_bytes_and_normalizes_lines() {
        assert_eq!(
            copy_text("Привет\r\n🖥".into()).as_deref(),
            Some("Привет\n🖥")
        );
        assert!(copy_text(String::new()).is_none());
        assert!(copy_text("до\0после".into()).is_none());
        let limit = "а".repeat(MAX_PASTE / 2);
        assert!(copy_text(limit.clone()).is_some());
        assert!(copy_text(limit + "а").is_none());
    }

    #[test]
    fn clipboard_keeps_cyrillic_and_windows_line_endings() {
        assert_eq!(
            windows_lines("Привет\r\n\tвторая строка\n🖥"),
            "Привет\r\n\tвторая строка\r\n🖥"
        );
    }

    #[test]
    fn cursor_updates_keep_the_underlying_desktop_pixels() -> Result<()> {
        let mut desktop = DesktopImage {
            rgb: vec![130; 32 * 32 * 3],
            source: [32, 32],
            full: [32, 32],
            ..Default::default()
        };
        let clean = desktop.refresh(None, TEST_QUALITY, false)?;
        let first = desktop.refresh(Some((1, 1)), TEST_QUALITY, true)?;
        let moved = desktop.refresh(Some((17, 1)), TEST_QUALITY, true)?;
        assert_ne!(first, moved);
        assert_eq!(desktop.refresh(None, TEST_QUALITY, true)?, clean);
        assert!(desktop.scaled.is_empty());
        Ok(())
    }

    #[test]
    fn output_size_respects_profile_and_pixel_budget() {
        assert_eq!(fit([1920, 1080], 3840), [1920, 1080]);
        assert_eq!(fit([2160, 3840], 1920), [1080, 1920]);
        assert_eq!(fit([7680, 4320], 8192), [3840, 2160]);
        assert_eq!(fit([4096, 4096], 3840), [3000, 3000]);
        let [w, h] = fit([3799, 3545], 3840);
        assert!(w * h <= MAX_PIXELS);
    }

    #[test]
    fn capture_rotates_bgra_and_ignores_row_padding() -> Result<()> {
        let raw = [
            0, 0, 1, 255, 0, 0, 2, 255, 0, 0, 3, 255, 0, 0, 0, 0, 0, 0, 4, 255, 0, 0, 5, 255, 0, 0,
            6, 255, 0, 0, 0, 0,
        ];
        let mut desktop = DesktopImage::default();
        for (rotation, full, expected) in [
            (1, [3, 2], [1_u8, 2, 3, 4, 5, 6]),
            (2, [2, 3], [4, 1, 5, 2, 6, 3]),
            (3, [3, 2], [6, 5, 4, 3, 2, 1]),
            (4, [2, 3], [3, 6, 2, 5, 1, 4]),
        ] {
            desktop.update_pixels(&raw, [3, 2], 16, rotation, true)?;
            assert_eq!(desktop.full, full);
            assert_eq!(
                desktop.rgb,
                expected
                    .into_iter()
                    .flat_map(|r| [r, 0, 0])
                    .collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    #[test]
    fn static_desktop_resamples_from_original_on_profile_change() -> Result<()> {
        let mut desktop = DesktopImage {
            source: [3, 3],
            full: [3, 3],
            rgb: [0, 255, 0]
                .into_iter()
                .flat_map(|level| [level; 9])
                .collect(),
            ..Default::default()
        };
        let low = Quality {
            side: 2,
            ..TEST_QUALITY
        };
        assert!(desktop.refresh(None, low, false)?.is_some());
        assert_eq!(desktop.scaled, [85; 12]);
        assert!(desktop.refresh(None, low, false)?.is_none());
        assert!(desktop.refresh(None, TEST_QUALITY, false)?.is_some());
        assert_eq!(desktop.size, [3, 3]);
        assert_eq!(desktop.rgb[9..18], [255; 9]);
        Ok(())
    }

    #[test]
    fn jpeg_reduces_quality_to_fit_budget_or_skips_frame() -> Result<()> {
        let rgb: Vec<_> = (0..64 * 64 * 3).map(|n| (n * 97) as u8).collect();
        let original = encode_frame(&rgb, [64, 64], TEST_QUALITY)?.unwrap();
        let low = Quality {
            max_bytes: original.len() - 1,
            ..TEST_QUALITY
        };
        let reduced = encode_frame(&rgb, [64, 64], low)?.unwrap();
        assert!(reduced.len() <= low.max_bytes);
        let tiny = Quality {
            max_bytes: 1,
            ..TEST_QUALITY
        };
        assert!(encode_frame(&rgb, [64, 64], tiny)?.is_none());
        Ok(())
    }
}
