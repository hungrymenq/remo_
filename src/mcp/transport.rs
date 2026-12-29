use std::{
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rmcp::{
    ServiceExt,
    transport::{
        stdio,
        streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        },
    },
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::{Access, Server};
use crate::config::{
    Paths, Settings,
    vault::{Credentials, UnlockedVault},
};

#[cfg(all(windows, feature = "android"))]
mod android;
#[cfg(all(windows, feature = "android"))]
pub(super) use android::android_proxy;

const TOKEN_ID: &str = "mcp-http-token";

pub fn token(vault: &mut UnlockedVault) -> Result<SecretString> {
    if let Some(Credentials::Password(token)) = vault.get(TOKEN_ID) {
        return Ok(token);
    }
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("Не удалось создать токен MCP"))?;
    let token = SecretString::from(URL_SAFE_NO_PAD.encode(bytes));
    vault.put(TOKEN_ID.to_owned(), Credentials::Password(token.clone()))?;
    Ok(token)
}

pub async fn serve_http(
    access: Access,
    port: u16,
    token: SecretString,
    stop: CancellationToken,
    started: impl FnOnce(),
) -> Result<()> {
    ensure!(port != 0, "Укажите порт MCP от 1 до 65535");
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let listener = TcpListener::bind(address)
        .await
        .context("Не удалось открыть порт MCP")?;
    #[cfg(all(windows, feature = "android"))]
    let _listener_marker = android::hold_listener(&access.paths, port)?;
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts([address.to_string(), format!("localhost:{port}")])
        .enforce_origin_validation()
        .with_max_request_body_bytes(512 * 1024)
        .with_cancellation_token(stop.child_token())
        .with_json_response(true);
    let transport = StreamableHttpService::new(
        move || {
            Ok(Server {
                access: access.clone(),
            })
        },
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let router =
        Router::new()
            .route_service("/mcp", transport)
            .layer(middleware::from_fn_with_state(
                SecretString::from(format!("Bearer {}", token.expose_secret())),
                authorize,
            ));
    started();
    axum::serve(listener, router)
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
        .context("Сервер MCP остановился с ошибкой")
}

async fn authorize(State(expected): State<SecretString>, request: Request, next: Next) -> Response {
    let correct = request
        .headers()
        .get(header::AUTHORIZATION)
        .is_some_and(|header| {
            bool::from(header.as_bytes().ct_eq(expected.expose_secret().as_bytes()))
        });
    if correct {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "Требуется токен MCP",
        )
            .into_response()
    }
}

pub async fn serve_stdio(paths: Paths) -> Result<()> {
    ensure!(
        Settings::load(&paths)?.mcp_enabled,
        "Включите MCP в настройках приложения"
    );
    let password = std::env::var("REMOTE_NEXUS_MASTER_PASSWORD")
        .map(SecretString::from)
        .context("Укажите REMOTE_NEXUS_MASTER_PASSWORD в окружении клиента MCP")?;
    let path = paths.vault();
    let vault =
        tokio::task::spawn_blocking(move || UnlockedVault::open(&path, &password)).await??;
    let access = Access::new(paths, Arc::new(Mutex::new(vault)), Default::default());
    Server { access }
        .serve(stdio())
        .await
        .context("Не удалось начать сеанс MCP")?
        .waiting()
        .await
        .context("Сеанс MCP завершён с ошибкой")?;
    Ok(())
}

pub fn copy_config(executable: &Path, http: Option<(u16, &SecretString)>) -> Result<String> {
    let config = if let Some((port, token)) = http {
        json!({ "mcpServers": { "remote-nexus": {
            "url": format!("http://127.0.0.1:{port}/mcp"),
            "headers": { "Authorization": format!("Bearer {}", token.expose_secret()) }
        } } })
    } else {
        json!({ "mcpServers": { "remote-nexus": {
            "command": executable, "args": ["--mcp-stdio"],
            "env": { "REMOTE_NEXUS_MASTER_PASSWORD": "УКАЖИТЕ_МАСТЕР_ПАРОЛЬ" }
        } } })
    };
    Ok(serde_json::to_string_pretty(&config)?)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};

    use super::*;

    fn read_response(response: &mut ureq::http::Response<ureq::Body>) -> Result<serde_json::Value> {
        assert_eq!(response.status().as_u16(), 200);
        if response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"))
        {
            for line in BufReader::new(response.body_mut().as_reader()).lines() {
                let line = line?;
                if let Some(data) = line.strip_prefix("data:").map(str::trim)
                    && !data.is_empty()
                {
                    return Ok(serde_json::from_str(data)?);
                }
            }
            anyhow::bail!("Поток MCP завершился без ответа")
        }
        Ok(response.body_mut().read_json()?)
    }

    #[tokio::test]
    async fn http_requires_local_origin_host_and_token() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let paths = Paths {
            executable: temporary.path().join("remote-nexus"),
            config: temporary.path().to_owned(),
            cache: temporary.path().to_owned(),
            logs: temporary.path().to_owned(),
        };
        let reservation = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = reservation.local_addr()?.port();
        Settings {
            mcp_enabled: true,
            mcp_port: port,
            ..Default::default()
        }
        .save(&paths)?;
        let password = SecretString::from("проверка-http");
        let mut vault = UnlockedVault::create(&paths.vault(), &password)?;
        let secret = token(&mut vault)?;
        let access = Access::new(paths, Arc::new(Mutex::new(vault)), Default::default());
        #[cfg(all(windows, feature = "android"))]
        let (access, stdio, instance, phones) = {
            let lock = access.paths.lock()?;
            let phones = crate::android::bridge::Registry::default();
            (
                access.clone().with_android(phones.clone()),
                access,
                lock,
                phones,
            )
        };
        drop(reservation);
        let stop = CancellationToken::new();
        let (ready, wait) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_http(
            access,
            port,
            secret.clone(),
            stop.clone(),
            move || {
                let _ = ready.send(());
            },
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), wait).await??;
        #[cfg(all(windows, feature = "android"))]
        {
            let devices = android_proxy(&stdio, "list_android_devices", json!({})).await?;
            assert_eq!(devices["devices"], json!([]));
            let (phone, _input) = crate::android::test_session();
            let permission = phones.grant(&phone, "Телефон".into(), "USB")?;
            let devices = android_proxy(&stdio, "list_android_devices", json!({})).await?;
            assert_eq!(devices["devices"][0]["name"], "Телефон");
            let id = &devices["devices"][0]["device_id"];
            assert!(id.is_string());
            drop(permission);
            let refused = android_proxy(
                &stdio,
                "android_screenshot",
                json!({"device_id":id,"local_name":"отказ.png"}),
            )
            .await
            .unwrap_err();
            assert!(refused.to_string().contains("доступ MCP отозван"));
            assert!(!stdio.paths.cache.join("mcp/отказ.png").exists());
            phone.cancel.cancel();
            phone.task.await?;
            assert!(android_proxy(&stdio, "ssh_exec", json!({})).await.is_err());
        }
        let result = tokio::task::spawn_blocking(move || {
            let agent = ureq::Agent::config_builder()
                .proxy(None)
                .http_status_as_error(false)
                .timeout_global(Some(std::time::Duration::from_secs(5)))
                .build().new_agent();
            let url = format!("http://127.0.0.1:{port}/mcp");
            let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"проверка","version":"1"}
            }}).to_string();
            let bearer = format!("Bearer {}", secret.expose_secret());
            let request = || agent.post(&url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream");
            assert_eq!(request().send(&init)?.status().as_u16(), 401);
            assert_eq!(request().header("Authorization", "Bearer invalid").send(&init)?.status().as_u16(), 401);
            assert_eq!(request().header("Authorization", &bearer).header("Origin", "https://site.invalid").send(&init)?.status().as_u16(), 403);
            assert!(request().header("Authorization", &bearer).header("Host", "site.invalid").send(&init)?.status().is_client_error());
            let mut initialized = request().header("Authorization", &bearer).send(&init)?;
            assert_eq!(initialized.status().as_u16(), 200);
            let session = initialized.headers().get("mcp-session-id").context("HTTP-сессия не создана")?.to_str()?.to_owned();
            let data = read_response(&mut initialized).context("Ответ инициализации MCP")?;
            assert!(data["result"]["capabilities"]["tools"].is_object());
            let request = || request().header("Authorization", &bearer)
                .header("Mcp-Session-Id", &session).header("Mcp-Protocol-Version", "2025-11-25");
            let authorized = request().send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)?;
            assert_eq!(authorized.status().as_u16(), 202);
            let mut tools = request().send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#)?;
            let list = read_response(&mut tools).context("Список инструментов MCP")?;
            let tools = list["result"]["tools"].as_array().context("Отсутствуют инструменты MCP")?;
            for name in ["list_android_devices", "android_exec_adb", "android_push_file", "android_pull_file", "android_screenshot"] {
                assert_eq!(tools.iter().any(|tool| tool["name"] == name), cfg!(all(windows, feature = "android")));
            }
            let mut results = request().send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_hosts","arguments":{}}}"#)?;
            let data = read_response(&mut results).context("Ответ инструмента MCP")?;
            assert_eq!(data["result"]["structuredContent"]["hosts"], json!([]));
            Ok::<_, anyhow::Error>(())
        }).await;
        stop.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(5), server).await???;
        result??;
        #[cfg(all(windows, feature = "android"))]
        {
            let error = android_proxy(&stdio, "list_android_devices", json!({}))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("запустите"));
            drop(instance);
        }
        Ok(())
    }
}
