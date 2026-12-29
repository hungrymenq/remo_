//! Локальный проброс SSH одного разрешённого сеанса Android.

use std::{future::pending, net::Ipv4Addr, sync::Arc};

use anyhow::{Context, Result, ensure};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
};
use tokio_util::sync::CancellationToken;

use super::transport::Client;

const TERMUX_SSH: &str = "tcp:8022";
// У Wi-Fi восемь каналов. Оставляем место для scrcpy, обмена и управления.
const MAX_CLIENTS: usize = 2;

#[derive(Default)]
pub(super) struct Forward(Option<Listener>);

struct Listener {
    port: u16,
    stop: CancellationToken,
    clients: mpsc::Receiver<(TcpStream, OwnedSemaphorePermit)>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Forward {
    pub(super) async fn start(
        &mut self,
        _client: &mut Client,
        cancel: CancellationToken,
    ) -> Result<u16> {
        self.listen(cancel).await
    }

    async fn listen(&mut self, cancel: CancellationToken) -> Result<u16> {
        ensure!(!cancel.is_cancelled(), "Доступ к телефону отозван");
        if let Some(listener) = &self.0
            && !listener.stop.is_cancelled()
        {
            return Ok(listener.port);
        }
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .context("Не удалось открыть локальный порт для Termux")?;
        let port = socket.local_addr()?.port();
        let stop = cancel.child_token();
        let shutdown = stop.clone();
        let (tx, clients) = mpsc::channel(MAX_CLIENTS);
        // Слушатель закрывается при отзыве разрешения, даже если очередь команд занята.
        tokio::spawn(async move {
            let _guard = shutdown.drop_guard_ref();
            let slots = Arc::new(Semaphore::new(MAX_CLIENTS));
            loop {
                let accepted = tokio::select! {
                    biased;
                    () = shutdown.cancelled() => break,
                    result = socket.accept() => result,
                };
                let Ok((stream, _)) = accepted else { break };
                if let Ok(slot) = slots.clone().try_acquire_owned() {
                    let _ = tx.try_send((stream, slot));
                }
            }
        });
        self.0 = Some(Listener {
            port,
            stop,
            clients,
        });
        Ok(port)
    }

    pub(super) fn stop(&mut self) {
        self.0 = None;
    }

    pub(super) async fn serve(&mut self, client: &mut Client) {
        let Some(listener) = &mut self.0 else {
            return pending().await;
        };
        let Some((socket, slot)) = listener.clients.recv().await else {
            self.stop();
            return;
        };
        if listener.stop.is_cancelled() {
            self.stop();
            return;
        }
        let stop = listener.stop.child_token();
        // Резервируем номер USB-канала до запуска задачи. Внешний select!
        // не прерывает открытие канала при получении другой команды.
        let _ = socket.set_nodelay(true);
        match client {
            Client::Usb(usb) => {
                let open = usb.open(TERMUX_SSH);
                tokio::spawn(async move {
                    let _slot = slot;
                    tokio::select! {
                        biased;
                        () = stop.cancelled() => {},
                        () = async {
                            if let Ok(Some(mut stream)) = open.await {
                                let _ = stream.forward(socket).await;
                            }
                        } => {}
                    }
                });
            }
            Client::Wifi(wifi) => {
                let wifi = wifi.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    if !stop.is_cancelled()
                        && let Ok(Some(stream)) = wifi.open(TERMUX_SSH).await
                    {
                        let _ = stream.forward(socket, stop).await;
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn ports_are_isolated_and_released_on_revocation() -> Result<()> {
        let mut first = Forward::default();
        let mut second = Forward::default();
        let cancel = CancellationToken::new();
        let p1 = first.listen(cancel.clone()).await?;
        let p2 = second.listen(CancellationToken::new()).await?;
        assert_ne!(p1, p2);
        assert_eq!(first.listen(cancel.clone()).await?, p1);
        let _client = TcpStream::connect((Ipv4Addr::LOCALHOST, p1)).await?;
        let (socket, _slot) = timeout(
            Duration::from_secs(2),
            first.0.as_mut().unwrap().clients.recv(),
        )
        .await?
        .unwrap();
        assert_eq!(socket.local_addr()?.ip(), Ipv4Addr::LOCALHOST);
        cancel.cancel();
        assert!(first.listen(cancel).await.is_err());
        assert!(
            timeout(
                Duration::from_secs(2),
                first.0.as_mut().unwrap().clients.recv()
            )
            .await?
            .is_none()
        );
        assert!(!second.0.as_ref().unwrap().stop.is_cancelled());
        let revoked = second.0.as_ref().unwrap().stop.clone();
        second.stop();
        assert!(revoked.is_cancelled());
        Ok(())
    }
}
