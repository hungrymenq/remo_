use eframe::egui::{self, RichText, TextEdit};
use secrecy::SecretString;
use zeroize::Zeroizing;

use super::theme;

#[derive(Default)]
pub struct Login {
    password: Zeroizing<String>,
    confirmation: Zeroizing<String>,
    pub error: Option<String>,
    pub busy: bool,
    focus_set: bool,
}

impl Login {
    pub fn show(&mut self, ui: &mut egui::Ui, creating: bool) -> Option<SecretString> {
        let mut submitted = false;
        ui.add_space((ui.available_height() * 0.17).min(105.0));
        ui.vertical_centered(|ui| {
            ui.label(RichText::new("remote-nexus").size(30.0));
            ui.add_space(10.0);
            theme::card(ui).show(ui, |ui| {
                ui.set_width(350.0);
                ui.heading(if creating {
                    "Создание хранилища"
                } else {
                    "Вход"
                });
                if creating {
                    ui.label("Мастер-пароль · от 12 символов");
                }
                let password = password_field(ui, &mut self.password, "Мастер-пароль", !self.busy);
                if !self.focus_set {
                    password.request_focus();
                    self.focus_set = true;
                }
                let enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
                if creating {
                    let confirmation =
                        password_field(ui, &mut self.confirmation, "Повторите пароль", !self.busy);
                    if password.lost_focus() && enter {
                        confirmation.request_focus();
                    }
                    submitted = confirmation.lost_focus() && enter;
                } else {
                    submitted = password.lost_focus() && enter;
                }
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                let label = if creating {
                    "Создать хранилище"
                } else {
                    "Разблокировать"
                };
                submitted |= ui.add_enabled(!self.busy, theme::primary(label)).clicked();
                if self.busy {
                    ui.spinner();
                }
            });
        });
        if !submitted || self.busy {
            return None;
        }
        if self.password.is_empty() || (creating && self.password.chars().count() < 12) {
            self.error = Some(
                if creating {
                    "Введите минимум 12 символов"
                } else {
                    "Введите мастер-пароль"
                }
                .to_owned(),
            );
            return None;
        }
        if creating && self.password != self.confirmation {
            self.error = Some("Пароли не совпадают".to_owned());
            return None;
        }
        self.error = None;
        self.busy = true;
        self.focus_set = false;
        self.confirmation = Zeroizing::default();
        Some(SecretString::from(std::mem::take(&mut *self.password)))
    }
}

pub(super) fn password_field(
    ui: &mut egui::Ui,
    value: &mut String,
    hint: &str,
    enabled: bool,
) -> egui::Response {
    ui.add_enabled_ui(enabled, |ui| {
        let mut output = TextEdit::singleline(value)
            .password(true)
            .desired_width(f32::INFINITY)
            .hint_text(hint)
            .show(ui);
        output.state.clear_undoer();
        output.state.store(ui.ctx(), output.response.id);
        output.response.response
    })
    .inner
}
