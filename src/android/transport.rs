use std::{future::Future, net::SocketAddr, pin::Pin};

use anyhow::{Context, Result};

use crate::config::vault::SharedVault;

use super::{Output, Phase, adb, wireless};

#[derive(Clone)]
pub enum Target {
    Usb(Box<nusb::DeviceInfo>),
    Wifi {
        id: String,
        address: Option<SocketAddr>,
    },
}

impl Target {
    pub(super) fn wifi(&self) -> bool {
        matches!(self, Self::Wifi { .. })
    }

    pub(super) async fn connect(
        self,
        vault: SharedVault,
        output: &Output,
    ) -> Result<(Client, Driver)> {
        match self {
            Self::Usb(device) => {
                let key = tokio::task::spawn_blocking(move || adb::load_key(&vault))
                    .await
                    .context("Не удалось подготовить ключ Android")??;
                let (client, link) =
                    adb::connect(&device, &key, || output.publish(Phase::Authorizing)).await?;
                Ok((Client::Usb(client), Box::pin(link.run())))
            }
            Self::Wifi { id, address } => {
                let (client, link) = wireless::connect(&vault, &id, address).await?;
                Ok((Client::Wifi(client), Box::pin(link.run())))
            }
        }
    }
}

type Driver = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

pub enum Client {
    Usb(adb::Client),
    Wifi(wireless::Client),
}

impl Client {
    pub async fn open(&mut self, service: &str) -> Result<Option<Stream>> {
        Ok(match self {
            Self::Usb(client) => client.open(service).await?.map(Stream::Usb),
            Self::Wifi(client) => client.open(service).await?.map(Stream::Wifi),
        })
    }
}

pub enum Stream {
    Usb(adb::Stream),
    Wifi(wireless::Stream),
}

impl Stream {
    pub async fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Usb(stream) => stream.read_chunk().await,
            Self::Wifi(stream) => stream.read_chunk().await,
        }
    }

    pub async fn read_exact(&mut self, buffer: &mut [u8]) -> Result<()> {
        match self {
            Self::Usb(stream) => stream.read_exact(buffer).await,
            Self::Wifi(stream) => stream.read_exact(buffer).await,
        }
    }

    pub async fn write_all(&mut self, data: &[u8]) -> Result<()> {
        match self {
            Self::Usb(stream) => stream.write_all(data).await,
            Self::Wifi(stream) => stream.write_all(data).await,
        }
    }
}
