use std::sync::{
    Arc,
    mpsc::{self, Receiver},
};

use anyhow::Result;
use eframe::egui;
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

const SIZE: u32 = 32;
const NORMAL: &[u8] = include_bytes!("../../assets/app.rgba");
const OFFLINE: &[u8] = include_bytes!("../../assets/offline.rgba");
const RESTORE: &str = "развернуть";
const QUIT: &str = "выход";

pub enum Action {
    Restore,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    events: Receiver<Action>,
}

impl Tray {
    pub fn new(ctx: &egui::Context) -> Result<Self> {
        let menu = Menu::new();
        let restore = MenuItem::with_id(RESTORE, "Развернуть", true, None);
        let quit = MenuItem::with_id(QUIT, "Выход", true, None);
        menu.append_items(&[&restore, &PredefinedMenuItem::separator(), &quit])?;
        let icon = TrayIconBuilder::new()
            .with_title("remote-nexus")
            .with_tooltip("remote-nexus")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(Icon::from_rgba(NORMAL.to_vec(), SIZE, SIZE)?)
            .build()?;
        let (sender, events) = mpsc::channel();
        let icon_id = icon.id().clone();
        let restore_id = restore.id().clone();
        let quit_id = quit.id().clone();
        let menu_sender = sender.clone();
        let menu_ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            let action = if event.id == restore_id {
                Some(Action::Restore)
            } else if event.id == quit_id {
                Some(Action::Quit)
            } else {
                None
            };
            if let Some(action) = action {
                let _ = menu_sender.send(action);
                menu_ctx.request_repaint();
            }
        })));
        let ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if matches!(event, TrayIconEvent::Click { id, button: MouseButton::Left, button_state: MouseButtonState::Up, .. } if id == icon_id)
            {
                let _ = sender.send(Action::Restore);
                ctx.request_repaint();
            }
        }));
        Ok(Self { icon, events })
    }

    pub fn update(&self, hosts: &[(String, &'static str)]) -> Result<()> {
        let menu = Menu::new();
        if !hosts.is_empty() {
            for (name, status) in hosts {
                menu.append(&MenuItem::new(format!("{name} · {status}"), false, None))?;
            }
            menu.append(&PredefinedMenuItem::separator())?;
        }
        menu.append_items(&[
            &MenuItem::with_id(RESTORE, "Развернуть", true, None),
            &MenuItem::with_id(QUIT, "Выход", true, None),
        ])?;
        self.icon.set_menu(Some(Box::new(menu)));
        let image = if hosts
            .iter()
            .any(|(_, label)| *label == crate::network::ssh_client::Status::Offline.label())
        {
            OFFLINE
        } else {
            NORMAL
        };
        self.icon
            .set_icon(Some(Icon::from_rgba(image.to_vec(), SIZE, SIZE)?))?;
        Ok(())
    }

    pub fn events(&self) -> impl Iterator<Item = Action> + '_ {
        self.events.try_iter()
    }
}

pub fn window_icon() -> egui::IconData {
    egui::IconData {
        rgba: NORMAL.to_vec(),
        width: SIZE,
        height: SIZE,
    }
}

#[cfg(target_os = "linux")]
pub async fn available() -> bool {
    let check = async {
        let bus = zbus::Connection::session().await?;
        let watcher = zbus::Proxy::new(
            &bus,
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
        )
        .await?;
        watcher
            .get_property::<bool>("IsStatusNotifierHostRegistered")
            .await
    };
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), check).await,
        Ok(Ok(true))
    )
}
