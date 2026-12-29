//! Обмен с общей папкой Android по классическому протоколу ADB SYNC.

use std::{io::Cursor, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::{
    sync_record,
    transport::{Client, Stream},
};

pub(crate) const LIMIT: usize = 4 * 1024 * 1024;
const PNG_LIMIT: usize = 16 * 1024 * 1024;
const DATA_LIMIT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);
const DIRECTORY: &str = "/sdcard/Download/remote-nexus";
const FILE_TYPE: u32 = 0o170000;
const REGULAR: u32 = 0o100000;
const FOLDER: u32 = 0o040000;

pub(crate) fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=128).contains(&name.len())
            && !name.starts_with(['.', '-'])
            && !name.ends_with('.')
            && name.chars().all(|ch| ch.is_ascii_alphanumeric()
                || matches!(ch, 'А'..='я' | 'Ё' | 'ё' | '_' | '-' | '.')),
        "Укажите имя файла без пути. Допустимы русские и латинские буквы, цифры, точка, дефис и подчёркивание"
    );
    Ok(())
}

async fn header(stream: &mut Stream) -> Result<([u8; 4], u32)> {
    let mut kind = [0; 4];
    let mut value = [0; 4];
    stream.read_exact(&mut kind).await?;
    stream.read_exact(&mut value).await?;
    // При FAIL в ответе может оказаться путь или фрагмент содержимого.
    ensure!(&kind != b"FAIL", "Телефон отклонил передачу файла");
    Ok((kind, u32::from_le_bytes(value)))
}

async fn stat(stream: &mut Stream, path: &str) -> Result<(u32, usize)> {
    stream
        .write_all(&sync_record(b"STAT", path.as_bytes()))
        .await?;
    let (kind, mode) = header(stream).await?;
    ensure!(
        &kind == b"STAT",
        "Некорректный ответ на запрос сведений о файле"
    );
    let mut size = [0; 4];
    stream.read_exact(&mut size).await?;
    stream.read_exact(&mut [0; 4]).await?; // Время изменения.
    Ok((mode, u32::from_le_bytes(size) as usize))
}

async fn open_directory(client: &mut Client, create: bool) -> Result<Stream> {
    if create {
        // Имя от клиента MCP никогда не подставляется в команду оболочки.
        let mut mkdir = client
            .open(&format!("exec:mkdir -p {DIRECTORY}"))
            .await?
            .context("Не удалось открыть папку обмена Android")?;
        ensure!(
            mkdir.read_chunk().await?.is_none(),
            "Не удалось создать папку обмена Android"
        );
    }
    let mut stream = client
        .open("sync:")
        .await?
        .context("Телефон не поддерживает ADB SYNC")?;
    let (mode, _) = stat(&mut stream, DIRECTORY).await?;
    ensure!(
        mode & FILE_TYPE == FOLDER,
        "Папка Download/remote-nexus недоступна"
    );
    Ok(stream)
}

pub(super) async fn push(
    client: &mut Client,
    name: &str,
    bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<()> {
    validate_name(name)?;
    ensure!(bytes.len() <= LIMIT, "Файл превышает 4 МиБ");
    timeout(TIMEOUT, async {
        let mut stream = open_directory(client, true).await?;
        let path = format!("{DIRECTORY}/{name}");
        let (mode, _) = stat(&mut stream, &path).await?;
        ensure!(
            mode == 0,
            "Такое имя уже занято на телефоне. Выберите другое имя"
        );
        let destination = format!("{path},{}", REGULAR | 0o600);
        ensure!(!cancel.is_cancelled(), "Доступ к телефону отозван");
        stream
            .write_all(&sync_record(b"SEND", destination.as_bytes()))
            .await?;
        for data in bytes.chunks(DATA_LIMIT) {
            ensure!(!cancel.is_cancelled(), "Доступ к телефону отозван");
            stream.write_all(&sync_record(b"DATA", data)).await?;
        }
        let mut done = *b"DONE\0\0\0\0";
        let timestamp = time::OffsetDateTime::now_utc().unix_timestamp() as u32;
        done[4..].copy_from_slice(&timestamp.to_le_bytes());
        stream.write_all(&done).await?;
        let (kind, _) = header(&mut stream).await?;
        ensure!(&kind == b"OKAY", "Телефон не подтвердил запись файла");
        Ok(())
    })
    .await
    .context("Истекло время отправки файла на телефон")?
}

fn data_end(offset: usize, count: usize, expected: usize) -> Result<usize> {
    ensure!(
        (1..=DATA_LIMIT).contains(&count)
            && expected <= LIMIT
            && offset <= expected
            && count <= expected - offset,
        "Некорректный размер данных ADB"
    );
    Ok(offset + count)
}

pub(super) async fn pull(
    client: &mut Client,
    name: &str,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    validate_name(name)?;
    timeout(TIMEOUT, async {
        let mut stream = open_directory(client, false).await?;
        let path = format!("{DIRECTORY}/{name}");
        let (mode, expected) = stat(&mut stream, &path).await?;
        ensure!(
            mode & FILE_TYPE == REGULAR,
            "Нужен обычный файл в Download/remote-nexus"
        );
        ensure!(expected <= LIMIT, "Файл превышает 4 МиБ");
        stream
            .write_all(&sync_record(b"RECV", path.as_bytes()))
            .await?;
        let mut bytes = Vec::with_capacity(expected);
        loop {
            ensure!(!cancel.is_cancelled(), "Доступ к телефону отозван");
            let (kind, count) = header(&mut stream).await?;
            match &kind {
                b"DATA" => {
                    let offset = bytes.len();
                    let end = data_end(offset, count as usize, expected)?;
                    bytes.resize(end, 0);
                    stream.read_exact(&mut bytes[offset..]).await?;
                }
                b"DONE" => {
                    ensure!(bytes.len() == expected, "Файл изменился во время чтения");
                    return Ok(bytes);
                }
                _ => bail!("Неизвестный ответ при получении файла Android"),
            }
        }
    })
    .await
    .context("Истекло время получения файла с телефона")?
}

fn check_png(bytes: Vec<u8>) -> Result<Vec<u8>> {
    ensure!(
        bytes.len() <= PNG_LIMIT && bytes.ends_with(b"\0\0\0\0IEND\xaeB\x60\x82"),
        "Телефон не вернул целый снимок PNG"
    );
    let reader = || image::ImageReader::with_format(Cursor::new(&bytes), image::ImageFormat::Png);
    let (width, height) = reader()
        .into_dimensions()
        .context("Повреждён заголовок снимка")?;
    ensure!(
        (1..=8192).contains(&width)
            && (1..=8192).contains(&height)
            && width * height <= 16 * 1024 * 1024,
        "Недопустимый размер снимка Android"
    );
    let mut decoder = reader();
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    decoder.limits(limits);
    decoder
        .decode()
        .context("Повреждены данные снимка Android")?;
    Ok(bytes)
}

pub(super) async fn screenshot(client: &mut Client) -> Result<Vec<u8>> {
    timeout(TIMEOUT, async {
        let mut stream = client
            .open("exec:screencap -p")
            .await?
            .context("Телефон не поддерживает снимки экрана")?;
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.read_chunk().await? {
            ensure!(
                !chunk.is_empty() && chunk.len() <= PNG_LIMIT - bytes.len(),
                "Недопустимый размер снимка, предел 16 МиБ"
            );
            bytes.extend_from_slice(&chunk);
        }
        tokio::task::spawn_blocking(move || check_png(bytes))
            .await
            .context("Проверка снимка прервана")?
    })
    .await
    .context("Истекло время получения снимка Android")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    #[test]
    fn exchange_accepts_only_file_names() {
        for name in ["authorized_keys", "id_ed25519.pub", "Настройка-Ёж.sh"] {
            assert!(validate_name(name).is_ok());
        }
        for name in [
            "",
            ".",
            "..",
            "../keys",
            "/data/a",
            "a\\b",
            "a,b",
            "a:b",
            ".hidden",
            "-f",
            "a.",
            "a\0b",
            "a\nb",
            "a'b",
            "$(x)",
            "a;b",
            "a|b",
            &"a".repeat(129),
        ] {
            assert!(validate_name(name).is_err());
        }
    }

    #[test]
    fn sync_checks_each_block_and_the_total_length() {
        assert_eq!(
            data_end(LIMIT - DATA_LIMIT, DATA_LIMIT, LIMIT).unwrap(),
            LIMIT
        );
        assert!(data_end(0, 0, 0).is_err());
        assert!(data_end(0, DATA_LIMIT + 1, LIMIT).is_err());
        assert!(data_end(0, 1, LIMIT + 1).is_err());
        assert!(data_end(usize::MAX, 1, LIMIT).is_err());
        assert!(data_end(15, 2, 16).is_err());
    }

    #[test]
    fn screenshot_requires_complete_bounded_png() -> Result<()> {
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png).write_image(
            &[12, 34, 56],
            1,
            1,
            image::ExtendedColorType::Rgb8,
        )?;
        assert_eq!(check_png(png.clone())?, png);
        assert!(check_png(png[1..].to_vec()).is_err());
        png.pop();
        assert!(check_png(png).is_err());
        Ok(())
    }
}
