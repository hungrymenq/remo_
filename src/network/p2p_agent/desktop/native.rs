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
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        },
    },
};

use super::{Button, Capture, Command, Display, Quality};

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
            desktop.rgb.clear();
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
                desktop.rgb.clear();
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
        Err(DxgiError::Timeout) => return Ok(None),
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
        desktop.update(&mut frame, rotation, quality.side)?;
    } else if *pointer == previous || desktop.rgb.is_empty() {
        return Ok(None);
    }
    // При обновлении только указателя сохраняем содержимое предыдущего кадра.
    desktop.encode(*pointer, quality.jpeg).map(Some)
}

#[derive(Default)]
struct DesktopImage {
    rgb: Vec<u8>,
    with_pointer: Vec<u8>,
    size: [u32; 2],
    scale: f64,
}

impl DesktopImage {
    fn update(
        &mut self,
        frame: &mut DxgiDuplicationFrame<'_>,
        rotation: i32,
        side: u32,
    ) -> Result<()> {
        let mut buffer = frame.buffer()?;
        let (width, height, pitch) = (buffer.width(), buffer.height(), buffer.row_pitch() as usize);
        let format = buffer.format();
        let (oriented_width, oriented_height) = if matches!(rotation, 2 | 4) {
            (height, width)
        } else {
            (width, height)
        };
        ensure!(width > 0 && height > 0, "Кадр монитора пуст");
        let factor = f64::from(side) / f64::from(oriented_width.max(oriented_height));
        let target_width = (f64::from(oriented_width) * factor.min(1.0))
            .round()
            .max(1.0) as u32;
        let target_height = (f64::from(oriented_height) * factor.min(1.0))
            .round()
            .max(1.0) as u32;
        let raw = buffer.as_raw_buffer();
        ensure!(
            pitch >= width as usize * 4 && raw.len() >= pitch * height as usize,
            "Повреждён буфер захвата"
        );
        self.rgb.clear();
        self.rgb
            .reserve(target_width as usize * target_height as usize * 3);
        for row in 0..target_height {
            let y = row * oriented_height / target_height;
            for column in 0..target_width {
                let x = column * oriented_width / target_width;
                let (source_x, source_y) = match rotation {
                    2 => (y, height - 1 - x),
                    3 => (width - 1 - x, height - 1 - y),
                    4 => (width - 1 - y, x),
                    _ => (x, y),
                };
                let at = source_y as usize * pitch + source_x as usize * 4;
                if format == DxgiDuplicationFormat::Bgra8 {
                    self.rgb
                        .extend_from_slice(&[raw[at + 2], raw[at + 1], raw[at]]);
                } else {
                    self.rgb.extend_from_slice(&raw[at..at + 3]);
                }
            }
        }
        self.size = [target_width, target_height];
        self.scale = factor.min(1.0);
        Ok(())
    }

    fn encode(&mut self, pointer: Option<(i32, i32)>, quality: u8) -> Result<Vec<u8>> {
        let [width, height] = self.size;
        let rgb = if let Some((x, y)) = pointer {
            self.with_pointer.clear();
            self.with_pointer.extend_from_slice(&self.rgb);
            let x = (f64::from(x) * self.scale).round() as i32;
            let y = (f64::from(y) * self.scale).round() as i32;
            draw_pointer(&mut self.with_pointer, width, height, x, y);
            self.with_pointer.as_slice()
        } else {
            self.rgb.as_slice()
        };
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, quality).encode(
            rgb,
            width,
            height,
            ExtendedColorType::Rgb8,
        )?;
        Ok(jpeg)
    }
}

fn draw_pointer(rgb: &mut [u8], width: u32, height: u32, x: i32, y: i32) {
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
            Command::Paste { text, .. } => self.paste(&text)?,
            _ => {}
        }
        Ok(())
    }

    pub(super) fn paste_image(&self, image: arboard::ImageData<'_>) -> Result<()> {
        arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set().exclude_from_monitoring().image(image))
            .context("Не удалось записать снимок в буфер второго компьютера")?;
        self.press_paste()
    }

    fn paste(&self, text: &str) -> Result<()> {
        arboard::Clipboard::new()
            .and_then(|mut clipboard| {
                clipboard
                    .set()
                    .exclude_from_monitoring()
                    .text(windows_lines(text))
            })
            .context("Не удалось записать текст в буфер второго компьютера")?;
        self.press_paste()
    }

    fn press_paste(&self) -> Result<()> {
        let result = self.without_modifiers([
            key(VK_CONTROL, 0, false, true, false),
            key(VK_V, 0, false, true, false),
            key(VK_V, 0, false, false, false),
            key(VK_CONTROL, 0, false, false, false),
        ]);
        if result.is_err() {
            let _ = send(&[
                key(VK_V, 0, false, false, false),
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
            size: [32, 32],
            scale: 1.0,
            ..Default::default()
        };
        let clean = desktop.encode(None, 65)?;
        let first = desktop.encode(Some((1, 1)), 65)?;
        let moved = desktop.encode(Some((17, 1)), 65)?;
        assert_ne!(first, moved);
        assert_eq!(desktop.encode(None, 65)?, clean);
        Ok(())
    }
}
