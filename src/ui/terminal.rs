use std::{sync::mpsc, time::Instant};

use alacritty_terminal::{
    Term,
    event::{Event as VtEvent, EventListener, WindowSize},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionType},
    term::{Config, TermMode, cell::Flags, color::Colors},
    vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb},
};
use eframe::egui::{
    self, Align2, Color32, Event, FontId, Key, Modifiers, Pos2, Rect, Response, Stroke, Vec2,
};
use tokio::sync::mpsc::Sender;

use crate::network::ssh_client::Input;

const BACKGROUND: Color32 = Color32::from_rgb(19, 15, 27);
const FOREGROUND: Color32 = Color32::from_rgb(231, 225, 239);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Size {
    columns: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

struct Listener(mpsc::Sender<VtEvent>);

impl EventListener for Listener {
    fn send_event(&self, event: VtEvent) {
        let _ = self.0.send(event);
    }
}

pub struct Terminal {
    term: Term<Listener>,
    parser: Processor,
    events: mpsc::Receiver<VtEvent>,
    size: Size,
    focused: bool,
}

impl Default for Terminal {
    fn default() -> Self {
        let size = Size {
            columns: 80,
            rows: 24,
        };
        let (sender, events) = mpsc::channel();
        Self {
            term: Term::new(Config::default(), &size, Listener(sender)),
            parser: Processor::new(),
            events,
            size,
            focused: false,
        }
    }
}

impl Terminal {
    pub fn tick(&mut self, ctx: &egui::Context, input: &Sender<Input>) {
        if let Some(deadline) = self.parser.sync_timeout().sync_timeout() {
            let now = Instant::now();
            if deadline <= now {
                self.parser.stop_sync(&mut self.term);
                self.feed(&[], input);
            } else {
                ctx.request_repaint_after(deadline - now);
            }
        }
    }

    pub fn feed(&mut self, data: &[u8], input: &Sender<Input>) {
        self.parser.advance(&mut self.term, data);
        for event in self.events.try_iter() {
            match event {
                VtEvent::PtyWrite(text) => send(input, text.into_bytes()),
                VtEvent::ColorRequest(index, reply) => {
                    let color = palette(index, self.term.renderable_content().colors);
                    send(
                        input,
                        reply(Rgb {
                            r: color.r(),
                            g: color.g(),
                            b: color.b(),
                        })
                        .into_bytes(),
                    );
                }
                VtEvent::TextAreaSizeRequest(reply) => send(
                    input,
                    reply(WindowSize {
                        num_cols: self.size.columns as u16,
                        num_lines: self.size.rows as u16,
                        cell_width: 8,
                        cell_height: 17,
                    })
                    .into_bytes(),
                ),
                _ => {}
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, input: &Sender<Input>) {
        let font = FontId::monospace(14.0);
        let cell = ui.ctx().fonts_mut(|fonts| {
            Vec2::new(
                fonts.glyph_width(&font, 'M').max(7.0),
                fonts.row_height(&font).max(14.0),
            )
        });
        let (outer, response) = ui.allocate_exact_size(
            ui.available_size().max(Vec2::new(20.0, 30.0)),
            egui::Sense::click_and_drag(),
        );
        let grid = outer.shrink(5.0);
        let size = Size {
            columns: ((grid.width() / cell.x) as usize).clamp(2, 320),
            rows: ((grid.height() / cell.y) as usize).clamp(2, 150),
        };
        if size != self.size
            && input
                .try_send(Input::Resize {
                    columns: size.columns as u32,
                    rows: size.rows as u32,
                })
                .is_ok()
        {
            self.term.resize(size);
            self.size = size;
        }
        if response.clicked() || response.drag_started() || !self.focused {
            response.request_focus();
            self.focused = true;
        }
        ui.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            )
        });
        if response.has_focus() {
            self.keyboard(ui, input);
        }
        self.mouse(ui, input, &response, grid, cell);
        let painter = ui.painter().with_clip_rect(outer);
        painter.rect_filled(outer, 5, BACKGROUND);
        self.paint(&painter, grid, cell, &font);
    }

    fn keyboard(&mut self, ui: &egui::Ui, input: &Sender<Input>) {
        let mode = *self.term.mode();
        let mut bytes = Vec::new();
        let mut copied = None;
        ui.input(|state| {
            for event in &state.events {
                match event {
                    Event::Text(text) if !state.modifiers.ctrl || state.modifiers.alt => {
                        if state.modifiers.alt && !state.modifiers.ctrl {
                            bytes.push(27);
                        }
                        bytes.extend_from_slice(text.as_bytes());
                    }
                    Event::Ime(egui::ImeEvent::Commit(text)) => {
                        bytes.extend_from_slice(text.as_bytes())
                    }
                    Event::Copy => {
                        copied = self.term.selection_to_string();
                        if copied.is_none() {
                            bytes.push(3);
                        }
                    }
                    Event::Cut => bytes.push(24),
                    Event::Paste(text) => {
                        if mode.contains(TermMode::BRACKETED_PASTE) {
                            bytes.extend_from_slice(b"\x1b[200~");
                            bytes.extend(text.bytes().filter(|byte| *byte != 27 && *byte != 0));
                            bytes.extend_from_slice(b"\x1b[201~");
                        } else {
                            bytes.extend_from_slice(
                                text.replace("\r\n", "\n").replace('\n', "\r").as_bytes(),
                            );
                        }
                    }
                    Event::Key {
                        key,
                        physical_key,
                        pressed: true,
                        modifiers,
                        ..
                    } => {
                        if modifiers.shift && modifiers.ctrl && *key == Key::C {
                            copied = self.term.selection_to_string();
                        } else {
                            key_bytes(
                                *key,
                                physical_key.unwrap_or(*key),
                                *modifiers,
                                mode,
                                &mut bytes,
                            );
                        }
                    }
                    _ => {}
                }
            }
        });
        if let Some(text) = copied {
            ui.ctx().copy_text(text);
        }
        if !bytes.is_empty() {
            self.term.scroll_display(Scroll::Bottom);
            send(input, bytes);
        }
    }

    fn mouse(
        &mut self,
        ui: &egui::Ui,
        input: &Sender<Input>,
        response: &Response,
        rect: Rect,
        cell: Vec2,
    ) {
        let mode = *self.term.mode();
        let (scroll, shift, pointer) = ui.input(|state| {
            (
                state
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        Event::MouseWheel { unit, delta, .. } => Some(
                            delta.y
                                * match unit {
                                    egui::MouseWheelUnit::Point => 1.0,
                                    egui::MouseWheelUnit::Line => cell.y,
                                    egui::MouseWheelUnit::Page => rect.height(),
                                },
                        ),
                        _ => None,
                    })
                    .sum::<f32>(),
                state.modifiers.shift,
                state.pointer.interact_pos(),
            )
        });
        let point = pointer.map(|position| {
            let delta = position - rect.min;
            let row = ((delta.y / cell.y) as usize).min(self.size.rows - 1);
            let col = ((delta.x / cell.x) as usize).min(self.size.columns - 1);
            (row, col)
        });
        if let Some((row, col)) = point
            && !shift
            && mode.intersects(TermMode::MOUSE_MODE)
            && mode.contains(TermMode::SGR_MOUSE)
        {
            let (down, up, moved) = ui.input(|state| {
                (
                    state.pointer.primary_pressed(),
                    state.pointer.primary_released(),
                    state.pointer.delta() != Vec2::ZERO,
                )
            });
            let message = if response.hovered() && scroll != 0.0 {
                Some((if scroll > 0.0 { 64 } else { 65 }, 'M'))
            } else if response.hovered() && down {
                Some((0, 'M'))
            } else if (response.hovered() || response.drag_stopped()) && up {
                Some((0, 'm'))
            } else if response.dragged()
                && moved
                && mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
            {
                Some((32, 'M'))
            } else {
                None
            };
            if let Some((button, end)) = message {
                send(
                    input,
                    format!("\x1b[<{button};{};{}{end}", col + 1, row + 1).into_bytes(),
                );
            }
            return;
        }
        if response.hovered() && scroll != 0.0 {
            let amount = (scroll / cell.y).abs().ceil().min(15.0) as usize;
            if !shift && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
                let sequence = if scroll > 0.0 { b"\x1bOA" } else { b"\x1bOB" };
                send(input, sequence.repeat(amount));
            } else {
                self.term.scroll_display(Scroll::Delta(
                    amount as i32 * if scroll > 0.0 { 1 } else { -1 },
                ));
            }
        }
        if let Some((row, col)) = point {
            let point = Point::new(
                Line(row as i32 - self.term.grid().display_offset() as i32),
                Column(col),
            );
            if response.drag_started() {
                self.term.selection =
                    Some(Selection::new(SelectionType::Simple, point, Side::Left));
            } else if response.dragged()
                && let Some(selection) = self.term.selection.as_mut()
            {
                selection.update(point, Side::Right);
            } else if response.clicked() {
                self.term.selection = None;
            }
        }
    }

    fn paint(&self, painter: &egui::Painter, grid: Rect, cell: Vec2, font: &FontId) {
        let content = self.term.renderable_content();
        for item in content.display_iter {
            let position = grid.min
                + Vec2::new(
                    item.point.column.0 as f32 * cell.x,
                    (item.point.line.0 + content.display_offset as i32) as f32 * cell.y,
                );
            let mut fg = terminal_color(item.fg, content.colors);
            let mut bg = terminal_color(item.bg, content.colors);
            if item.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if item.flags.contains(Flags::DIM) {
                fg = fg.gamma_multiply(0.72);
            }
            if content
                .selection
                .as_ref()
                .is_some_and(|selection| selection.contains(item.point))
            {
                bg = Color32::from_rgb(201, 167, 235);
                fg = BACKGROUND;
            }
            if bg != BACKGROUND {
                painter.rect_filled(Rect::from_min_size(position, cell), 0, bg);
            }
            if item.flags.intersects(
                Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER | Flags::HIDDEN,
            ) {
                continue;
            }
            if item.c != ' ' {
                let mut text = String::from(item.c);
                if let Some(extra) = item.zerowidth() {
                    text.extend(extra);
                }
                painter.text(position, Align2::LEFT_TOP, text, font.clone(), fg);
            }
            if item
                .flags
                .intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
            {
                let y = position.y
                    + if item.flags.contains(Flags::STRIKEOUT) {
                        cell.y * 0.5
                    } else {
                        cell.y - 2.0
                    };
                painter.line_segment(
                    [Pos2::new(position.x, y), Pos2::new(position.x + cell.x, y)],
                    Stroke::new(1.0, fg),
                );
            }
        }
        let cursor = content.cursor;
        let row = cursor.point.line.0 + content.display_offset as i32;
        if cursor.shape != CursorShape::Hidden && (0..self.size.rows as i32).contains(&row) {
            let origin =
                grid.min + Vec2::new(cursor.point.column.0 as f32 * cell.x, row as f32 * cell.y);
            let (origin, size) = match cursor.shape {
                CursorShape::Beam => (origin, Vec2::new(2.0, cell.y)),
                CursorShape::Underline => (
                    origin + Vec2::new(0.0, cell.y - 2.0),
                    Vec2::new(cell.x, 2.0),
                ),
                _ => (origin, cell),
            };
            painter.rect_stroke(
                Rect::from_min_size(origin, size),
                0,
                Stroke::new(1.0, FOREGROUND),
                egui::StrokeKind::Inside,
            );
        }
    }
}

fn send(input: &Sender<Input>, bytes: Vec<u8>) {
    if input.try_send(Input::Bytes(bytes)).is_err() && !input.is_closed() {
        tracing::warn!("Очередь ввода терминала заполнена");
    }
}

fn key_bytes(key: Key, physical: Key, modifiers: Modifiers, mode: TermMode, output: &mut Vec<u8>) {
    let modifier =
        1 + u8::from(modifiers.shift) + 2 * u8::from(modifiers.alt) + 4 * u8::from(modifiers.ctrl);
    let movement = match key {
        Key::ArrowUp => Some('A'),
        Key::ArrowDown => Some('B'),
        Key::ArrowRight => Some('C'),
        Key::ArrowLeft => Some('D'),
        Key::Home => Some('H'),
        Key::End => Some('F'),
        _ => None,
    };
    if let Some(code) = movement {
        if modifier > 1 {
            output.extend(format!("\x1b[1;{modifier}{code}").bytes());
        } else {
            output.extend([
                27,
                if mode.contains(TermMode::APP_CURSOR) {
                    b'O'
                } else {
                    b'['
                },
                code as u8,
            ]);
        }
        return;
    }
    let sequence = match key {
        Key::Enter => "\r",
        Key::Backspace => "\x7f",
        Key::Escape => "\x1b",
        Key::Tab if modifiers.shift => "\x1b[Z",
        Key::Tab => "\t",
        Key::Insert => "\x1b[2~",
        Key::Delete => "\x1b[3~",
        Key::PageUp => "\x1b[5~",
        Key::PageDown => "\x1b[6~",
        Key::F1 => "\x1bOP",
        Key::F2 => "\x1bOQ",
        Key::F3 => "\x1bOR",
        Key::F4 => "\x1bOS",
        Key::F5 => "\x1b[15~",
        Key::F6 => "\x1b[17~",
        Key::F7 => "\x1b[18~",
        Key::F8 => "\x1b[19~",
        Key::F9 => "\x1b[20~",
        Key::F10 => "\x1b[21~",
        Key::F12 => "\x1b[24~",
        _ => "",
    };
    if !sequence.is_empty() {
        if modifiers.alt && !sequence.starts_with('\x1b') {
            output.push(27);
        }
        output.extend_from_slice(sequence.as_bytes());
    } else if modifiers.ctrl && !modifiers.alt {
        let name = physical.name().as_bytes();
        if let [letter @ b'A'..=b'Z'] = name {
            output.push(*letter - b'@');
        } else if physical == Key::Space {
            output.push(0);
        }
    }
}

fn terminal_color(color: Color, colors: &Colors) -> Color32 {
    match color {
        Color::Spec(rgb) => Color32::from_rgb(rgb.r, rgb.g, rgb.b),
        Color::Named(name) => palette(name as usize, colors),
        Color::Indexed(index) => palette(index as usize, colors),
    }
}

fn palette(index: usize, colors: &Colors) -> Color32 {
    const ANSI: [u32; 16] = [
        0x201b2c, 0xeb6b86, 0x65d5ad, 0xf0b156, 0x82aaff, 0xc9a7eb, 0x77d8e4, 0xe7e1ef, 0x746a83,
        0xff93a8, 0x9be9c8, 0xffd699, 0xa7c5ff, 0xe0c8f8, 0xa3ecf3, 0xffffff,
    ];
    if index < alacritty_terminal::term::color::COUNT
        && let Some(rgb) = colors[index]
    {
        return Color32::from_rgb(rgb.r, rgb.g, rgb.b);
    }
    match index {
        0..=15 => {
            let color = ANSI[index];
            Color32::from_rgb((color >> 16) as u8, (color >> 8) as u8, color as u8)
        }
        16..=231 => {
            let index = index - 16;
            let scale = [0, 95, 135, 175, 215, 255];
            Color32::from_rgb(scale[index / 36], scale[index / 6 % 6], scale[index % 6])
        }
        232..=255 => Color32::from_gray((8 + (index - 232) * 10) as u8),
        value if value == NamedColor::Background as usize => BACKGROUND,
        259..=266 => palette(index - 259, colors).gamma_multiply(0.75),
        _ => FOREGROUND,
    }
}
