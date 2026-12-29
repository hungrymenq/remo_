//! Доступ MCP только к явно разрешённым сеансам открытого приложения.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{Phase, Session, control, exchange, forward::Forward, transport::Client};

#[derive(Default, Clone)]
pub(crate) struct Registry(Arc<Mutex<BTreeMap<String, Device>>>);

#[derive(Clone)]
pub(crate) struct Device {
    busy: Arc<tokio::sync::Mutex<()>>,
    name: String,
    transport: &'static str,
    phase: watch::Receiver<Phase>,
    jobs: mpsc::Sender<Job>,
    input: mpsc::Sender<TextJob>,
    cancel: CancellationToken,
}

pub(crate) struct Grant {
    registry: Registry,
    id: String,
    cancel: CancellationToken,
}

impl Grant {
    pub fn active(&self) -> bool {
        !self.cancel.is_cancelled()
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Ok(mut devices) = self.registry.0.lock() {
            devices.remove(&self.id);
        }
    }
}

impl Registry {
    pub fn grant(&self, session: &Session, name: String, transport: &'static str) -> Result<Grant> {
        ensure!(
            !session.cancel.is_cancelled() && matches!(*session.phase.borrow(), Phase::Streaming),
            "Дождитесь трансляции Android"
        );
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("Не удалось создать доступ к телефону"))?;
        // Идентификатор действует до отзыва. Серийный номер и адрес телефона остаются в GUI.
        let id = format!("{:032x}", u128::from_le_bytes(nonce));
        let cancel = session.cancel.child_token();
        let device = Device {
            busy: Arc::default(),
            name,
            transport,
            cancel: cancel.clone(),
            phase: session.phase.clone(),
            jobs: session.agent.clone(),
            input: session.mcp_text.clone(),
        };
        self.0
            .lock()
            .map_err(|_| anyhow::anyhow!("Список телефонов недоступен"))?
            .insert(id.clone(), device);
        Ok(Grant {
            registry: self.clone(),
            id,
            cancel,
        })
    }

    pub fn clear(&self) {
        if let Ok(mut devices) = self.0.lock() {
            for device in devices.values() {
                device.cancel.cancel();
            }
            devices.clear();
        }
    }

    pub fn list(&self) -> Result<Value> {
        let devices = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Список телефонов недоступен"))?;
        let list: Vec<_> = devices
            .iter()
            .filter_map(|(id, d)| {
                if d.cancel.is_cancelled() {
                    return None;
                }
                let status = match &*d.phase.borrow() {
                    Phase::Streaming => "Трансляция",
                    Phase::Recovering => "Восстановление видео",
                    Phase::Reconnecting => "Переподключение",
                    Phase::Ended(_) => return None,
                    _ => "Подключение",
                };
                Some(json!({"device_id":id,"name":d.name,"transport":d.transport,"status":status}))
            })
            .collect();
        Ok(json!({"devices":list}))
    }

    pub fn device(&self, id: &str) -> Result<Device> {
        let device = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Список телефонов недоступен"))?
            .get(id)
            .cloned()
            .context("Телефон не найден или доступ MCP отозван")?;
        device.check()?;
        Ok(device)
    }
}

pub(crate) enum Action {
    OpenTermux,
    OpenInstaller,
    Tap(u16, u16),
    Key(u8),
    Push(String, Vec<u8>),
    Pull(String),
    Screenshot,
    Forward,
    StopForward,
}

pub(crate) enum Reply {
    Done,
    Bytes(Vec<u8>),
    Port(u16),
}

pub(super) struct Job {
    action: Action,
    cancel: CancellationToken,
    reply: oneshot::Sender<Result<Reply>>,
}

pub(super) struct TextJob {
    pub bytes: Vec<u8>,
    pub cancel: CancellationToken,
    pub sent: oneshot::Sender<()>,
}

impl Device {
    pub fn reserve(&self) -> Result<tokio::sync::OwnedMutexGuard<()>> {
        self.busy
            .clone()
            .try_lock_owned()
            .context("Телефон выполняет другую команду MCP")
    }

    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.cancel.is_cancelled() && matches!(*self.phase.borrow(), Phase::Streaming),
            "Телефон недоступен или разрешение отозвано"
        );
        Ok(())
    }

    pub async fn text(&self, text: &str) -> Result<()> {
        self.check()?;
        ensure!(
            !text.is_empty() && text.len() <= 4096 && !text.chars().any(char::is_control),
            "Нужна одна строка до 4096 байт без управляющих символов"
        );
        let (sent, response) = oneshot::channel();
        self.input
            .try_send(TextJob {
                bytes: control::text(text, true),
                cancel: self.cancel.clone(),
                sent,
            })
            .map_err(|_| anyhow::anyhow!("Очередь ввода телефона недоступна"))?;
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("Доступ к телефону отозван"),
            result = timeout(Duration::from_secs(4), response) => {
                result.context("Ожидание передачи текста истекло")?.context("Передача текста отменена")?;
                self.check()
            }
        }
    }

    pub async fn call(&self, action: Action) -> Result<Reply> {
        self.check()?;
        let (reply, response) = oneshot::channel();
        self.jobs
            .try_send(Job {
                action,
                cancel: self.cancel.clone(),
                reply,
            })
            .map_err(|_| anyhow::anyhow!("Телефон занят или отключён"))?;
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => bail!("Доступ к телефону отозван"),
            result = response => {
                let reply = result.context("Телефон отключён")??;
                self.check()?;
                Ok(reply)
            }
        }
    }
}

pub(super) async fn serve(
    client: &mut Client,
    jobs: &mut mpsc::Receiver<Job>,
    phase: &watch::Sender<Phase>,
) {
    let mut forward = Forward::default();
    loop {
        let job = tokio::select! {
            job = jobs.recv() => match job { Some(job) => job, None => return },
            () = forward.serve(client) => continue,
        };
        let Job {
            action,
            cancel,
            reply,
        } = job;
        // Не прерываем запись пакета TLS посередине при отзыве разрешения.
        if cancel.is_cancelled()
            || reply.is_closed()
            || !matches!(*phase.borrow(), Phase::Streaming)
        {
            continue;
        }
        let result = timeout(
            Duration::from_secs(25),
            execute(client, &mut forward, action, &cancel),
        )
        .await
        .context("Телефон не ответил за 25 секунд")
        .and_then(|r| r);
        let _ = reply.send(result);
    }
}

async fn execute(
    client: &mut Client,
    forward: &mut Forward,
    action: Action,
    cancel: &CancellationToken,
) -> Result<Reply> {
    let command = match action {
        Action::Screenshot => return Ok(Reply::Bytes(exchange::screenshot(client).await?)),
        Action::Push(name, data) => {
            exchange::push(client, &name, &data, cancel).await?;
            return Ok(Reply::Done);
        }
        Action::Pull(name) => {
            return Ok(Reply::Bytes(exchange::pull(client, &name, cancel).await?));
        }
        Action::Forward => return Ok(Reply::Port(forward.start(client, cancel.clone()).await?)),
        Action::StopForward => {
            forward.stop();
            return Ok(Reply::Done);
        }
        Action::OpenTermux => "am start -W -n com.termux/.app.TermuxActivity".to_owned(),
        Action::OpenInstaller => {
            "am start -W -a android.intent.action.VIEW -d https://f-droid.org/packages/com.termux/"
                .to_owned()
        }
        Action::Tap(x, y) => format!("input tap {x} {y}"),
        Action::Key(code) => {
            ensure!(
                matches!(code, 3 | 4 | 19..=22 | 67 | 187),
                "Клавиша не разрешена"
            );
            format!("input keyevent {code}")
        }
    };
    // Только фиксированные команды и десятичные числа. Ответ не попадает в журнал.
    let action = format!("shell:{command} && echo RN_DONE");
    let mut stream = client
        .open(&action)
        .await?
        .context("Android отклонил действие")?;
    let mut data = Vec::new();
    while let Some(chunk) = stream.read_chunk().await? {
        ensure!(
            data.len() + chunk.len() <= 16384,
            "Ответ Android слишком велик"
        );
        data.extend_from_slice(&chunk);
    }
    let answer = String::from_utf8_lossy(&data);
    ensure!(
        answer.trim_end().ends_with("RN_DONE")
            && !answer.contains("Error:")
            && !answer.contains("Error type"),
        "Android не выполнил действие. Проверьте приложение и разрешения"
    );
    Ok(Reply::Done)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn permissions_are_isolated_and_revoked_immediately() -> Result<()> {
        let registry = Registry::default();
        let (a, _) = super::super::test_session();
        let (b, _) = super::super::test_session();
        assert_eq!(registry.list()?, json!({"devices":[]}));
        let grant = registry.grant(&a, "Телефон".into(), "USB")?;
        let second = registry.grant(&b, "Телефон".into(), "Wi-Fi")?;
        let mut client = registry.device(&grant.id)?;
        let guard = client.reserve()?;
        assert!(registry.device(&grant.id)?.reserve().is_err());
        assert!(registry.device(&second.id)?.reserve().is_ok());
        drop(guard);
        let (send, mut input) = mpsc::channel(1);
        client.input = send;
        assert!(client.text("проверка\n").await.is_err());
        let (result, ()) = tokio::join!(client.text("Привет"), async {
            let job = input.recv().await.unwrap();
            assert_eq!(job.bytes, control::text("Привет", true));
            job.sent.send(()).unwrap();
        });
        result?;
        drop(grant);
        assert!(client.text("Запрещено").await.is_err());
        assert!(registry.device(&second.id).is_ok());
        registry.clear();
        assert!(!second.active());
        a.cancel.cancel();
        b.cancel.cancel();
        a.task.await?;
        b.task.await?;
        Ok(())
    }
}
