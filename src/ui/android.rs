mod wifi;

use std::collections::BTreeMap;

use eframe::egui::{
    self, Color32, Context, Event, Id, Key, Pos2, Rect, Sense, TextureHandle, TextureOptions, Ui,
    pos2, vec2,
};
use nusb::{DeviceId, DeviceInfo};
use tokio::{runtime::Handle, sync::oneshot, task::JoinHandle};

use crate::{
    android::{
        self, Phase, Session, Target,
        control::{self, Point},
    },
    config::vault::{AndroidWifi, SharedVault},
    network::ssh_client::Status,
};

use super::{
    file_manager::Icon,
    session_nav::{self, Action, Card},
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PhoneId {
    Usb(DeviceId),
    Wifi(String),
}

#[derive(Default)]
pub struct Panel {
    devices: Vec<DeviceInfo>,
    scan: Option<oneshot::Receiver<anyhow::Result<Vec<DeviceInfo>>>>,
    scan_error: Option<String>,
    saved_wifi: BTreeMap<String, AndroidWifi>,
    pairing: wifi::Form,
    wifi_address: String,
    wifi_error: Option<String>,
    selected: Option<PhoneId>,
    active: Option<(PhoneId, Session)>,
    phase: Option<Phase>,
    texture: Option<TextureHandle>,
    view_aspect: Option<f32>,
    control: bool,
    terminal_input: bool,
    touch: Option<Point>,
    input_error: Option<&'static str>,
}

impl Panel {
    pub fn load_wifi(&mut self, vault: &SharedVault) {
        if let Ok(vault) = vault.try_lock() {
            self.saved_wifi.clone_from(vault.android_wifi());
        }
    }

    pub fn clear_pairing_code(&mut self) {
        self.pairing.clear_code();
    }

    pub fn wifi_picker(&mut self, ui: &mut Ui, runtime: &Handle, vault: &SharedVault) -> bool {
        if self.active.is_some() {
            ui.label("Завершите текущий сеанс Android, чтобы подключить телефон по Wi‑Fi.");
            return false;
        }
        let Some(id) = self.pairing.show(ui, runtime, vault) else {
            return false;
        };
        self.load_wifi(vault);
        self.select(PhoneId::Wifi(id.clone()));
        self.start_selected(Target::Wifi { id, address: None }, ui, runtime, vault);
        true
    }

    pub fn scan(&mut self, runtime: &Handle, ctx: &Context) {
        if self.scan.is_some() {
            return;
        }
        let (tx, rx) = oneshot::channel();
        self.scan = Some(rx);
        self.scan_error = None;
        let ctx = ctx.clone();
        runtime.spawn(async move {
            let _ = tx.send(android::devices().await);
            ctx.request_repaint();
        });
    }

    pub fn update(&mut self, runtime: &Handle, ctx: &Context, vault: Option<&SharedVault>) {
        if let Some(scan) = &mut self.scan {
            match scan.try_recv() {
                Ok(Ok(devices)) => {
                    self.devices = devices;
                    self.scan = None;
                }
                Ok(Err(error)) => {
                    self.scan_error = Some(error.to_string());
                    self.scan = None;
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.scan_error = Some("Поиск USB прерван".to_owned());
                    self.scan = None;
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if let Some((id, session)) = &mut self.active {
            let changed = session.phase.has_changed().unwrap_or(true);
            let is_usb = matches!(id, PhoneId::Usb(_));
            self.phase = Some(session.phase.borrow_and_update().clone());
            let image = session
                .frame
                .try_lock()
                .ok()
                .and_then(|mut latest| latest.take());
            if let Some(image) = image {
                if let Some(texture) = &mut self.texture
                    && texture.resolution() == image.resolution()
                {
                    texture.set(image, TextureOptions::LINEAR);
                } else {
                    self.release_input();
                    self.view_aspect = Some(view_aspect(self.view_aspect, image.resolution()));
                    self.texture =
                        Some(ctx.load_texture("экран Android", image, TextureOptions::LINEAR));
                }
            }
            if matches!(self.phase, Some(Phase::Ended(_))) {
                self.active = None;
                self.control = false;
                self.touch = None;
                self.texture = None;
                self.view_aspect = None;
                if is_usb {
                    self.scan(runtime, ctx);
                }
            }
            if !is_usb
                && changed
                && let Some(vault) = vault
            {
                self.load_wifi(vault);
            }
        }
    }

    pub fn picker(&mut self, ui: &mut Ui, runtime: &Handle, vault: &SharedVault) -> bool {
        ui.label("Включите отладку по USB на разблокированном телефоне и подключите кабель для передачи данных.");
        if ui
            .add_enabled(
                self.scan.is_none(),
                egui::Button::new("Обновить список USB"),
            )
            .clicked()
        {
            self.scan(runtime, ui.ctx());
        }
        if self.scan.is_some() {
            ui.spinner();
        } else if let Some(error) = &self.scan_error {
            ui.label(error);
        } else if self.devices.is_empty() {
            ui.label("Устройства ADB не найдены. Проверьте, виден ли интерфейс ADB в диспетчере устройств Windows.");
        }
        let mut chosen = None;
        for device in &self.devices {
            let label = device_title(device);
            if ui.button(label).clicked() {
                chosen = Some(device.clone());
            }
        }
        if let Some(device) = chosen {
            self.select(PhoneId::Usb(device.id()));
            self.start_selected(Target::Usb(Box::new(device)), ui, runtime, vault);
            return true;
        }
        false
    }

    pub fn cards(&mut self, ui: &mut Ui, compact: bool, active: bool) -> bool {
        let mut clicked = None;
        let mut disconnect = false;
        let usb = self
            .devices
            .iter()
            .map(|device| (PhoneId::Usb(device.id()), device_title(device), "USB"));
        let wifi = self
            .saved_wifi
            .iter()
            .map(|(id, device)| (PhoneId::Wifi(id.clone()), device.name.clone(), "Wi‑Fi"));
        for (id, title, transport) in usb.chain(wifi) {
            let connected = self
                .active
                .as_ref()
                .is_some_and(|(current, _)| current == &id);
            let (status, detail) = if connected {
                match self.phase {
                    Some(Phase::Streaming) => (Status::Online(0), "Трансляция"),
                    Some(Phase::Authorizing) => (Status::Connecting, "Ждёт разрешения"),
                    Some(Phase::Recovering) => (Status::Connecting, "Восстановление видео"),
                    Some(Phase::Reconnecting) => (Status::Connecting, "Переподключение"),
                    _ => (Status::Connecting, "Подключение"),
                }
            } else {
                (Status::Offline, transport)
            };
            let card = Card {
                title: &title,
                protocol: "Android",
                detail: Some(detail),
                icon: Icon::Phone,
                status,
                selected: active && self.selected.as_ref() == Some(&id),
            };
            match ui
                .push_id(("Android", &id), |ui| card.show(ui, compact))
                .inner
            {
                Some(Action::Select) => {
                    clicked = Some(id);
                }
                Some(Action::Disconnect) => {
                    disconnect = true;
                }
                None => {}
            }
        }
        if disconnect {
            self.release_input();
            if let Some((_, session)) = &self.active {
                session.cancel.cancel();
            }
        }
        if let Some(id) = clicked {
            self.select(id);
            return true;
        }
        false
    }

    fn select(&mut self, id: PhoneId) {
        self.release_input();
        if self.selected.as_ref() != Some(&id) {
            self.wifi_address.clear();
            self.wifi_error = None;
            if matches!(self.phase, Some(Phase::Ended(_))) {
                self.phase = None;
            }
        }
        self.selected = Some(id);
    }

    fn start_selected(&mut self, target: Target, ui: &Ui, runtime: &Handle, vault: &SharedVault) {
        if self.active.is_some() {
            return;
        }
        self.texture = None;
        self.view_aspect = None;
        self.control = false;
        self.terminal_input = false;
        self.input_error = None;
        self.phase = Some(Phase::Connecting);
        if let Some(id) = &self.selected {
            self.active = Some((
                id.clone(),
                android::start(runtime, ui.ctx().clone(), target, vault.clone()),
            ));
        }
    }

    pub fn release_input(&mut self) {
        if let Some(point) = self.touch.take() {
            self.send(control::touch(1, point));
        }
    }

    pub fn shutdown(&mut self) -> Option<JoinHandle<()>> {
        self.release_input();
        let (_, session) = self.active.take()?;
        session.cancel.cancel();
        Some(session.task)
    }

    fn send(&mut self, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        if let Some((_, session)) = &self.active
            && session.input.try_send(data).is_err()
        {
            self.control = false;
            self.input_error =
                Some("Телефон перестал принимать управление. Подключитесь повторно.");
            // Закрытие канала отменяет незавершённый жест на телефоне.
            session.cancel.cancel();
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        runtime: &Handle,
        vault: &SharedVault,
        fullscreen: bool,
        input_blocked: bool,
    ) -> bool {
        let viewing = self
            .active
            .as_ref()
            .is_some_and(|(current, _)| Some(current) == self.selected.as_ref());
        let live = viewing && matches!(self.phase, Some(Phase::Streaming));
        let toggle = !fullscreen
            && session_nav::toolbar(ui, |ui| {
                let compact = ui.available_width() < 800.0;
                ui.strong(if compact {
                    "Экран"
                } else {
                    "Экран Android"
                });
                if viewing {
                    ui.separator();
                    let label = if compact {
                        "Ввод"
                    } else {
                        "Управление"
                    };
                    if ui
                        .add_enabled(live, egui::Checkbox::new(&mut self.control, label))
                        .on_hover_text("Передавать мышь и клавиатуру телефону")
                        .changed()
                    {
                        self.release_input();
                    }
                    ui.add_enabled_ui(live && self.control, |ui| {
                        if compact {
                            ui.menu_button("Кнопки", |ui| self.navigation(ui));
                        } else {
                            self.navigation(ui);
                        }
                    });
                    self.display_controls(ui);
                    if session_nav::icon_button(ui, Icon::Close, "Отключить Android", true)
                        .clicked()
                    {
                        self.release_input();
                        if let Some((_, session)) = &self.active {
                            session.cancel.cancel();
                        }
                    }
                    let fullscreen = if compact {
                        "F11"
                    } else {
                        "Полный экран"
                    };
                    ui.add_enabled(live, egui::Button::new(fullscreen))
                        .on_hover_text("Полный экран · F11")
                        .clicked()
                } else {
                    false
                }
            });
        if viewing && self.texture.is_some() {
            self.canvas(ui, live && self.control && !input_blocked);
        } else if viewing {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(match self.phase {
                    Some(Phase::Authorizing) => "Разблокируйте телефон и подтвердите запрос отладки USB. Для повторного входа разрешите этому компьютеру отладку постоянно.",
                    Some(Phase::Starting) => "Запускаю передачу экрана…",
                    Some(Phase::Recovering) => "Восстанавливаю видео…",
                    Some(Phase::Reconnecting) => "Переподключаю к телефону по Wi‑Fi…",
                    _ => "Подключаю телефон…",
                });
            });
        } else {
            if let Some(error) = self.input_error {
                ui.label(error);
            } else if let Some(Phase::Ended(message)) = &self.phase {
                ui.label(message);
            }
            self.connect_selected(ui, runtime, vault);
        }
        toggle
    }

    fn connect_selected(&mut self, ui: &mut Ui, runtime: &Handle, vault: &SharedVault) {
        if self.active.is_some() {
            ui.label("Завершите текущий сеанс Android, чтобы подключить этот телефон.");
            return;
        }
        match self.selected.clone() {
            Some(PhoneId::Wifi(id)) => {
                let Some(device) = self.saved_wifi.get(&id) else {
                    return;
                };
                ui.label(&device.name);
                ui.label("Адрес с главного экрана беспроводной отладки");
                wifi::field(
                    ui,
                    egui::TextEdit::singleline(&mut self.wifi_address)
                        .hint_text("Пусто для поиска в сети"),
                );
                if ui.button("Подключиться по Wi‑Fi").clicked() {
                    match wifi::optional_address(&self.wifi_address) {
                        Ok(address) => {
                            self.wifi_error = None;
                            self.start_selected(Target::Wifi { id, address }, ui, runtime, vault);
                        }
                        Err(error) => self.wifi_error = Some(error.to_string()),
                    }
                }
                if let Some(error) = &self.wifi_error {
                    ui.label(error);
                }
            }
            Some(PhoneId::Usb(id)) => {
                if let Some(device) = self.devices.iter().find(|device| device.id() == id) {
                    ui.label(device_title(device));
                    if ui.button("Подключиться по USB").clicked() {
                        self.start_selected(
                            Target::Usb(Box::new(device.clone())),
                            ui,
                            runtime,
                            vault,
                        );
                    }
                } else {
                    ui.label("Подключите телефон и обновите список Android по USB.");
                    if ui.button("Обновить список USB").clicked() {
                        self.scan(runtime, ui.ctx());
                    }
                }
            }
            None => {
                ui.label("Выберите Android через «+ Добавить» или в списке подключений.");
            }
        }
    }

    fn navigation(&mut self, ui: &mut Ui) {
        for (label, code) in [("Назад", 4), ("Домой", 3), ("Недавние", 187)] {
            if ui.button(label).clicked() {
                self.send(control::key(code, 0, 0));
            }
        }
        ui.checkbox(&mut self.terminal_input, "Терминал")
            .on_hover_text("Вводить текст через буфер обмена телефона. Используйте при дублировании букв. Буфер телефона заменяется при вводе.");
    }

    pub fn display_controls(&self, ui: &mut Ui) {
        if let Some((id, session)) = &self.active
            && Some(id) == self.selected.as_ref()
        {
            ui.menu_button("Дисплей", |ui| {
                for (label, on) in [("Погасить дисплей", false), ("Включить дисплей", true)]
                {
                    if ui.button(label).clicked() {
                        session.display_power.send_replace(Some(on));
                        ui.close();
                    }
                }
            })
            .response
            .on_hover_text("Управлять физическим дисплеем телефона во время трансляции");
        }
    }

    fn canvas(&mut self, ui: &mut Ui, interactive: bool) {
        let Some(texture) = &self.texture else { return };
        let region = ui.allocate_space(ui.available_size().max(vec2(1.0, 1.0))).1;
        let native = texture.resolution_vec2();
        let aspect = self.view_aspect.unwrap_or(native.x / native.y);
        let rect = video_rect(region, aspect);
        ui.painter().image(
            texture.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        if let Some(message) = match self.phase {
            Some(Phase::Recovering) => Some("Восстанавливаю видео…"),
            Some(Phase::Reconnecting) => Some("Переподключаю к телефону по Wi‑Fi…"),
            Some(Phase::Starting) => Some("Запускаю передачу экрана…"),
            _ => None,
        } {
            let galley = ui.painter().layout_no_wrap(
                message.to_owned(),
                egui::TextStyle::Small.resolve(ui.style()),
                ui.visuals().text_color(),
            );
            let position = region.min + vec2(12.0, 10.0);
            let background = Rect::from_min_size(position, galley.size()).expand2(vec2(6.0, 3.0));
            ui.painter()
                .rect_filled(background, 5, ui.visuals().window_fill());
            ui.painter()
                .galley(position, galley, ui.visuals().text_color());
        }
        let id = Id::unique("ввод Android");
        if !interactive || !ui.input(|input| input.focused) {
            self.release_input();
            ui.memory_mut(|memory| memory.surrender_focus(id));
            return;
        }
        let hit = ui.interact(rect, id, Sense::click_and_drag());
        if hit.clicked() {
            hit.request_focus();
        }
        if hit.has_focus() {
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                )
            });
        }
        let at = |pos: Pos2| Point {
            x: ((pos.x - rect.left()) * native.x / rect.width()).clamp(0.0, native.x - 1.0) as u32,
            y: ((pos.y - rect.top()) * native.y / rect.height()).clamp(0.0, native.y - 1.0) as u32,
            width: native.x as u16,
            height: native.y as u16,
        };
        let mut bytes = Vec::new();
        let events = ui.input(|input| input.events.clone());
        let has_paste = events.iter().any(|event| matches!(event, Event::Paste(_)));
        for event in normalize_text_events(events) {
            match event {
                Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    ..
                } if rect.contains(pos) && hit.contains_pointer() => {
                    hit.request_focus();
                    if let Some(previous) = self.touch.replace(at(pos)) {
                        bytes.extend(control::touch(1, previous));
                    }
                    bytes.extend(control::touch(0, at(pos)));
                }
                Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    ..
                } if self.touch.take().is_some() => bytes.extend(control::touch(1, at(pos))),
                Event::PointerMoved(pos) if self.touch.is_some() => {
                    self.touch = Some(at(pos));
                    bytes.extend(control::touch(2, at(pos)));
                }
                Event::PointerGone => {
                    if let Some(point) = self.touch.take() {
                        bytes.extend(control::touch(1, point));
                    }
                }
                Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Secondary,
                    pressed: false,
                    ..
                } if rect.contains(pos) && hit.contains_pointer() => {
                    bytes.extend(control::key(4, 0, 0))
                }
                Event::MouseWheel { unit, delta, .. } if hit.contains_pointer() => {
                    if let Some(pos) = ui.input(|input| input.pointer.hover_pos()) {
                        let scale = if unit == egui::MouseWheelUnit::Point {
                            1.0 / 40.0
                        } else {
                            1.0
                        };
                        bytes.extend(control::scroll(at(pos), delta.x * scale, delta.y * scale));
                    }
                }
                Event::Text(ref value) | Event::Ime(egui::ImeEvent::Commit(ref value))
                    if hit.has_focus() =>
                {
                    bytes.extend(control::text(value, self.terminal_input))
                }
                Event::Copy if hit.has_focus() && self.terminal_input => {
                    bytes.extend(control::key(31, 0, 1 << 12))
                }
                Event::Cut if hit.has_focus() && self.terminal_input => {
                    bytes.extend(control::key(52, 0, 1 << 12))
                }
                Event::Paste(ref value) if hit.has_focus() => {
                    bytes.extend(control::text(value, true))
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    repeat,
                    modifiers,
                } if hit.has_focus() => {
                    if modifiers.ctrl
                        && physical_key.unwrap_or(key) == Key::V
                        && !has_paste
                        && !repeat
                    {
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                    } else if let Some(code) = keycode(key, physical_key, modifiers) {
                        let meta = u32::from(modifiers.shift)
                            | (u32::from(modifiers.alt) << 1)
                            | (u32::from(modifiers.ctrl) << 12);
                        bytes.extend(control::key(code, u32::from(repeat), meta));
                    }
                }
                _ => {}
            }
        }
        self.send(bytes);
    }
}

fn normalize_text_events(events: Vec<Event>) -> impl Iterator<Item = Event> {
    // Один ввод может прийти как подтверждение IME и обычный текст.
    // Сохраняем реальные повторы, включая две одинаковые буквы подряд.
    let mut events = events.into_iter().peekable();
    let mut after_press = false;
    std::iter::from_fn(move || {
        let event = events.next()?;
        events.next_if(|next| match (&event, next) {
            (Event::Text(a), Event::Text(b)) if after_press => a == b,
            (Event::Ime(egui::ImeEvent::Commit(a)), Event::Text(b))
            | (Event::Text(a), Event::Ime(egui::ImeEvent::Commit(b))) => a == b,
            _ => false,
        });
        after_press = matches!(event, Event::Key { pressed: true, .. });
        Some(event)
    })
}

fn view_aspect(previous: Option<f32>, [width, height]: [usize; 2]) -> f32 {
    let current = width as f32 / height as f32;
    // Округление размера кодировщиком может немного изменить пропорции кадра.
    previous
        .filter(|aspect| (current / aspect - 1.0).abs() < 0.03)
        .unwrap_or(current)
}

fn video_rect(region: Rect, aspect: f32) -> Rect {
    let width = region.width().min(region.height() * aspect);
    Rect::from_center_size(region.center(), vec2(width, width / aspect))
}

fn device_title(device: &DeviceInfo) -> String {
    let product = device
        .product_string()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("Телефон Android");
    // Номер порта позволяет различать одинаковые телефоны в одном списке.
    let address = device.device_address();
    format!("{product} · USB {address}")
}

fn keycode(key: Key, physical: Option<Key>, modifiers: egui::Modifiers) -> Option<u32> {
    Some(match key {
        Key::Backspace => 67,
        Key::Delete => 112,
        Key::Enter => 66,
        Key::Tab => 61,
        Key::Escape => 111,
        Key::Home => 122,
        Key::End => 123,
        Key::PageUp => 92,
        Key::PageDown => 93,
        Key::ArrowUp => 19,
        Key::ArrowDown => 20,
        Key::ArrowLeft => 21,
        Key::ArrowRight => 22,
        _ if modifiers.ctrl || modifiers.alt => match physical.unwrap_or(key) {
            Key::A => 29,
            Key::C => 31,
            Key::F => 34,
            Key::S => 47,
            Key::X => 52,
            Key::Y => 53,
            Key::Z => 54,
            // Alt+V доступно как сочетание. Ctrl+V приходит событием Paste.
            Key::V if !modifiers.ctrl => 50,
            _ => return None,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_keys_emit_text_once_per_press() {
        for (key, value) in [(Key::A, "a"), (Key::Num1, "1"), (Key::Z, "я")] {
            let press = Event::Key {
                key,
                physical_key: Some(key),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            let text = Event::Text(value.into());
            let input = vec![
                press.clone(),
                text.clone(),
                text.clone(),
                press.clone(),
                text.clone(),
            ];
            assert_eq!(
                normalize_text_events(input).collect::<Vec<_>>(),
                [press.clone(), text.clone(), press, text]
            );
            assert_eq!(keycode(key, Some(key), egui::Modifiers::NONE), None);
        }
    }

    #[test]
    fn one_ime_commit_keeps_intentional_repeats() {
        let text = Event::Text("я".into());
        let commit = Event::Ime(egui::ImeEvent::Commit("я".into()));
        let events = vec![text.clone(), commit.clone(), text.clone()];
        assert_eq!(
            normalize_text_events(events).collect::<Vec<_>>(),
            [text.clone(), text.clone()]
        );
        let events = vec![commit.clone(), text.clone(), text.clone()];
        assert_eq!(
            normalize_text_events(events).collect::<Vec<_>>(),
            [commit, text]
        );
    }

    #[test]
    fn fallback_resolution_keeps_the_same_rect_and_rotation_refits() {
        let window = Rect::from_min_size(pos2(10.0, 40.0), vec2(1160.0, 960.0));
        let before = view_aspect(None, [460, 1024]);
        let fallback = view_aspect(Some(before), [360, 800]);
        assert_eq!(video_rect(window, before), video_rect(window, fallback));
        let landscape = video_rect(window, view_aspect(Some(fallback), [800, 360]));
        assert!(landscape.width() > landscape.height());
        assert_eq!(landscape.center(), window.center());
    }
}
