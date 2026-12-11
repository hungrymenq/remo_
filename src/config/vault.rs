use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::{
    XChaCha20Poly1305,
    aead::{Aead, KeyInit, Payload},
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;
use zeroize::Zeroizing;

use super::write_atomic;

#[cfg(windows)]
pub mod windows_unlock;

const FORMAT: [u8; 8] = *b"RNVAULT\x01";
const SALT_BYTES: usize = 16;
const NONCE_BYTES: usize = 24;
const HEADER_BYTES: usize = FORMAT.len() + SALT_BYTES + NONCE_BYTES;

#[derive(Debug, Error)]
pub enum Error {
    #[error("Не удалось прочитать хранилище")]
    Read(#[source] io::Error),
    #[error("Не удалось сохранить хранилище")]
    Write(#[source] io::Error),
    #[error("Формат хранилища повреждён или не поддерживается")]
    Format,
    #[error("Неверный мастер-пароль или хранилище повреждено")]
    Authentication,
    #[error("Не удалось получить случайные данные")]
    Random,
    #[error("Не удалось вычислить ключ шифрования")]
    Key,
    #[error("Не удалось зашифровать хранилище")]
    Encrypt,
    #[cfg(windows)]
    #[error("Авторазблокировка Windows недоступна. Введите мастер-пароль.")]
    WindowsUnlock(#[source] anyhow::Error),
}

#[derive(Clone, Deserialize, Serialize)]
pub enum Credentials {
    Password(#[serde(serialize_with = "serialize_secret")] SecretString),
    Key {
        #[serde(serialize_with = "serialize_secret")]
        private_key: SecretString,
        #[serde(serialize_with = "serialize_secret")]
        passphrase: SecretString,
    },
}

pub(crate) fn serialize_secret<S: Serializer>(
    secret: &SecretString,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(secret.expose_secret())
}

#[derive(Default, Deserialize, Serialize)]
struct Contents {
    secrets: BTreeMap<String, Credentials>,
    #[serde(default)]
    devices: super::devices::Devices,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_optional_secret"
    )]
    android_key: Option<SecretString>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    android_wifi: BTreeMap<String, AndroidWifi>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct AndroidWifi {
    pub name: String,
    pub paired_ip: std::net::IpAddr,
    pub address: Option<std::net::SocketAddr>,
    pub public_key: Option<[u8; 32]>,
}

fn serialize_optional_secret<S: Serializer>(
    key: &Option<SecretString>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    key.as_ref()
        .map(ExposeSecret::expose_secret)
        .serialize(serializer)
}

pub struct UnlockedVault {
    path: PathBuf,
    key: Zeroizing<[u8; 32]>,
    salt: [u8; SALT_BYTES],
    contents: Contents,
}

pub type SharedVault = Arc<Mutex<UnlockedVault>>;

impl UnlockedVault {
    #[cfg(all(windows, feature = "android"))]
    pub fn android_wifi(&self) -> &BTreeMap<String, AndroidWifi> {
        &self.contents.android_wifi
    }

    #[cfg(all(windows, feature = "android"))]
    pub fn set_android_wifi(
        &mut self,
        id: String,
        device: Option<AndroidWifi>,
    ) -> Result<(), Error> {
        let previous = match device {
            Some(device) => self.contents.android_wifi.insert(id.clone(), device),
            None => self.contents.android_wifi.remove(&id),
        };
        if let Err(error) = self.persist(true) {
            match previous {
                Some(device) => self.contents.android_wifi.insert(id, device),
                None => self.contents.android_wifi.remove(&id),
            };
            return Err(error);
        }
        Ok(())
    }

    #[cfg(all(windows, feature = "android"))]
    pub fn android_key(&self) -> Option<&SecretString> {
        self.contents.android_key.as_ref()
    }

    #[cfg(all(windows, feature = "android"))]
    pub fn store_android_key(&mut self, key: SecretString) -> Result<(), Error> {
        let previous = self.contents.android_key.replace(key);
        if let Err(error) = self.persist(true) {
            self.contents.android_key = previous;
            return Err(error);
        }
        Ok(())
    }

    #[cfg(feature = "agent")]
    pub fn devices(&self) -> &super::devices::Devices {
        &self.contents.devices
    }

    #[cfg(feature = "agent")]
    pub fn update_devices<T>(
        &mut self,
        update: impl FnOnce(&mut super::devices::Devices) -> T,
    ) -> Result<T, Error> {
        let previous = self.contents.devices.clone();
        let value = update(&mut self.contents.devices);
        if let Err(error) = self.persist(true) {
            self.contents.devices = previous;
            return Err(error);
        }
        Ok(value)
    }
    pub fn create(path: &Path, password: &SecretString) -> Result<Self, Error> {
        let mut salt = [0; SALT_BYTES];
        getrandom::fill(&mut salt).map_err(|_| Error::Random)?;
        let key = derive_key(password, &salt)?;
        let vault = Self {
            path: path.to_owned(),
            key,
            salt,
            contents: Contents::default(),
        };
        vault.persist(false)?;
        Ok(vault)
    }

    fn persist(&self, replace: bool) -> Result<(), Error> {
        let mut nonce = [0; NONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|_| Error::Random)?;
        let mut data = Vec::from(FORMAT);
        data.extend_from_slice(&self.salt);
        data.extend_from_slice(&nonce);
        let plaintext =
            Zeroizing::new(serde_json::to_vec(&self.contents).map_err(|_| Error::Format)?);
        let ciphertext = XChaCha20Poly1305::new((&*self.key).into())
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: &plaintext,
                    aad: &data,
                },
            )
            .map_err(|_| Error::Encrypt)?;
        data.extend_from_slice(&ciphertext);
        write_atomic(&self.path, &data, replace).map_err(Error::Write)
    }

    pub fn open(path: &Path, password: &SecretString) -> Result<Self, Error> {
        Self::open_with_key(path, |salt| derive_key(password, salt))
    }

    fn open_with_key(
        path: &Path,
        key: impl FnOnce(&[u8; SALT_BYTES]) -> Result<Zeroizing<[u8; 32]>, Error>,
    ) -> Result<Self, Error> {
        let data = fs::read(path).map_err(Error::Read)?;
        let (header, ciphertext) = data.split_at_checked(HEADER_BYTES).ok_or(Error::Format)?;
        let (format, fields) = header.split_at(FORMAT.len());
        if format != FORMAT || ciphertext.len() < 16 {
            return Err(Error::Format);
        }
        let (salt, nonce) = fields.split_at(SALT_BYTES);
        let nonce: [u8; NONCE_BYTES] = nonce.try_into().map_err(|_| Error::Format)?;
        let salt: [u8; SALT_BYTES] = salt.try_into().map_err(|_| Error::Format)?;
        let key = key(&salt)?;
        let content = Zeroizing::new(
            XChaCha20Poly1305::new((&*key).into())
                .decrypt(
                    &nonce.into(),
                    Payload {
                        msg: ciphertext,
                        aad: header,
                    },
                )
                .map_err(|_| Error::Authentication)?,
        );
        let contents = serde_json::from_slice(&content).map_err(|_| Error::Format)?;
        Ok(Self {
            path: path.to_owned(),
            key,
            salt,
            contents,
        })
    }

    pub fn get(&self, id: &str) -> Option<Credentials> {
        self.contents.secrets.get(id).cloned()
    }

    pub fn put(&mut self, id: String, credentials: Credentials) -> Result<(), Error> {
        let previous = self.contents.secrets.insert(id.clone(), credentials);
        if let Err(error) = self.persist(true) {
            if let Some(previous) = previous {
                self.contents.secrets.insert(id, previous);
            } else {
                self.contents.secrets.remove(&id);
            }
            return Err(error);
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<(), Error> {
        if let Some(previous) = self.contents.secrets.remove(id)
            && let Err(error) = self.persist(true)
        {
            self.contents.secrets.insert(id.to_owned(), previous);
            return Err(error);
        }
        Ok(())
    }
}

fn derive_key(password: &SecretString, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, Error> {
    let params = Params::new(64 * 1024, 3, 1, Some(32)).map_err(|_| Error::Key)?;
    let mut key = Zeroizing::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.expose_secret().as_bytes(), salt, &mut *key)
        .map_err(|_| Error::Key)?;
    Ok(key)
}
