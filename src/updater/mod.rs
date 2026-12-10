use std::{
    fs::File,
    io::{self, Read, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use self_update::{ArchiveKind, Compression, Extract, backends::github::ReleaseList};
use semver::Version;
use sha2::{Digest, Sha256};
use ureq::{
    Agent,
    tls::{TlsConfig, TlsProvider},
};

const OWNER: &str = "hungrymenq";
const REPOSITORY: &str = "remo_";
const LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Clone)]
pub struct Available {
    pub version: Version,
    digest: String,
}

pub fn check() -> Result<Option<Available>> {
    let Some((archive, _, _)) = platform() else {
        return Ok(None);
    };
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let releases = ReleaseList::configure()
        .repo_owner(OWNER)
        .repo_name(REPOSITORY)
        .ureq_agent(agent(Duration::from_secs(12)))
        .build()?
        .fetch()
        .context("Не удалось проверить релизы GitHub")?;
    let available = releases
        .all()
        .iter()
        .filter_map(|release| {
            let version = Version::parse(release.version().trim_start_matches('v')).ok()?;
            if version <= current || !version.pre.is_empty() {
                return None;
            }
            let asset = release
                .assets()
                .iter()
                .find(|asset| asset.name() == archive)?;
            let digest = asset.digest()?.strip_prefix("sha256:")?;
            (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| {
                Available {
                    version,
                    digest: digest.to_ascii_lowercase(),
                }
            })
        })
        .max_by(|left, right| left.version.cmp(&right.version));
    Ok(available)
}

pub fn install(available: &Available, cache: &Path) -> Result<()> {
    let (archive, binary, kind) = platform().context("Для этой системы нет пакета обновления")?;
    let stage = tempfile::Builder::new()
        .prefix("обновление-")
        .tempdir_in(cache)?;
    let archive_path = stage.path().join(archive);
    let url = format!(
        "https://github.com/{OWNER}/{REPOSITORY}/releases/download/v{}/{archive}",
        available.version
    );
    let mut response = agent(Duration::from_secs(100))
        .get(&url)
        .call()
        .context("Не удалось скачать обновление")?;
    let mut file = File::create(&archive_path)?;
    let bytes = io::copy(
        &mut response.body_mut().as_reader().take(LIMIT + 1),
        &mut file,
    )?;
    ensure!(bytes <= LIMIT, "Архив обновления слишком велик");
    file.flush()?;
    drop(file);
    verify(&archive_path, &available.digest)?;
    Extract::from_source(&archive_path)
        .archive(kind)
        .extract_file(stage.path(), binary)?;
    let extracted = stage.path().join(binary);
    let metadata = extracted.symlink_metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "Пакет обновления не содержит исполняемый файл"
    );
    self_replace::self_replace(&extracted).context("Не удалось заменить приложение")
}

fn verify(path: &Path, expected: &str) -> Result<()> {
    let mut disk = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let size = disk.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        digest.update(&buffer[..size]);
    }
    let actual: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    ensure!(
        actual == expected,
        "Контрольная сумма обновления не совпадает"
    );
    Ok(())
}

fn agent(timeout: Duration) -> Agent {
    #[allow(
        deprecated,
        reason = "ring сохраняет существующий бэкенд и статическую сборку приложения"
    )]
    let provider = rustls::crypto::ring::default_provider();
    Agent::new_with_config(
        Agent::config_builder()
            .https_only(true)
            .timeout_global(Some(timeout))
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::Rustls)
                    .unversioned_rustls_crypto_provider(std::sync::Arc::new(provider))
                    .build(),
            )
            .build(),
    )
}

fn platform() -> Option<(&'static str, &'static str, ArchiveKind)> {
    const OS: &str = std::env::consts::OS;
    const ARCH: &str = std::env::consts::ARCH;
    match (OS, ARCH) {
        ("windows", "x86_64") => Some((
            "remote-nexus-windows-x86_64.zip",
            "remote-nexus.exe",
            ArchiveKind::Zip,
        )),
        ("linux", "x86_64") => Some((
            "remote-nexus-linux-x86_64.tar.gz",
            "remote-nexus",
            ArchiveKind::Tar(Some(Compression::Gz)),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_release_digest_before_installation() -> Result<()> {
        let mut archive = tempfile::NamedTempFile::new()?;
        archive.write_all(b"hello")?;
        archive.as_file_mut().flush()?;
        let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        verify(archive.path(), digest)?;
        archive.write_all(b" modified")?;
        archive.as_file_mut().flush()?;
        assert!(verify(archive.path(), digest).is_err());
        Ok(())
    }
}
