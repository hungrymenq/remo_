#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(all(windows, feature = "android"))]
mod android;
mod app;
mod config;
mod logging;
mod mcp;
mod network;
mod tray;
mod ui;
mod updater;

use std::{ffi::OsStr, process::ExitCode, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use eframe::egui;

fn main() -> ExitCode {
    let stdio = std::env::args_os().nth(1).as_deref() == Some(OsStr::new("--mcp-stdio"));
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if stdio {
                eprintln!("remote-nexus: {error:#}");
            } else {
                report_error(&format!("{error:#}"));
            }
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let autostart = match arguments.as_slice() {
        [] => false,
        [flag] if flag == OsStr::new("--autostart") => true,
        [flag] if flag == OsStr::new("--mcp-stdio") => {
            let paths = config::Paths::prepare()?;
            let _logs = logging::init_stdio(&paths.logs)?;
            let runtime = runtime()?;
            let result = runtime.block_on(mcp::serve_stdio(paths));
            runtime.shutdown_timeout(Duration::from_secs(2));
            return result;
        }
        [flag] if flag == OsStr::new("--version") || flag == OsStr::new("--help") => {
            println!(
                "remote-nexus {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("GIT_HASH")
            );
            return Ok(());
        }
        _ => bail!("Неизвестный параметр запуска"),
    };

    let paths = config::Paths::prepare()?;
    let _instance = paths.lock()?;
    let _logs = logging::init(&paths.logs)?;
    tracing::info!(автозапуск = autostart, "Запуск remote-nexus");
    let executable = paths.executable.clone();
    let result = run_desktop(paths);
    if let Err(error) = &result {
        tracing::error!(причина = %format_args!("{error:#}"), "Приложение завершилось с ошибкой");
    }
    if result? {
        drop(_logs);
        drop(_instance);
        std::process::Command::new(executable)
            .spawn()
            .context("Не удалось перезапустить обновлённое приложение")?;
    }
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .context("Не удалось запустить фоновые задачи")
}

fn run_desktop(paths: config::Paths) -> Result<bool> {
    let settings = config::Settings::load(&paths)?;
    let creating_vault = !paths
        .vault()
        .try_exists()
        .context("Не удалось проверить хранилище")?;
    let runtime = runtime()?;
    let handle = runtime.handle().clone();
    let workspace = ui::workspace::Workspace::load(&paths)?;
    let (closing, closed) = std::sync::mpsc::channel();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("remote-nexus")
            .with_inner_size([1120.0, 720.0])
            .with_min_inner_size([680.0, 470.0])
            .with_icon(Arc::new(tray::window_icon())),
        ..Default::default()
    };
    let result = eframe::run_native(
        "remote-nexus",
        options,
        Box::new(move |context| {
            Ok(Box::new(app::Desktop::new(
                context,
                paths,
                settings,
                creating_vault,
                handle,
                workspace,
                closing,
            )))
        }),
    );
    let mut restart = false;
    if let Ok(shutdown) = closed.try_recv() {
        restart = shutdown.restart;
        runtime.block_on(async {
            let done = tokio::time::timeout(Duration::from_secs(3), async {
                for task in shutdown.tasks {
                    let _ = task.await;
                }
            })
            .await;
            if done.is_err() {
                tracing::warn!("Истекло время завершения SSH-сессий");
            }
        });
    }
    runtime.shutdown_timeout(Duration::from_secs(4));
    tracing::info!("Работа фоновых задач завершена");
    result
        .map(|()| restart)
        .map_err(|error| anyhow::anyhow!("Не удалось открыть окно remote-nexus: {error}"))
}

#[cfg(windows)]
fn report_error(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

    let text: Vec<_> = message.encode_utf16().chain([0]).collect();
    let title: Vec<_> = "remote-nexus".encode_utf16().chain([0]).collect();
    // Буферы содержат завершающий ноль и живут до возврата из системного окна.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        )
    };
}

#[cfg(not(windows))]
fn report_error(message: &str) {
    eprintln!("remote-nexus: {message}");
}
