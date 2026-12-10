use std::{collections::BTreeMap, net::SocketAddrV4, path::PathBuf};

use secrecy::SecretString;
use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Devices {
    pub identity: Option<Identity>,
    pub peers: BTreeMap<String, Peer>,
    pub incoming: BTreeMap<String, Trusted>,
    pub last_peer: Option<String>,
    pub folder: Option<PathBuf>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Identity {
    pub certificate: String,
    #[serde(serialize_with = "super::vault::serialize_secret")]
    pub key: SecretString,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Trusted {
    pub name: String,
    pub verifier: [u8; 32],
    #[serde(default)]
    pub desktop: DesktopPermission,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct DesktopPermission {
    pub view: bool,
    pub control: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Peer {
    pub name: String,
    pub address: SocketAddrV4,
    pub fingerprint: [u8; 32],
    #[serde(serialize_with = "super::vault::serialize_secret")]
    pub secret: SecretString,
}

#[cfg(feature = "agent")]
#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
pub enum StartMode {
    #[default]
    Ssh,
    Receive,
    Connect,
}
