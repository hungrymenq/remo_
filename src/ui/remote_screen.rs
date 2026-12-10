use std::collections::HashSet;

use eframe::egui::{
    self, Color32, Event, EventFilter, Key, Modifiers, PointerButton, Rect, Sense, TextureHandle,
    Ui, pos2,
};
use quinn::Connection;
use tokio::runtime::Handle;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

use crate::network::p2p_agent::desktop::{Button, Command, Display, Notice, Viewer};

pub struct Screen {
    link: Connection,
    viewer: Option<Viewer>,
    texture: Option<TextureHandle>,
    displays: Vec<Display>,
    monitor: u16,
    may_control: bool,
    input: Controls,
    state: String,
}

impl Screen {
    pub fn new(link: Connection) -> Self {
        Self {
            link,
            viewer: None,
            texture: None,
            displays: Vec::new(),
            monitor: 0,
            may_control: false,
            input: Controls::default(),
            state: String::new(),
        }
    }

    pub fn start(&mut self, runtime: &Handle, ctx: &egui::Context) {
        if self.viewer.is_none() {
            self.viewer = Some(Viewer::start(self.link.clone(), runtime, ctx.clone()));
            self.state = "Открываю рабочий стол…".to_owned();
        }
    }

    pub fn stop(&mut self) {
        self.viewer = None;
        self.texture = None;
        self.displays.clear();
        self.monitor = 0;
        self.input = Controls::default();
        self.may_control = false;
    }

    pub fn update(&mut self, ctx: &egui::Context) {
        let Some(viewer) = &self.viewer else { return };
        let mut done = false;
        for notice in viewer.notices.try_iter() {
            match notice {
                Notice::Ready { displays, control } => {
                    self.displays = displays;
                    self.may_control = control;
                    self.state = "Ожидаю изображение…".to_owned();
                }
                Notice::Status(text) => {
                    self.state = text;
                    self.texture = None;
                    self.input.release(viewer);
                }
                Notice::End(text) => {
                    self.state = text;
                    done = true;
                }
            }
        }
        if done {
            self.stop();
            return;
        }
        if let Ok(mut latest) = viewer.frame.lock()
            && let Some(update) = latest.take().filter(|frame| frame.display == self.monitor)
        {
            if let Some(texture) = &mut self.texture {
                texture.set(update.image, egui::TextureOptions::LINEAR);
            } else {
                self.texture = Some(ctx.load_texture(
                    "Экран второго компьютера",
                    update.image,
                    egui::TextureOptions::LINEAR,
                ));
            }
            self.state.clear();
        }
    }

    pub fn show(&mut self, ui: &mut Ui, runtime: &Handle, fullscreen: bool) -> bool {
        let Some(viewer) = &self.viewer else {
            if !self.state.is_empty() {
                ui.label(&self.state);
            }
            if ui.button("Начать просмотр").clicked() {
                self.start(runtime, ui.ctx());
            }
            return false;
        };
        let mut toggle_fullscreen = false;
        let mut stop = false;
        let mut healthy = true;
        ui.horizontal_wrapped(|ui| {
            let current = self.displays.get(self.monitor as usize);
            if let Some(current) = current {
                egui::ComboBox::from_id_salt("удалённый монитор")
                    .selected_text(&current.name)
                    .show_ui(ui, |ui| {
                        for (index, display) in self.displays.iter().enumerate() {
                            if ui
                                .selectable_value(&mut self.monitor, index as u16, &display.name)
                                .changed()
                            {
                                self.input.release(viewer);
                                self.texture = None;
                                self.state = "Переключаю монитор…".to_owned();
                                healthy &= viewer.send(Command::Select(self.monitor));
                            }
                        }
                    });
            }
            let can_control = self.may_control && self.texture.is_some();
            if ui
                .add_enabled(
                    can_control,
                    egui::Checkbox::new(&mut self.input.enabled, "Управлять"),
                )
                .changed()
            {
                self.input.release(viewer);
                healthy &= viewer.send(Command::Control(self.input.enabled));
            }
            if self.input.enabled
                && ui
                    .checkbox(&mut self.input.physical, "Физические клавиши")
                    .changed()
            {
                self.input.release(viewer);
            }
            toggle_fullscreen = ui
                .button(if fullscreen {
                    "Выйти из полного экрана"
                } else {
                    "Во весь экран"
                })
                .clicked();
            stop = ui.button("Остановить просмотр").clicked();
        });
        if stop || !healthy {
            self.state = "Просмотр остановлен".to_owned();
            self.stop();
            return toggle_fullscreen;
        }

        if let Some(texture) = &self.texture {
            let available = ui.available_size().max(egui::vec2(1.0, 1.0));
            let region = ui.allocate_space(available).1;
            let native = texture.resolution_vec2();
            let scale = (region.width() / native.x).min(region.height() / native.y);
            let rect = Rect::from_center_size(region.center(), native * scale);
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
            if self.input.enabled {
                healthy = self.input.process(ui, viewer, rect, hit, self.monitor);
            }
        } else {
            ui.label(&self.state);
        }
        if !healthy {
            self.state = "Рабочий стол отключён".to_owned();
            self.stop();
        }
        toggle_fullscreen
    }
}

#[derive(Default)]
struct Controls {
    enabled: bool,
    physical: bool,
    focused: bool,
    modifiers: [bool; 3],
    keys: HashSet<Key>,
    buttons: HashSet<Button>,
}

impl Controls {
    fn release(&mut self, viewer: &Viewer) {
        if self.focused || !self.keys.is_empty() || !self.buttons.is_empty() {
            viewer.send(Command::Release);
        }
        self.focused = false;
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
                Event::Paste(text) => send_text(viewer, &text),
                Event::Copy => self.shortcut(viewer, VK_C),
                Event::Cut => self.shortcut(viewer, VK_X),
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
