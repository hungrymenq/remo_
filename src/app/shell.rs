use eframe::egui::{
    self, Align, Align2, Color32, Context, Frame, Layout, Margin, Panel, RichText, vec2,
};

use crate::ui::{file_manager::Icon, session_nav, theme};

use super::{ActiveSession, Desktop};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialog {
    Add,
    #[cfg(all(windows, feature = "android"))]
    Android,
    #[cfg(all(windows, feature = "android"))]
    AndroidWifi,
    #[cfg(feature = "agent")]
    Token,
    #[cfg(feature = "agent")]
    MyToken,
    Help,
    Settings,
}

impl Dialog {
    fn title(self) -> &'static str {
        match self {
            Self::Add => "Добавить подключение",
            #[cfg(all(windows, feature = "android"))]
            Self::Android => "Android по USB",
            #[cfg(all(windows, feature = "android"))]
            Self::AndroidWifi => "Android по Wi‑Fi",
            #[cfg(feature = "agent")]
            Self::Token => "Ввести токен",
            #[cfg(feature = "agent")]
            Self::MyToken => "Мой токен",
            Self::Help => "Инструкция и конфигурация MCP",
            Self::Settings => "Настройки",
        }
    }
}

impl Desktop {
    fn open_dialog(&mut self, dialog: Dialog) {
        #[cfg(feature = "agent")]
        self.devices.release_input();
        #[cfg(all(windows, feature = "android"))]
        {
            self.android.release_input();
            self.android.clear_pairing_code();
        }
        self.dialog = Some(dialog);
    }

    pub(super) fn sidebar(&mut self, ui: &mut egui::Ui) {
        let compact = self.collapsed;
        let frame = Frame::new()
            .fill(ui.visuals().window_fill())
            .inner_margin(Margin::symmetric(8, 9));
        Panel::left("боковая навигация")
            .exact_size(if compact { 56.0 } else { 240.0 })
            .resizable(false)
            .frame(frame)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                ui.spacing_mut().button_padding = vec2(8.0, 5.0);
                ui.horizontal(|ui| {
                    let collapse = if self.collapsed {
                        "Развернуть меню"
                    } else {
                        "Свернуть меню"
                    };
                    if session_nav::icon_button(ui, Icon::Menu, collapse, false).clicked() {
                        self.collapsed = !self.collapsed;
                    }
                    if !compact {
                        ui.label(RichText::new("remote-nexus").size(17.0));
                    }
                    let listening = self.mcp.listening();
                    ui.colored_label(
                        if listening {
                            Color32::from_rgb(78, 200, 151)
                        } else {
                            ui.visuals().weak_text_color()
                        },
                        RichText::new("●").size(9.0),
                    )
                    .on_hover_text(if listening {
                        "MCP работает"
                    } else {
                        "MCP не запущен"
                    });
                });
                ui.add_space(4.0);
                ui.add_enabled_ui(self.vault.is_some(), |ui| {
                    if compact {
                        self.quick_actions(ui, true);
                    } else {
                        ui.horizontal(|ui| self.quick_actions(ui, false));
                    }
                });
                ui.separator();
                Panel::bottom("нижняя часть навигации")
                    .resizable(false)
                    .frame(Frame::NONE)
                    .show(ui, |ui| self.sidebar_footer(ui, compact));
                if self.vault.is_some() {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            self.connection_cards(ui, compact);
                        });
                }
            });
    }

    fn quick_actions(&mut self, ui: &mut egui::Ui, compact: bool) {
        if sidebar_button(ui, compact, Icon::Add, "+ Добавить") {
            self.open_dialog(Dialog::Add);
        }
        #[cfg(feature = "agent")]
        if sidebar_button(ui, compact, Icon::Key, "Мой токен") {
            self.devices.prepare_token();
            self.open_dialog(Dialog::MyToken);
        }
    }

    fn sidebar_footer(&mut self, ui: &mut egui::Ui, compact: bool) {
        ui.separator();
        #[cfg(all(windows, feature = "remote-screen"))]
        self.devices.incoming_controls(ui, compact);
        if compact {
            if self.update.is_some()
                && session_nav::icon_button(ui, Icon::Refresh, "Доступно обновление", false)
                    .clicked()
            {
                self.open_dialog(Dialog::Settings);
            }
        } else {
            self.update_controls(ui);
        }
        if sidebar_button(ui, compact, Icon::Document, "Инструкция / MCP") {
            self.open_dialog(Dialog::Help);
        }
        if sidebar_button(ui, compact, Icon::Settings, "Настройки") {
            self.open_dialog(Dialog::Settings);
        }
    }

    fn connection_cards(&mut self, ui: &mut egui::Ui, compact: bool) {
        if self
            .workspace
            .cards(ui, compact, self.active == ActiveSession::Ssh)
        {
            self.select_session(ActiveSession::Ssh);
        }
        #[cfg(feature = "agent")]
        if self
            .devices
            .cards(ui, compact, self.active == ActiveSession::Peer)
        {
            self.select_session(ActiveSession::Peer);
        }
        #[cfg(all(windows, feature = "android"))]
        if self
            .android
            .cards(ui, compact, self.active == ActiveSession::Android)
        {
            self.select_session(ActiveSession::Android);
        }
    }

    fn update_controls(&mut self, ui: &mut egui::Ui) {
        if let Some(update) = &self.update {
            ui.small(format!("Доступно обновление {}", update.version));
            if self.installing_update {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.small("Устанавливаю…");
                });
            } else if ui.button("Установить и перезапустить").clicked() {
                self.install_update(ui.ctx());
            }
            if let Some(error) = &self.update_message {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        }
    }

    fn settings_contents(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut theme = self.settings;
        if ui
            .checkbox(&mut theme.light_theme, "Светлая тема")
            .changed()
        {
            match theme.save(&self.paths) {
                Ok(()) => {
                    self.settings = theme;
                    theme::apply(&ctx, theme.light_theme);
                }
                Err(error) => {
                    self.settings_error = Some(error.to_string());
                    tracing::warn!(причина = %format_args!("{error:#}"), "Не удалось сохранить тему");
                }
            }
        }
        ui.separator();
        let mut enabled = self.autostart.unwrap_or_default();
        let checkbox = egui::Checkbox::new(&mut enabled, "Запускать при входе в систему");
        if ui
            .add_enabled(
                self.autostart.is_some() && !self.autostart_pending,
                checkbox,
            )
            .changed()
        {
            self.query_autostart(&ctx, Some(enabled));
        }
        if self.autostart_pending {
            ui.spinner();
        } else if self.autostart.is_none() && ui.button("Проверить автозапуск снова").clicked()
        {
            self.query_autostart(&ctx, None);
        }
        #[cfg(windows)]
        if self.vault.is_some() {
            let mut enabled = self.windows_unlock;
            if ui
                .add_enabled(
                    !self.windows_unlock_pending,
                    egui::Checkbox::new(&mut enabled, "Авторазблокировка хранилища после входа в Windows"),
                )
                .on_hover_text("Эта учётная запись Windows сможет открыть весь профиль remote-nexus без мастер-пароля.")
                .changed()
            {
                self.set_windows_unlock(&ctx, enabled);
            }
            if self.windows_unlock_pending {
                ui.spinner();
            }
        }
        if let Some(error) = &self.settings_error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.separator();
        if let Some(settings) = self
            .mcp
            .show(ui, &self.paths, self.settings, self.vault.is_some())
            && let Some(vault) = &self.vault
        {
            match settings.save(&self.paths) {
                Ok(()) => {
                    self.settings_error = None;
                    self.settings = settings;
                    self.mcp
                        .configure(&ctx, &self.runtime, &self.paths, settings, vault);
                }
                Err(error) => self.settings_error = Some(error.to_string()),
            }
        }
        #[cfg(feature = "agent")]
        if self.vault.is_some() {
            ui.separator();
            let mut choice = self.settings;
            self.devices.settings(ui, &mut choice);
            if choice != self.settings {
                match choice.save(&self.paths) {
                    Ok(()) => {
                        self.settings = choice;
                        self.settings_error = None;
                        self.devices.configure(choice);
                    }
                    Err(error) => self.settings_error = Some(error.to_string()),
                }
            }
        }
        ui.separator();
        if ui
            .add_enabled(
                !self.checking_update && !self.installing_update,
                egui::Button::new("Проверить обновления"),
            )
            .clicked()
        {
            self.check_update(&ctx);
        }
        if self.checking_update {
            ui.spinner();
        } else if self.update.is_none()
            && let Some(message) = &self.update_message
        {
            ui.small(message);
        }
        self.update_controls(ui);
    }

    fn help_contents(&self, ui: &mut egui::Ui) {
        if self.vault.is_some() && self.settings.mcp_enabled {
            self.mcp
                .configuration(ui, &self.paths, self.settings.mcp_port);
            ui.separator();
        }
        for line in include_str!("../../assets/instruction_ru.md").lines() {
            if let Some(heading) = line.strip_prefix("## ") {
                ui.heading(heading);
            } else if !line.is_empty() {
                ui.label(line);
            }
        }
        ui.separator();
        ui.label(format!("Версия {}", env!("CARGO_PKG_VERSION")));
        ui.label(format!("Ревизия {}", env!("GIT_HASH")));
        #[cfg(all(windows, feature = "android"))]
        ui.collapsing("Лицензии компонентов Android", |ui| {
            ui.label("Genymobile scrcpy, версия 3.3.4");
            ui.monospace(crate::android::THIRD_PARTY_LICENSE);
            ui.separator();
            ui.label("Cisco OpenH264");
            ui.monospace(crate::android::DECODER_LICENSE);
            ui.separator();
            ui.monospace(crate::android::WIFI_LICENSES);
        });
    }

    pub(super) fn modal(&mut self, ctx: &Context) {
        let Some(dialog) = self.dialog else { return };
        let response = egui::Modal::new(egui::Id::unique(dialog.title())).show(ctx, |ui| {
            let width: f32 = match dialog {
                #[cfg(all(windows, feature = "android"))]
                Dialog::AndroidWifi => 580.0,
                _ => 460.0,
            };
            ui.set_width(width.min(ctx.content_rect().width() - 60.0));
            ui.horizontal(|ui| {
                ui.heading(dialog.title());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if session_nav::icon_button(ui, Icon::Close, "Закрыть", false).clicked()
                    {
                        ui.close();
                    }
                });
            });
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height((ctx.content_rect().height() - 100.0).max(150.0))
                .show(ui, |ui| match dialog {
                    Dialog::Add => self.add_contents(ui),
                    #[cfg(all(windows, feature = "android"))]
                    Dialog::Android => {
                        if let Some(vault) = &self.vault
                            && self.android.picker(ui, &self.runtime, vault)
                        {
                            self.select_session(ActiveSession::Android);
                            self.dialog = None;
                        }
                    }
                    #[cfg(all(windows, feature = "android"))]
                    Dialog::AndroidWifi => {
                        if let Some(vault) = &self.vault
                            && self.android.wifi_picker(ui, &self.runtime, vault)
                        {
                            self.select_session(ActiveSession::Android);
                            self.dialog = None;
                        }
                    }
                    #[cfg(feature = "agent")]
                    Dialog::Token => {
                        if self.devices.connect_token(ui) {
                            self.select_session(ActiveSession::Peer);
                            self.dialog = None;
                        }
                    }
                    #[cfg(feature = "agent")]
                    Dialog::MyToken => self.devices.own_token(ui),
                    Dialog::Help => self.help_contents(ui),
                    Dialog::Settings => self.settings_contents(ui),
                });
        });
        if self.dialog == Some(dialog) && response.should_close() {
            self.dialog = None;
            #[cfg(all(windows, feature = "android"))]
            self.android.clear_pairing_code();
        }
    }

    fn add_contents(&mut self, ui: &mut egui::Ui) {
        if ui.button("Подключиться по SSH").clicked() {
            self.select_session(ActiveSession::Ssh);
            self.workspace.open_add();
            self.dialog = None;
        }
        #[cfg(all(windows, feature = "android"))]
        if ui.button("Android по USB").clicked() {
            self.android.scan(&self.runtime, ui.ctx());
            self.open_dialog(Dialog::Android);
        }
        #[cfg(all(windows, feature = "android"))]
        if ui.button("Android по Wi‑Fi").clicked() {
            self.open_dialog(Dialog::AndroidWifi);
        }
        #[cfg(feature = "agent")]
        {
            if ui.button("Ввести токен").clicked() {
                self.open_dialog(Dialog::Token);
            }
            if ui.button("Создать токен для этого ПК").clicked() {
                self.devices.prepare_token();
                self.open_dialog(Dialog::MyToken);
            }
        }
    }

    pub(super) fn fullscreen_overlay(&mut self, ctx: &Context) {
        let top = ctx.content_rect().top();
        let height = if self.reveal_fullscreen { 50.0 } else { 8.0 };
        self.reveal_fullscreen = ctx.input(|input| {
            input
                .pointer
                .hover_pos()
                .is_some_and(|pos| pos.y <= top + height)
        }) || (self.reveal_fullscreen && egui::Popup::is_any_open(ctx));
        let id = egui::Id::unique("полноэкранная мини-панель");
        let fraction = ctx.animate_bool_with_time(id, self.reveal_fullscreen, 0.16);
        if fraction <= 0.0 {
            return;
        }
        let exit = egui::Area::new(id)
            .order(egui::Order::Foreground)
            .constrain(false)
            .anchor(Align2::CENTER_TOP, [0.0, 4.0 - 42.0 * (1.0 - fraction)])
            .show(ctx, |ui| {
                ui.set_opacity(fraction);
                Frame::new()
                    .fill(ui.visuals().window_fill().gamma_multiply(0.87))
                    .corner_radius(8)
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            #[cfg(all(windows, feature = "remote-screen"))]
                            {
                                if self.active == ActiveSession::Peer {
                                    self.devices.fullscreen_controls(ui);
                                }
                                if self.devices.has_incoming_desktop() {
                                    self.devices.incoming_controls(ui, true);
                                }
                            }
                            #[cfg(all(windows, feature = "android"))]
                            if self.active == ActiveSession::Android {
                                self.android.display_controls(ui);
                            }
                            ui.button("Выйти из полного экрана · F11").clicked()
                        })
                        .inner
                    })
                    .inner
            })
            .inner;
        if exit {
            self.toggle_fullscreen(ctx);
        }
    }
}

fn sidebar_button(ui: &mut egui::Ui, compact: bool, icon: Icon, text: &str) -> bool {
    if compact {
        session_nav::icon_button(ui, icon, text, false).clicked()
    } else {
        ui.button(text).clicked()
    }
}
