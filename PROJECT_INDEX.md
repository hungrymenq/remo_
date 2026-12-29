# Индекс проекта remote-nexus

Репозиторий `hungrymenq/remo_`, ветка `main`. Индекс обновляется на каждом этапе вместе с изменениями кода.

## Файлы в репозитории

| Файл | Содержимое |
| --- | --- |
| [AGENTS.md](AGENTS.md) | Правила работы, ограничения и план внедрения |
| [README.md](README.md) | Запуск и сборка |
| [DECISIONS.md](DECISIONS.md) | Выбор технологий и устройство приложения |
| [Cargo.toml](Cargo.toml), [Cargo.lock](Cargo.lock), [.cargo/config.toml](.cargo/config.toml), [build.rs](build.rs) | Зависимости, параметры сборки и ревизия Git |
| [src/main.rs](src/main.rs) | Запуск, каталоги, Tokio и завершение работы |
| [src/app.rs](src/app.rs), [shell.rs](src/app/shell.rs), [session_nav.rs](src/ui/session_nav.rs) | Окно, фоновый обмен, сайдбар, модальные окна и панель активной сессии |
| [src/config/mod.rs](src/config/mod.rs), [vault.rs](src/config/vault.rs), [windows_unlock.rs](src/config/vault/windows_unlock.rs), [hosts.rs](src/config/hosts.rs) | Портативные пути, настройки, шифрование, авторазблокировка DPAPI и доверенные ключи |
| [src/config/autostart.rs](src/config/autostart.rs) | Автозапуск Windows и Linux |
| [src/config/devices.rs](src/config/devices.rs), [ui/devices.rs](src/ui/devices.rs) | Доверенные устройства, фоновые P2P-сессии, режимы токена и повторное подключение |
| [src/logging.rs](src/logging.rs) | Журнал и суточная ротация |
| [login.rs](src/ui/login.rs), [sidebar.rs](src/ui/sidebar.rs), [workspace.rs](src/ui/workspace.rs), [theme.rs](src/ui/theme.rs) | Экран входа, настройки хоста, вкладки сессий и оформление |
| [ssh_client.rs](src/network/ssh_client.rs), [files.rs](src/network/files.rs), [monitor.rs](src/network/monitor.rs) | Аутентификация, PTY, SFTP и опрос хостов |
| [src/network/p2p_agent.rs](src/network/p2p_agent.rs), [protocol.rs](src/network/p2p_agent/protocol.rs), [share.rs](src/network/p2p_agent/share.rs) | Сопряжение по QUIC, закрепление TLS-отпечатка и SFTP в общей папке |
| [desktop.rs](src/network/p2p_agent/desktop.rs), [native.rs](src/network/p2p_agent/desktop/native.rs), [remote_screen.rs](src/ui/remote_screen.rs) | Поток рабочего стола, захват DXGI, ввод Windows, двусторонний текстовый буфер, автовыбор источника Ctrl+V после копирования клавиатурой или мышью, защита вставки текста и PNG от устаревших данных |
| [android/mod.rs](src/android/mod.rs), [adb.rs](src/android/adb.rs), [transport.rs](src/android/transport.rs), [wireless.rs](src/android/wireless.rs) | Параллельные сеансы Android, USB-каналы, Wi‑Fi-сопряжение и сохранённое доверие |
| [video.rs](src/android/video.rs), [control.rs](src/android/control.rs), [ui/android.rs](src/ui/android.rs), [wifi.rs](src/ui/android/wifi.rs) | H.264 и восстановление кадров, команды ввода, просмотр и окно сопряжения |
| [terminal.rs](src/ui/terminal.rs), [file_manager.rs](src/ui/file_manager.rs) | Терминал и компоновка файлового менеджера |
| [src/mcp/mod.rs](src/mcp/mod.rs), [transport.rs](src/mcp/transport.rs), [files.rs](src/mcp/files.rs), [ui/mcp.rs](src/ui/mcp.rs) | Инструменты MCP, HTTP и stdio, файловый доступ и настройки |
| [mcp/android.rs](src/mcp/android.rs), [mcp/transport/android.rs](src/mcp/transport/android.rs) | Пять инструментов Android, проверка аргументов, локальные файлы, подготовка Termux, обращение из stdio к активному GUI |
| [android/bridge.rs](src/android/bridge.rs), [android/exchange.rs](src/android/exchange.rs), [android/forward.rs](src/android/forward.rs) | Разрешения отдельных сеансов, команды MCP, обмен по ADB SYNC, PNG и локальный проброс SSH к телефону |
| [src/updater/mod.rs](src/updater/mod.rs), [release.yml](.github/workflows/release.yml) | Проверка GitHub Releases, установка и упаковка для Windows/Linux |
| [pane.rs](src/ui/file_manager/pane.rs), [queue.rs](src/ui/file_manager/queue.rs), [chrome.rs](src/ui/file_manager/chrome.rs) | Таблицы и навигация, групповая очередь, цвета и иконки |
| [src/tray/mod.rs](src/tray/mod.rs), [assets/instruction_ru.md](assets/instruction_ru.md) | Системный трей и встроенное руководство |
| [build.ps1](scripts/build.ps1), [git-sync.bat](scripts/git-sync.bat), [update.ps1](scripts/update.ps1), [push.ps1](scripts/push.ps1), [release.ps1](scripts/release.ps1) | Сборка с очисткой, обновление исходников, отправка кода и публикация релиза по тегу |

## Карта планируемого кода

| Область | Файлы | Этап |
| --- | --- | --- |
| Установка агента Ubuntu по SSH | Пакет и служба агента | 3 |
