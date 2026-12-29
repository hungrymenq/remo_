//! Обращения из отдельного процесса stdio к сеансам Android в окне приложения.

use std::{
    fs::{File, TryLockError},
    io::{BufRead, BufReader, Read, Write},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};

use super::{Access, Credentials, Paths, Settings, TOKEN_ID};

const PROTOCOL: &str = "2025-11-25";
const START_GUI: &str =
    "Для Android запустите эту копию remote-nexus, откройте хранилище и включите MCP";

// Окно приложения может быть запущено и при ошибке привязки TCP-порта.
// Блокировка живёт ровно столько, сколько работает HTTP-сервер этого профиля.
// В файле только номер порта. После сбоя оставшийся файл без блокировки бесполезен.
const LISTENER: &str = "mcp.lock";

pub(super) fn hold_listener(paths: &Paths, port: u16) -> Result<File> {
    let mut file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(paths.config.join(LISTENER))
        .context("Не удалось создать индикатор порта MCP")?;
    file.write_all(&port.to_be_bytes())
        .context("Не удалось записать порт MCP")?;
    file.try_lock_shared()
        .context("Не удалось зафиксировать порт MCP")?;
    Ok(file)
}

fn running(paths: &Paths, port: u16) -> bool {
    let Ok(mut file) = File::options()
        .read(true)
        .write(true)
        .open(paths.config.join(LISTENER))
    else {
        return false;
    };
    let mut saved = [0; 2];
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
        && file.read_exact(&mut saved).is_ok()
        && saved == port.to_be_bytes()
}

#[cfg(test)]
#[test]
fn listener_is_bound_to_the_active_port_in_this_profile() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let paths = Paths {
        executable: temp.path().join("remote-nexus.exe"),
        config: temp.path().to_owned(),
        cache: temp.path().to_owned(),
        logs: temp.path().to_owned(),
    };
    assert!(!running(&paths, 8765));
    let marker = hold_listener(&paths, 8765)?;
    assert!(running(&paths, 8765));
    assert!(!running(&paths, 9123));
    drop(marker);
    assert!(!running(&paths, 8765));
    let _marker = hold_listener(&paths, 9123)?;
    assert!(running(&paths, 9123));
    Ok(())
}

pub(crate) async fn android_proxy(
    access: &Access,
    name: &'static str,
    args: Value,
) -> Result<Value> {
    ensure!(
        matches!(
            name,
            "list_android_devices"
                | "android_exec_adb"
                | "android_push_file"
                | "android_pull_file"
                | "android_screenshot"
        ),
        "Неизвестный инструмент Android"
    );
    let paths = access.paths.clone();
    let vault = access.vault.clone();
    tokio::task::spawn_blocking(move || {
        let settings = Settings::load(&paths)?;
        ensure!(
            settings.mcp_enabled && settings.mcp_port != 0,
            "MCP выключен в настройках"
        );
        // У автономного SSH этой зависимости нет. Не отправляем токен, когда
        // окно с тем же профилем закрыто, даже если на порту есть другой сервис.
        ensure!(running(&paths, settings.mcp_port), START_GUI);
        let credentials = vault
            .lock()
            .map_err(|_| anyhow::anyhow!("Хранилище недоступно"))?
            .get(TOKEN_ID);
        let Some(Credentials::Password(token)) = credentials else {
            bail!("После первого включения MCP перезапустите подключение stdio");
        };
        call(settings.mcp_port, &token, name, args)
    })
    .await
    .context("Вызов локального MCP прерван")?
}

fn call(port: u16, token: &SecretString, name: &str, args: Value) -> Result<Value> {
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(2)))
        .timeout_global(Some(Duration::from_secs(4)))
        .build()
        .new_agent();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let mut auth = ureq::http::HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
        .context("Не удалось подготовить токен MCP")?;
    auth.set_sensitive(true);
    let post = || {
        agent
            .post(&url)
            .header("Authorization", auth.clone())
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
    };
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":PROTOCOL,"capabilities":{},
        "clientInfo":{"name":"remote-nexus-stdio","version":env!("CARGO_PKG_VERSION")}
    }});
    let mut initialized = post().send(init.to_string()).context(START_GUI)?;
    if initialized.status() == 401 {
        bail!("Локальный сервер отклонил токен MCP. Перезапустите подключение stdio");
    }
    ensure!(initialized.status() == 200, START_GUI);
    let session = initialized
        .headers()
        .get("mcp-session-id")
        .context("Локальный сервер не создал сеанс MCP")?
        .clone();
    let mut invoke = || {
        let info = response(&mut initialized, 1)?;
        ensure!(
            info["protocolVersion"] == PROTOCOL,
            "Несовместимая версия MCP в приложении"
        );
        let request = || {
            post()
                .header("Mcp-Protocol-Version", PROTOCOL)
                .header("Mcp-Session-Id", session.clone())
        };
        let ready = request()
            .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .context(START_GUI)?;
        ensure!(
            ready.status() == 202,
            "Локальный MCP не подтвердил инициализацию"
        );
        let body = json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":name,"arguments":args}});
        let mut reply = request()
            .config()
            .timeout_global(Some(Duration::from_secs(35)))
            .build()
            .send(body.to_string())
            .context("Не удалось вызвать инструмент Android")?;
        let mut result = response(&mut reply, 2)?;
        if result["isError"] == true {
            bail!(
                "{}",
                result["content"][0]["text"]
                    .as_str()
                    .unwrap_or("Ошибка операции Android")
            );
        }
        ensure!(
            result["structuredContent"].is_object(),
            "Ожидался результат инструмента Android"
        );
        Ok(result["structuredContent"].take())
    };
    let result = invoke();
    // Каждый вызов открывает собственный короткий сеанс, включая вызовы,
    // завершившиеся отказом доступа. Не повторяем команду при сбое транспорта.
    let _ = agent
        .delete(&url)
        .header("Authorization", auth)
        .header("Mcp-Protocol-Version", PROTOCOL)
        .header("Mcp-Session-Id", session)
        .call();
    result
}

fn response(response: &mut ureq::http::Response<ureq::Body>, id: u64) -> Result<Value> {
    ensure!(response.status() == 200, "Локальный MCP не принял запрос");
    let stream = response
        .headers()
        .get("content-type")
        .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
    let body = response.body_mut().with_config().limit(512 * 1024);
    let mut reply: Value = if stream {
        // Ответы Streamable HTTP с сеансом могут приходить как события SSE.
        let mut lines = BufReader::new(body.reader()).lines();
        loop {
            let line = lines
                .next()
                .context("Поток MCP завершился без ответа")?
                .context("Не удалось прочитать ответ локального MCP")?;
            if let Some(data) = line.strip_prefix("data:").map(str::trim)
                && !data.is_empty()
            {
                let message: Value =
                    serde_json::from_str(data).context("Некорректное событие MCP")?;
                if message["id"] == id {
                    break message;
                }
            }
        }
    } else {
        let bytes = body
            .read_to_vec()
            .context("Не удалось прочитать ответ локального MCP")?;
        serde_json::from_slice(&bytes).context("Некорректный ответ MCP")?
    };
    ensure!(
        reply["id"] == id && reply["jsonrpc"] == "2.0" && reply["result"].is_object(),
        "Локальный MCP не поддерживает этот вызов. Обновите приложение"
    );
    Ok(reply["result"].take())
}
