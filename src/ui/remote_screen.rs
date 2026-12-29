use std::collections::HashSet;

use eframe::egui::{
    self, Color32, Event, EventFilter, FontId, Key, Modifiers, PointerButton, Rect, Sense,
    TextureHandle, Ui, pos2, vec2,
};
use quinn::Connection;
use tokio::runtime::Handle;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

use crate::config::DesktopQuality;
use crate::network::p2p_agent::desktop::{
    Button, Command, Display, MAX_PASTE, Notice, Picture, Viewer, clipboard_sequence, text_hash,
    write_copy,
};

#[derive(Default)]
pub struct Screen {
    profiles: bool,
    requested: Option<DesktopQuality>,
    viewer: Option<Viewer>,
    texture: Option<TextureHandle>,
    live: bool,
    displays: Vec<Display>,
    monitor: u16,
    may_control: bool,
    clipboard: bool,
    input: Controls,
    state: String,
}

impl Screen {
    pub fn start(&mut self, link: &Connection, runtime: &Handle, ctx: &egui::Context) {
        if self.viewer.is_none() {
            self.viewer = Some(Viewer::start(link.clone(), runtime, ctx.clone()));
            self.state = "Открываю рабочий стол…".to_owned();
        }
    }

    pub fn stop(&mut self) {
        self.profiles = false;
        self.requested = None;
        self.viewer = None;
        self.texture = None;
        self.live = false;
        self.displays.clear();
        self.monitor = 0;
        self.input = Controls::default();
        self.may_control = false;
        self.clipboard = false;
    }

    pub fn update(&mut self, ctx: &egui::Context, quality: DesktopQuality) {
        let Some(viewer) = &self.viewer else { return };
        let mut done = viewer.set_visible(true)
            && self.input.enabled
            && self.input.revision.is_some()
            && !self.input.configure_control(viewer);
        for notice in viewer.notices.try_iter() {
            match notice {
                Notice::Ready {
                    displays,
                    control,
                    clipboard,
                    clipboard_png,
                    copy_text,
                    clipboard_changes,
                    quality_profiles,
                } => {
                    self.profiles = quality_profiles;
                    self.displays = displays;
                    self.may_control = control;
                    self.clipboard = clipboard;
                    self.input.clipboard_png = clipboard_png;
                    self.input.copy_text = copy_text && control;
                    self.input.revision = (clipboard_changes && control).then_some(0);
                    self.state = "Ожидаю изображение…".to_owned();
                }
                Notice::Status(_) => {}
                Notice::ClipboardChanged {
                    revision,
                    local_sequence,
                } => {
                    // При смене монитора первый кадр может прийти после номера.
                    if self.may_control && self.input.enabled {
                        self.input.remote_changed(revision, local_sequence);
                    }
                }
                Notice::Copied(request, text) => {
                    if self.live && self.may_control && self.input.enabled {
                        self.input.accept_copy(request, &text);
                    }
                }
                Notice::PasteError => {
                    self.input.paste_notice = Some(
                        "Не удалось подготовить снимок. Выберите меньшую область (PNG до 16 МиБ).",
                    );
                }
                Notice::End(text) => {
                    self.state = text;
                    done = true;
                }
            }
        }
        if !done && self.profiles && self.requested != Some(quality) {
            done = !viewer.send(Command::Quality(quality));
            self.requested = Some(quality);
        }
        if done {
            self.stop();
            return;
        }
        let picture = viewer.take_picture();
        self.present(ctx, picture);
    }

    fn present(&mut self, ctx: &egui::Context, picture: Option<Picture>) {
        match picture {
            Some(Picture::Frame(frame)) if frame.display == self.monitor => {
                let options = egui::TextureOptions {
                    mipmap_mode: Some(egui::TextureFilter::Linear),
                    ..egui::TextureOptions::LINEAR
                };
                if let Some(texture) = &mut self.texture {
                    if texture.resolution() == frame.image.resolution() {
                        texture.set_partial([0, 0], frame.image, options);
                    } else {
                        texture.set(frame.image, options);
                    }
                } else {
                    self.texture =
                        Some(ctx.load_texture("Экран второго компьютера", frame.image, options));
                }
                self.live = true;
                self.state.clear();
            }
            Some(Picture::Paused(text)) => {
                self.live = false;
                self.state = text;
                self.release_input();
            }
            _ => {}
        }
    }

    pub fn release_input(&mut self) {
        if let Some(viewer) = &self.viewer {
            self.input.release(viewer);
        }
    }

    pub fn hide(&mut self) {
        self.input.pending_copy = None;
        if let Some(viewer) = &self.viewer {
            self.input.release(viewer);
            if viewer.set_visible(false) && self.input.enabled && self.input.revision.is_some() {
                viewer.send(Command::Control(false));
            }
        }
    }

    pub fn select_monitor(&mut self, ui: &mut Ui, compact: bool) {
        let Some(viewer) = &self.viewer else { return };
        if self.displays.is_empty() {
            return;
        }
        let previous = self.monitor;
        egui::ComboBox::from_id_salt("удалённый монитор")
            .width(if compact { 84.0 } else { 110.0 })
            .selected_text(format!("Монитор {}", self.monitor + 1))
            .show_ui(ui, |ui| {
                for (index, display) in self.displays.iter().enumerate() {
                    let label = format!(
                        "Монитор {} · {}×{}",
                        index + 1,
                        display.width,
                        display.height
                    );
                    ui.selectable_value(&mut self.monitor, index as u16, label)
                        .on_hover_text(&display.name);
                }
            });
        if previous != self.monitor {
            self.input.pending_copy = None;
            self.input.release(viewer);
            self.live = false;
            self.state = "Переключаю монитор…".to_owned();
            if !viewer.send(Command::Select(self.monitor)) {
                self.disconnected();
            }
        }
    }

    pub fn paste_menu(&mut self, ui: &mut Ui, compact: bool) {
        if !self.may_control {
            return;
        }
        let source = &mut self.input.source;
        let title = match *source {
            PasteSource::Auto if compact => "Ctrl+V",
            PasteSource::Auto => "Вставить",
            PasteSource::Local => "ПК 1",
            PasteSource::Remote => "ПК 2",
        };
        ui.menu_button(title, |ui| {
            ui.strong("Источник для Ctrl+V");
            for (mode, label) in [
                (PasteSource::Auto, "Автоматически"),
                (PasteSource::Local, "ПК 1 · Основной"),
                (PasteSource::Remote, "ПК 2 · Удалённый"),
            ] {
                if ui.selectable_value(source, mode, label).clicked() {
                    self.input.paste_notice = None;
                    ui.close();
                }
            }
        });
    }

    pub fn controls(&mut self, ui: &mut Ui, compact: bool) {
        let Some(viewer) = &self.viewer else { return };
        if ui
            .add_enabled(
                self.input.enabled,
                egui::Checkbox::new(
                    &mut self.input.physical,
                    if compact {
                        "Физ."
                    } else {
                        "Физ. клавиши"
                    },
                ),
            )
            .on_hover_text("Физические клавиши используют раскладку второго компьютера")
            .changed()
        {
            self.input.release(viewer);
        }
        if ui
            .add_enabled(
                self.may_control && self.live,
                egui::Checkbox::new(
                    &mut self.input.enabled,
                    if compact {
                        "Ввод"
                    } else {
                        "Управление"
                    },
                ),
            )
            .on_hover_text("Передавать мышь и клавиатуру")
            .changed()
        {
            self.input.release(viewer);
            self.input.pending_copy = None;
            if !self.input.configure_control(viewer) {
                self.disconnected();
            }
        }
    }

    fn disconnected(&mut self) {
        self.state = "Рабочий стол отключён".to_owned();
        self.stop();
    }

    pub fn show(&mut self, ui: &mut Ui, link: &Connection, runtime: &Handle, input_blocked: bool) {
        let Some(viewer) = &self.viewer else {
            if !self.state.is_empty() {
                ui.label(&self.state);
            }
            if ui.button("Начать просмотр").clicked() {
                self.start(link, runtime, ui.ctx());
            }
            return;
        };
        if let Some(texture) = &self.texture {
            let available = ui.available_size().max(egui::vec2(1.0, 1.0));
            let region = ui.allocate_space(available).1;
            let native = texture.resolution_vec2();
            let rect = fit_screen(
                region,
                native,
                ui.ctx().pixels_per_point(),
                self.requested == Some(DesktopQuality::Sharp),
            );
            ui.painter()
                .rect_filled(region, 6.0, Color32::from_rgb(12, 11, 16));
            ui.painter().image(
                texture.id(),
                rect,
                Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                Color32::WHITE,
            );
            let hit = ui.interact(
                rect,
                ui.scope_id().with("ввод в удалённое окно"),
                Sense::click_and_drag(),
            );
            if self.live
                && !input_blocked
                && self.input.enabled
                && !self
                    .input
                    .process(ui, viewer, rect, hit, self.monitor, self.clipboard)
            {
                self.disconnected();
            } else if let Some(message) = if self.live {
                self.input.paste_notice
            } else {
                Some(self.state.as_str())
            } {
                let painter = ui.painter_at(region);
                let note = painter.layout_no_wrap(
                    message.to_owned(),
                    FontId::proportional(13.0),
                    Color32::WHITE,
                );
                let position = region.min + vec2(12.0, 10.0);
                painter.rect_filled(
                    Rect::from_min_size(position, note.size()).expand(5.0),
                    5.0,
                    Color32::from_black_alpha(190),
                );
                painter.galley(position, note, Color32::WHITE);
            }
        } else {
            ui.label(&self.state);
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum PasteSource {
    #[default]
    Auto,
    Local,
    Remote,
}

#[derive(Default)]
struct Controls {
    copy_text: bool,
    copy_id: u64,
    pending_copy: Option<(u64, u32, std::time::Instant)>,
    synced: Option<(u32, [u8; 32])>,
    source: PasteSource,
    remote_copy: Option<u32>,
    revision: Option<u64>,
    clipboard_png: bool,
    encoding: std::sync::Weak<egui::ColorImage>,
    paste_handled: bool,
    enabled: bool,
    physical: bool,
    focused: bool,
    modifiers: [bool; 3],
    keys: HashSet<Key>,
    buttons: HashSet<Button>,
    paste_notice: Option<&'static str>,
}

impl Controls {
    fn configure_control(&mut self, viewer: &Viewer) -> bool {
        if self.enabled && self.revision.is_some() {
            self.revision = Some(0);
            viewer.send(Command::ControlWithClipboard)
        } else {
            viewer.send(Command::Control(self.enabled))
        }
    }

    fn remote_changed(&mut self, revision: u64, local_sequence: u32) {
        if self.revision.is_none() {
            return;
        }
        self.revision = Some(revision);
        // Начало управления подтверждает сброс номера после скрытия экрана.
        // Само по себе оно не меняет выбранный буфер.
        if revision == 0 {
            return;
        }
        // Пока ответ на Ctrl+C в пути, на основном ПК уже могли скопировать
        // новый текст. Номер на момент команды в этом случае приоритетнее.
        let baseline = self
            .pending_copy
            .filter(|(_, _, start)| start.elapsed().as_secs() < 5)
            .map_or(local_sequence, |(_, sequence, _)| sequence);
        self.remote_copy = Some(baseline);
    }

    fn copy(&mut self, viewer: &Viewer, cut: bool) -> bool {
        let sequence = clipboard_sequence();
        self.remote_copy = Some(sequence);
        self.paste_notice = None;
        if !self.copy_text {
            return self.shortcut(viewer, if cut { VK_X } else { VK_C });
        }
        self.copy_id = self.copy_id.wrapping_add(1);
        self.pending_copy = Some((self.copy_id, sequence, std::time::Instant::now()));
        viewer.send(Command::Copy {
            request: self.copy_id,
            cut,
        })
    }

    fn accept_copy(&mut self, request: u64, text: &str) {
        let Some((id, sequence, start)) = self.pending_copy else {
            return;
        };
        if request != id {
            return;
        }
        self.pending_copy = None;
        if start.elapsed().as_secs() >= 5 || clipboard_sequence() != sequence {
            return;
        }
        let hash = text_hash(text);
        if self.synced == Some((sequence, hash)) {
            return;
        }
        match write_copy(sequence, text) {
            Ok(updated) => {
                self.remote_copy = Some(updated);
                self.synced = Some((updated, hash));
            }
            Err(_) => self.paste_notice = Some("Не удалось обновить буфер основного ПК."),
        }
    }

    fn use_remote(&self, current: u32) -> bool {
        match self.source {
            // Уведомление о смене буфера и ответ Ctrl+C могут попасть в один
            // кадр. Собственная запись на ПК 1 не должна менять источник.
            PasteSource::Auto => {
                self.remote_copy == Some(current)
                    || self.synced.is_some_and(|(sequence, _)| sequence == current)
            }
            PasteSource::Local => false,
            PasteSource::Remote => true,
        }
    }

    fn paste(&mut self, viewer: &Viewer, event: Event, clipboard: bool) -> bool {
        self.paste_handled = true;
        self.paste_notice = None;
        if self.use_remote(clipboard_sequence()) {
            return self.shortcut(viewer, VK_V);
        }
        let revision = if self.source == PasteSource::Auto {
            self.revision
        } else {
            None
        };
        let command = match event {
            Event::Paste(text) if text.len() > MAX_PASTE => {
                self.paste_notice = Some("Для вставки выберите не более 256 КиБ текста.");
                return true;
            }
            Event::Paste(text) if !text.is_empty() => Command::Paste {
                text,
                clipboard,
                revision,
            },
            Event::PasteImage(_) if !self.clipboard_png => {
                self.paste_notice = Some("Для вставки снимков обновите remote-nexus на втором ПК.");
                return true;
            }
            Event::PasteImage(image) => {
                if self.encoding.strong_count() != 0 {
                    self.paste_notice =
                        Some("Предыдущий снимок ещё обрабатывается. Повторите вставку.");
                    return true;
                }
                self.encoding = std::sync::Arc::downgrade(&image);
                Command::EncodeImage(image, revision)
            }
            _ => return true,
        };
        self.sync_modifiers(viewer, Modifiers::NONE) && viewer.send(command)
    }

    fn finish_paste(&mut self, viewer: &Viewer, ctrl: bool) -> bool {
        if std::mem::take(&mut self.paste_handled)
            || !ctrl
            || !self.use_remote(clipboard_sequence())
        {
            return true;
        }
        self.paste_notice = None;
        self.shortcut(viewer, VK_V)
    }

    fn release(&mut self, viewer: &Viewer) {
        if self.focused || !self.keys.is_empty() || !self.buttons.is_empty() {
            viewer.send(Command::Release);
        }
        self.focused = false;
        self.paste_handled = false;
        self.modifiers = [false; 3];
        self.keys.clear();
        self.buttons.clear();
    }

    fn process(
        &mut self,
        ui: &Ui,
        viewer: &Viewer,
        rect: Rect,
        hit: egui::Response,
        monitor: u16,
        clipboard: bool,
    ) -> bool {
        let (window_focused, events, current_modifiers, hover) = ui.input(|input| {
            (
                input.focused,
                input.events.clone(),
                input.modifiers,
                input.pointer.hover_pos(),
            )
        });
        let hovered = hit.contains_pointer();
        if window_focused && hovered && events.iter().any(|event| {
            matches!(event, Event::PointerButton { pressed: true, pos, .. } if rect.contains(*pos))
        }) {
            hit.request_focus();
        }
        if !window_focused || !hit.has_focus() {
            self.release(viewer);
            return true;
        }
        self.focused = true;
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                hit.id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            )
        });

        // Движения до события кнопки заменяет точная позиция самого события.
        let mut motion = None;
        for event in events {
            let keep = match event {
                Event::PointerMoved(pos)
                    if (hovered && rect.contains(pos)) || !self.buttons.is_empty() =>
                {
                    motion = Some(normalize(rect, pos));
                    true
                }
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } if (pressed && hovered && rect.contains(pos))
                    || (!pressed && self.buttons.contains(&button_kind(button))) =>
                {
                    let button = button_kind(button);
                    if pressed {
                        self.buttons.insert(button);
                    } else {
                        self.buttons.remove(&button);
                    }
                    let (x, y) = normalize(rect, pos);
                    motion = None;
                    self.sync_modifiers(viewer, modifiers)
                        && viewer.send(Command::Button {
                            display: monitor,
                            x,
                            y,
                            button,
                            down: pressed,
                        })
                }
                Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } if hovered => {
                    if let Some(pos) = hover.filter(|pos| rect.contains(*pos)) {
                        let (x, y) = normalize(rect, pos);
                        let factor = match unit {
                            egui::MouseWheelUnit::Point => 3.0,
                            egui::MouseWheelUnit::Line => 120.0,
                            egui::MouseWheelUnit::Page => 720.0,
                        };
                        self.sync_modifiers(viewer, modifiers)
                            && viewer.send(Command::Scroll {
                                display: monitor,
                                x,
                                y,
                                horizontal: (-delta.x * factor).round() as i16,
                                vertical: (delta.y * factor).round() as i16,
                            })
                    } else {
                        true
                    }
                }
                // Если платформа передала физическую клавишу вместо Copy/Cut,
                // не теряем выбор источника при русской раскладке.
                Event::Key {
                    key,
                    physical_key,
                    pressed: true,
                    modifiers,
                    repeat,
                    ..
                } if modifiers.ctrl
                    && !modifiers.alt
                    && !modifiers.shift
                    && matches!(physical_key.unwrap_or(key), Key::C | Key::X) =>
                {
                    repeat || self.copy(viewer, physical_key.unwrap_or(key) == Key::X)
                }
                // При пустом буфере egui поглощает нажатие Ctrl+V и выдаёт
                // только отпускание V. Не повторяем уже обработанную вставку.
                Event::Key {
                    key,
                    physical_key,
                    pressed: false,
                    modifiers,
                    ..
                } if physical_key.unwrap_or(key) == Key::V && !self.keys.contains(&Key::V) => {
                    self.finish_paste(viewer, modifiers.ctrl)
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    modifiers,
                    ..
                } => {
                    let physical_key = physical_key.unwrap_or(key);
                    let shortcuts = modifiers.ctrl || modifiers.alt;
                    let mapped = if self.physical || shortcuts {
                        physical_key
                    } else {
                        key
                    };
                    let should_send = if pressed {
                        self.physical || shortcuts || command_key(mapped)
                    } else {
                        self.keys.contains(&mapped) || self.keys.contains(&physical_key)
                    };
                    let mapped = if !pressed && self.keys.contains(&physical_key) {
                        physical_key
                    } else {
                        mapped
                    };
                    if should_send && let Some((code, extended)) = virtual_key(mapped) {
                        if pressed {
                            self.keys.insert(mapped);
                        } else {
                            self.keys.remove(&mapped);
                        }
                        self.sync_modifiers(viewer, modifiers)
                            && viewer.send(Command::Key {
                                code,
                                extended,
                                down: pressed,
                            })
                    } else {
                        true
                    }
                }
                Event::Text(text) | Event::Ime(egui::ImeEvent::Commit(text)) if !self.physical => {
                    send_text(viewer, &text)
                }
                Event::Paste(_) | Event::PasteImage(_) => self.paste(viewer, event, clipboard),
                Event::Copy | Event::Cut => self.copy(viewer, matches!(event, Event::Cut)),
                _ => true,
            };
            if !keep {
                return false;
            }
        }
        self.sync_modifiers(viewer, current_modifiers)
            && motion.is_none_or(|(x, y)| {
                viewer.send(Command::Move {
                    display: monitor,
                    x,
                    y,
                })
            })
    }

    fn sync_modifiers(&mut self, viewer: &Viewer, modifiers: Modifiers) -> bool {
        let next = [modifiers.ctrl, modifiers.alt, modifiers.shift];
        for (index, code) in [VK_CONTROL, VK_MENU, VK_SHIFT].into_iter().enumerate() {
            if self.modifiers[index] != next[index]
                && !viewer.send(Command::Key {
                    code,
                    extended: false,
                    down: next[index],
                })
            {
                return false;
            }
        }
        self.modifiers = next;
        true
    }

    fn shortcut(&mut self, viewer: &Viewer, code: u16) -> bool {
        self.sync_modifiers(viewer, Modifiers::CTRL)
            && viewer.send(Command::Key {
                code,
                extended: false,
                down: true,
            })
            && viewer.send(Command::Key {
                code,
                extended: false,
                down: false,
            })
    }
}

fn send_text(viewer: &Viewer, text: &str) -> bool {
    let mut text = text;
    while !text.is_empty() {
        let end = text.floor_char_boundary(text.len().min(1200));
        let (chunk, remaining) = text.split_at(end);
        if !viewer.send(Command::Text(chunk.to_owned())) {
            return false;
        }
        text = remaining;
    }
    true
}

fn fit_screen(region: Rect, native: egui::Vec2, ppp: f32, sharp: bool) -> Rect {
    // Границы текстуры и область ввода лежат на одних физических пикселях.
    let min = (region.min.to_vec2() * ppp).ceil();
    let available = ((region.max.to_vec2() * ppp).floor() - min).max(vec2(1., 1.));
    let scale = (available.x / native.x).min(available.y / native.y);
    let scale = if sharp { scale.min(1.) } else { scale };
    let size = (native * scale).round().max(vec2(1., 1.));
    let start = min + ((available - size) * 0.5).floor();
    Rect::from_min_size((start / ppp).to_pos2(), size / ppp)
}

fn normalize(rect: Rect, pos: egui::Pos2) -> (u16, u16) {
    let scale = |fraction: f32| (fraction.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16;
    (
        scale((pos.x - rect.left()) / rect.width()),
        scale((pos.y - rect.top()) / rect.height()),
    )
}

fn button_kind(value: PointerButton) -> Button {
    match value {
        PointerButton::Primary => Button::Left,
        PointerButton::Secondary => Button::Right,
        PointerButton::Middle => Button::Middle,
        PointerButton::Extra1 => Button::Back,
        PointerButton::Extra2 => Button::Forward,
    }
}

fn command_key(key: Key) -> bool {
    use Key::*;
    (F1..=F24).contains(&key)
        || matches!(
            key,
            ArrowDown
                | ArrowLeft
                | ArrowRight
                | ArrowUp
                | Escape
                | Tab
                | Backspace
                | Enter
                | Insert
                | Delete
                | Home
                | End
                | PageUp
                | PageDown
        )
}

fn virtual_key(key: Key) -> Option<(u16, bool)> {
    use Key::*;
    let code = match key {
        ArrowDown => VK_DOWN,
        ArrowLeft => VK_LEFT,
        ArrowRight => VK_RIGHT,
        ArrowUp => VK_UP,
        Escape => VK_ESCAPE,
        Tab => VK_TAB,
        Backspace => VK_BACK,
        Enter => VK_RETURN,
        Space => VK_SPACE,
        Insert => VK_INSERT,
        Delete => VK_DELETE,
        Home => VK_HOME,
        End => VK_END,
        PageUp => VK_PRIOR,
        PageDown => VK_NEXT,
        F11 => return None,
        key if (A..=Z).contains(&key) => VK_A + (key as u16 - A as u16),
        key if (Num0..=Num9).contains(&key) => VK_0 + (key as u16 - Num0 as u16),
        key if (F1..=F24).contains(&key) => VK_F1 + (key as u16 - F1 as u16),
        Comma => VK_OEM_COMMA,
        Period => VK_OEM_PERIOD,
        Minus => VK_OEM_MINUS,
        Equals | Plus => VK_OEM_PLUS,
        Semicolon | Colon => VK_OEM_1,
        Slash | Questionmark => VK_OEM_2,
        Backtick => VK_OEM_3,
        OpenBracket | OpenCurlyBracket => VK_OEM_4,
        Backslash | Pipe => VK_OEM_5,
        CloseBracket | CloseCurlyBracket => VK_OEM_6,
        Quote => VK_OEM_7,
        _ => return None,
    };
    let extended = matches!(
        key,
        ArrowDown
            | ArrowLeft
            | ArrowRight
            | ArrowUp
            | Insert
            | Delete
            | Home
            | End
            | PageUp
            | PageDown
    );
    Some((code, extended))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::p2p_agent::desktop::Frame;

    #[test]
    fn sharp_screen_matches_physical_pixels_and_input() {
        let native = vec2(1920., 1080.);
        for ppp in [1.0, 1.25, 1.5] {
            let region = Rect::from_min_size(pos2(7.4, 3.3), vec2(2560., 1440.) / ppp);
            let rect = fit_screen(region, native, ppp, true);
            assert_eq!((rect.size() * ppp).round(), native);
            assert_eq!(normalize(rect, rect.min), (0, 0));
            assert_eq!(normalize(rect, rect.max), (u16::MAX, u16::MAX));
            let reduced = fit_screen(region, native * 2., ppp, true);
            assert!(region.contains_rect(reduced));
            assert!((reduced.aspect_ratio() - 16. / 9.).abs() < 0.002);
        }
    }

    #[test]
    fn old_or_unrequested_copy_does_not_write_clipboard() {
        let (viewer, mut commands) = Viewer::for_input_test();
        let mut input = Controls {
            copy_text: true,
            ..Default::default()
        };
        assert!(input.copy(&viewer, false));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Copy {
                request: 1,
                cut: false
            })
        ));
        assert!(input.copy(&viewer, true));
        input.accept_copy(1, "Устаревший ответ");
        assert_eq!(input.pending_copy.map(|p| p.0), Some(2));
        input.pending_copy = None;
        input.accept_copy(2, "Ответ после отключения");
        assert!(input.synced.is_none());
    }

    #[test]
    fn menu_copy_uses_only_remote_keys_until_local_clipboard_changes() {
        let (viewer, mut commands) = Viewer::for_input_test();
        let mut input = Controls {
            enabled: true,
            revision: Some(0),
            ..Default::default()
        };
        assert!(input.configure_control(&viewer));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::ControlWithClipboard)
        ));
        let seq = clipboard_sequence();
        input.remote_changed(1, seq);
        for _ in 0..2 {
            assert!(input.paste(&viewer, Event::Paste("Старое с ПК 1".into()), true));
            assert!(input.finish_paste(&viewer, true));
        }
        let mut presses = 0;
        while let Ok(command) = commands.try_recv() {
            let Command::Key { code, down, .. } = command else {
                panic!("Содержимое ПК 1 не должно попадать на ПК 2");
            };
            if down && code == VK_V {
                presses += 1;
            }
        }
        assert_eq!(presses, 2);
        input.remote_changed(2, seq.wrapping_sub(1));
        assert!(input.paste(&viewer, Event::Paste("Новый текст".into()), true));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Key {
                code: VK_CONTROL,
                down: false,
                ..
            })
        ));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Paste {
                revision: Some(2),
                ..
            })
        ));
        assert!(input.paste(
            &viewer,
            Event::PasteImage(egui::ColorImage::filled([1, 1], Color32::WHITE).into()),
            true
        ));
        assert!(input.paste_notice.is_some());
        input.clipboard_png = true;
        assert!(input.paste(
            &viewer,
            Event::PasteImage(egui::ColorImage::filled([1, 1], Color32::WHITE).into()),
            true
        ));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::EncodeImage(_, Some(2)))
        ));
        input.source = PasteSource::Local;
        assert!(input.paste(&viewer, Event::Paste("Вручную".into()), true));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Paste { revision: None, .. })
        ));
    }

    #[test]
    fn fast_copy_and_paste_does_not_wait_for_a_reply_or_replace_newer_local_data() {
        for cut in [false, true] {
            let (viewer, mut commands) = Viewer::for_input_test();
            let mut input = Controls {
                copy_text: true,
                revision: Some(0),
                ..Default::default()
            };
            assert!(input.copy(&viewer, cut));
            assert!(input.paste(&viewer, Event::Paste("Устаревший текст".into()), true));
            assert!(
                matches!(commands.try_recv(), Ok(Command::Copy {cut: actual, ..}) if actual == cut)
            );
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::Key {
                    code: VK_CONTROL,
                    down: true,
                    ..
                })
            ));
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::Key {
                    code: VK_V,
                    down: true,
                    ..
                })
            ));
            assert!(matches!(
                commands.try_recv(),
                Ok(Command::Key {
                    code: VK_V,
                    down: false,
                    ..
                })
            ));
            assert!(commands.try_recv().is_err());
            let later = input.remote_copy.unwrap().wrapping_add(1);
            input.remote_changed(1, later);
            assert!(!input.use_remote(later));
        }
    }

    #[test]
    fn clipboard_notice_queued_before_sync_does_not_override_the_new_sequence() {
        let mut input = Controls {
            revision: Some(0),
            synced: Some((52, text_hash("Получено с ПК 2"))),
            remote_copy: Some(52),
            ..Default::default()
        };
        input.remote_changed(1, 51);
        assert!(input.use_remote(52));
        assert!(!input.use_remote(53));
        input.remote_changed(0, 53);
        assert_eq!(input.revision, Some(0));
        assert!(!input.use_remote(53));
        input.remote_changed(1, 53);
        assert!(input.use_remote(53));
    }

    #[test]
    fn legacy_control_keeps_the_original_protocol() {
        let (viewer, mut commands) = Viewer::for_input_test();
        let mut input = Controls {
            enabled: true,
            ..Default::default()
        };
        assert!(input.configure_control(&viewer));
        assert!(matches!(commands.try_recv(), Ok(Command::Control(true))));
        input.remote_changed(2, 12);
        assert!(!input.use_remote(12));
        assert!(input.paste(&viewer, Event::Paste("Текст".into()), true));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Paste { revision: None, .. })
        ));
    }

    #[test]
    fn automatic_paste_follows_the_last_copy_per_session() {
        let mut input = Controls::default();
        assert!(!input.use_remote(13));
        input.remote_copy = Some(13);
        assert!(input.use_remote(13));
        assert!(!input.use_remote(14));
        assert!(!Controls::default().use_remote(13));
        input.source = PasteSource::Remote;
        assert!(input.use_remote(14));
        input.source = PasteSource::Local;
        assert!(!input.use_remote(13));
    }

    #[test]
    fn empty_local_clipboard_still_pastes_remotely_once() {
        let (viewer, mut commands) = Viewer::for_input_test();
        let mut input = Controls {
            source: PasteSource::Remote,
            ..Default::default()
        };
        assert!(input.finish_paste(&viewer, true));
        assert!(input.paste(&viewer, Event::Paste("Текст".into()), true));
        assert!(input.finish_paste(&viewer, true));
        let mut count = 0;
        while let Ok(command) = commands.try_recv() {
            if matches!(
                command,
                Command::Key {
                    code: VK_V,
                    down: true,
                    ..
                }
            ) {
                count += 1;
            }
        }
        assert_eq!(count, 2);
    }

    #[test]
    fn remote_paste_sends_only_keys_and_local_paste_checks_capability() {
        let (viewer, mut commands) = Viewer::for_input_test();
        let mut input = Controls {
            source: PasteSource::Remote,
            ..Default::default()
        };
        assert!(input.paste(&viewer, Event::Paste("Старый текст".into()), true));
        for (expected, pressed) in [(VK_CONTROL, true), (VK_V, true), (VK_V, false)] {
            assert!(
                matches!(commands.try_recv(), Ok(Command::Key {code, down, ..})
                if code == expected && down == pressed)
            );
        }
        assert!(commands.try_recv().is_err());
        input.source = PasteSource::Local;
        let image = Event::PasteImage(egui::ColorImage::filled([2, 2], Color32::RED).into());
        assert!(input.paste(&viewer, image.clone(), true));
        assert!(input.paste_notice.is_some());
        assert!(commands.try_recv().is_err());
        input.clipboard_png = true;
        assert!(input.paste(&viewer, image, true));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::Key {
                code: VK_CONTROL,
                down: false,
                ..
            })
        ));
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::EncodeImage(_, None))
        ));
        assert!(commands.try_recv().is_err());
    }

    #[test]
    fn retains_last_texture_during_pause_and_monitor_switch() {
        let ctx = egui::Context::default();
        let mut screen = Screen::default();
        let frame = |display| {
            Some(Picture::Frame(Frame {
                display,
                image: egui::ColorImage::filled([4, 3], Color32::WHITE),
            }))
        };

        screen.present(&ctx, frame(0));
        let id = screen.texture.as_ref().unwrap().id();
        let mut first = ctx.tex_manager().write().take_delta();
        let allocated = first.set.iter().any(|(texture, deltas)| {
            *texture == id && deltas.iter().any(|delta| delta.pos.is_none())
        });
        first.clear();
        assert!(allocated);
        screen.present(&ctx, frame(0));
        let mut next = ctx.tex_manager().write().take_delta();
        let updated = next.set.iter().any(|(texture, deltas)| {
            *texture == id && deltas.iter().any(|delta| delta.pos == Some([0, 0]))
        });
        next.clear();
        assert!(updated);
        screen.present(&ctx, None);
        assert_eq!(screen.texture.as_ref().unwrap().id(), id);

        screen.present(&ctx, Some(Picture::Paused("Пауза".to_owned())));
        assert!(!screen.live);
        assert_eq!(screen.texture.as_ref().unwrap().id(), id);

        screen.monitor = 1;
        screen.present(&ctx, frame(0));
        assert!(!screen.live);
        screen.present(&ctx, frame(1));
        assert!(screen.live);
        assert_eq!(screen.texture.as_ref().unwrap().id(), id);
    }
}
