use std::{
    fs, io,
    io::Read as _,
    path::{Path, PathBuf},
    ptr, slice,
};

use anyhow::{Context, Result, anyhow, ensure};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};
use zeroize::{Zeroize as _, Zeroizing};

use super::{Error, SharedVault, UnlockedVault, write_atomic};

const MAX_KEY_FILE: u64 = 16 * 1024;

fn key_path(path: &Path) -> PathBuf {
    path.with_file_name("vault.windows-key")
}

pub fn enabled(path: &Path) -> io::Result<bool> {
    key_path(path).try_exists()
}

pub fn set(vault: &SharedVault, enable: bool) -> Result<()> {
    let (file, key) = {
        let vault = vault.lock().map_err(|_| anyhow!("Хранилище недоступно"))?;
        (key_path(&vault.path), enable.then(|| vault.key.clone()))
    };
    if let Some(key) = key {
        let protected = crypt(&*key, true).context("Windows не защитила ключ хранилища")?;
        write_atomic(&file, protected.bytes(), true)
            .context("Не удалось записать защищённый Windows ключ")?;
    } else {
        match fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("Не удалось удалить ключ авторазблокировки"),
        }
    }
    Ok(())
}

pub fn open(path: &Path) -> Result<UnlockedVault, Error> {
    let key = load_key(path).map_err(Error::WindowsUnlock)?;
    UnlockedVault::open_with_key(path, |_| Ok(key))
        .map_err(|error| Error::WindowsUnlock(error.into()))
}

fn load_key(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let mut encrypted = Vec::new();
    fs::File::open(key_path(path))?
        .take(MAX_KEY_FILE + 1)
        .read_to_end(&mut encrypted)?;
    ensure!(
        !encrypted.is_empty() && encrypted.len() as u64 <= MAX_KEY_FILE,
        "Повреждён файл авторазблокировки Windows"
    );
    let decrypted = crypt(&encrypted, false)?;
    let mut key = Zeroizing::new([0; 32]);
    ensure!(
        decrypted.bytes().len() == key.len(),
        "Неверный размер ключа хранилища"
    );
    key.copy_from_slice(decrypted.bytes());
    Ok(key)
}

struct DpapiBlob(CRYPT_INTEGER_BLOB);

impl DpapiBlob {
    fn bytes(&self) -> &[u8] {
        // DPAPI возвращает выделенный буфер длиной cbData до вызова LocalFree.
        unsafe { slice::from_raw_parts(self.0.pbData, self.0.cbData as usize) }
    }
}

impl Drop for DpapiBlob {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            unsafe {
                slice::from_raw_parts_mut(self.0.pbData, self.0.cbData as usize).zeroize();
                LocalFree(self.0.pbData.cast());
            }
        }
    }
}

fn crypt(bytes: &[u8], protect: bool) -> io::Result<DpapiBlob> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = DpapiBlob(CRYPT_INTEGER_BLOB::default());
    // Входной DATA_BLOB в обеих функциях используется только для чтения.
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &input,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output.0,
            )
        } else {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output.0,
            )
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if output.0.pbData.is_null() || output.0.cbData == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows вернула пустой ключ",
        ));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use secrecy::SecretString;

    use super::*;

    #[test]
    fn reopens_the_same_vault_using_dpapi_and_supports_disabling_it() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let path = folder.path().join("vault.enc");
        let password = SecretString::from("Тестовый мастер-пароль".to_owned());
        let vault = Arc::new(Mutex::new(UnlockedVault::create(&path, &password)?));
        assert!(!enabled(&path)?);
        set(&vault, true)?;
        assert!(enabled(&path)?);

        let other = folder.path().join("другой");
        fs::create_dir(&other)?;
        let another_path = other.join("vault.enc");
        UnlockedVault::create(&another_path, &password)?;
        fs::copy(key_path(&path), key_path(&another_path))?;
        assert!(matches!(open(&another_path), Err(Error::WindowsUnlock(_))));

        drop(vault);
        let reopened = Arc::new(Mutex::new(open(&path)?));
        set(&reopened, false)?;
        assert!(!enabled(&path)?);
        assert!(matches!(open(&path), Err(Error::WindowsUnlock(_))));
        UnlockedVault::open(&path, &password)?;
        Ok(())
    }
}
