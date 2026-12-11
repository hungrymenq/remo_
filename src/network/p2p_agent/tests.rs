use russh_sftp::protocol::SftpString;

use super::*;
use crate::{
    config::vault::UnlockedVault,
    network::files::{Command, Event, Transfer},
};

#[cfg(windows)]
use crate::config::vault::windows_unlock;

#[tokio::test]
async fn joins_by_token_transfers_files_and_remembers_after_restart() -> Result<()> {
    let fixture = tempfile::tempdir()?;
    let root = fixture.path().join("обмен");
    let local = fixture.path().join("локальные");
    let cache = fixture.path().join("частичные");
    fs::create_dir_all(&local).await?;
    fs::create_dir_all(&cache).await?;
    let password = SecretString::from("пароль локальной проверки");
    let host_path = fixture.path().join("host.enc");
    let client_path = fixture.path().join("client.enc");
    let host = Arc::new(Mutex::new(UnlockedVault::create(&host_path, &password)?));
    #[cfg(windows)]
    windows_unlock::set(&host, true)?;
    let guest = Arc::new(Mutex::new(UnlockedVault::create(&client_path, &password)?));
    let server = Listener::start(host, root.clone(), 0, |_| {}).await?;
    let code = server.invite(Ipv4Addr::LOCALHOST, true)?;
    let mut invalid = Invitation::parse(code.expose_secret())?;
    let port = invalid.address.port();
    invalid.fingerprint[0] ^= 0x01;
    let invalid = Target::Code {
        text: invalid.encode()?,
        remember: true,
    };
    assert!(Client::connect(invalid, guest.clone()).await.is_err());
    let retry = Target::Code {
        text: code.clone(),
        remember: true,
    };

    let client = Client::connect(
        Target::Code {
            text: code,
            remember: true,
        },
        guest,
    )
    .await?;
    let id = client.id.clone().context("Устройство не сохранилось")?;
    let (commands, mut inbox) = tokio::sync::mpsc::channel(8);
    let (out, mut events) = tokio::sync::mpsc::unbounded_channel();
    let transfer = tokio::spawn(async move {
        let report = |event| {
            let _ = out.send(event);
        };
        client.transfer_loop(&mut inbox, &report, &cache).await;
    });
    let original = local.join("кириллица.txt");
    let content = "проверка".repeat(15_000);
    fs::write(&original, &content).await?;
    let remote = SftpString::from("/кириллица.txt");
    commands
        .send(Command::Transfer {
            id: 1,
            transfer: Transfer::Upload {
                local: original,
                remote: remote.clone(),
            },
        })
        .await?;
    transfer_finished(&mut events, 1).await?;
    assert_eq!(
        fs::read_to_string(root.join("кириллица.txt")).await?,
        content
    );
    let downloaded = local.join("копия.txt");
    commands
        .send(Command::Transfer {
            id: 2,
            transfer: Transfer::Download {
                remote,
                local: downloaded.clone(),
            },
        })
        .await?;
    transfer_finished(&mut events, 2).await?;
    assert_eq!(fs::read_to_string(downloaded).await?, content);
    drop(commands);
    timeout(Duration::from_secs(5), transfer)
        .await
        .context("Завершение файловой задачи")??;
    let reopened_guest = Arc::new(Mutex::new(UnlockedVault::open(&client_path, &password)?));
    assert!(
        Client::connect(retry, reopened_guest.clone())
            .await
            .is_err()
    );
    if let Some(task) = server.shutdown() {
        // Слушатель ждёт окончания всех соединений, включая отклонённое приглашение.
        timeout(Duration::from_secs(25), task)
            .await
            .context("Завершение первого слушателя")??;
    }

    #[cfg(windows)]
    let reopened_host = windows_unlock::open(&host_path)?;
    #[cfg(not(windows))]
    let reopened_host = UnlockedVault::open(&host_path, &password)?;
    let reopened_host = Arc::new(Mutex::new(reopened_host));
    let restarted = Listener::start(reopened_host.clone(), root, port, |_| {}).await?;
    let saved = lock_vault(&reopened_guest)?
        .devices()
        .peers
        .get(&id)
        .cloned()
        .context("Пара не сохранилась на диске")?;
    let client = Client::connect(
        Target::Saved {
            id: id.clone(),
            peer: saved.clone(),
        },
        reopened_guest.clone(),
    )
    .await?;
    let sftp = client.files().await?;
    assert!(sftp.canonicalize("/../host.enc").await.is_err());
    assert_eq!(sftp.read("/кириллица.txt").await?, content.as_bytes());
    #[cfg(all(windows, feature = "remote-screen"))]
    {
        let link = client
            .desktop_link()
            .context("Поток рабочего стола недоступен")?;
        let viewer =
            desktop::Viewer::start(link, &tokio::runtime::Handle::current(), Default::default());
        let notice = tokio::task::spawn_blocking(move || {
            viewer.notices.recv_timeout(Duration::from_secs(5))
        })
        .await??;
        assert!(
            matches!(notice, desktop::Notice::End(text) if text.contains("Разрешите просмотр"))
        );
        assert_eq!(sftp.read("/кириллица.txt").await?, content.as_bytes());
    }
    lock_vault(&reopened_host)?.update_devices(|data| data.incoming.remove(&id))?;
    restarted.disconnect(&id);
    timeout(Duration::from_secs(5), client.link.closed())
        .await
        .context("Отзыв доступа")?;
    assert!(
        Client::connect(Target::Saved { id, peer: saved }, reopened_guest)
            .await
            .is_err()
    );
    Ok(())
}

async fn transfer_finished(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
    expected: u64,
) -> Result<()> {
    timeout(Duration::from_secs(12), async {
        while let Some(event) = events.recv().await {
            if let Event::Done { id, result } = event {
                assert_eq!(id, expected);
                return result.map_err(anyhow::Error::msg);
            }
        }
        bail!("Файловый канал закрылся до завершения передачи")
    })
    .await
    .context("Ожидание завершения передачи файла")?
}
