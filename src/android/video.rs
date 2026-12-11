use std::{future::pending, time::Duration};

use anyhow::{Context, Result, ensure};
use eframe::egui::ColorImage;
use openh264::{decoder::Decoder, formats::YUVSource};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};

use super::{Output, Phase, SIZE_TIMEOUT, transport::Stream};

const MAX_PACKET: usize = 4 * 1024 * 1024;
const RESET_VIDEO: &[u8] = &[17];
const RESET_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy)]
pub struct Profile {
    pub size: usize,
    pub fps: u8,
    pub bit_rate: u32,
}

pub fn profiles(wifi: bool) -> [Profile; 2] {
    [
        if wifi {
            Profile {
                size: 1024,
                fps: 24,
                bit_rate: 2_500_000,
            }
        } else {
            Profile {
                size: 1280,
                fps: 30,
                bit_rate: 4_000_000,
            }
        },
        Profile {
            size: 800,
            fps: 20,
            bit_rate: 1_500_000,
        },
    ]
}

#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("Android не прислал готовый кадр после перезапуска кодировщика")]
    FrameTimeout,
    #[error("Не удалось восстановить декодирование видеопотока Android")]
    Decoder(#[source] openh264::Error),
}

pub struct Packet {
    config: bool,
    key: bool,
    payload: Vec<u8>,
}

fn packet_meta(header: &[u8; 12]) -> Result<(usize, bool, bool)> {
    let size = u32::from_be_bytes(header[8..].try_into().unwrap()) as usize;
    ensure!(
        (1..=MAX_PACKET).contains(&size),
        "Недопустимый размер кадра Android"
    );
    Ok((size, header[0] & 0x80 != 0, header[0] & 0x40 != 0))
}

pub async fn read(
    mut stream: Stream,
    packets: mpsc::Sender<Packet>,
    profile: Profile,
) -> Result<()> {
    let mut codec = [0; 4];
    let mut dimensions = [0; 8];
    timeout(SIZE_TIMEOUT, stream.read_exact(&mut codec))
        .await
        .context(VideoError::FrameTimeout)??;
    ensure!(&codec == b"h264", "Android не запустил кодировщик H.264");
    timeout(SIZE_TIMEOUT, stream.read_exact(&mut dimensions))
        .await
        .context(VideoError::FrameTimeout)??;
    ensure!(
        dimensions
            .as_chunks::<4>()
            .0
            .iter()
            .all(|value| (1..=profile.size as u32).contains(&u32::from_be_bytes(*value))),
        "Недопустимое разрешение экрана Android"
    );
    loop {
        let mut header = [0; 12];
        stream.read_exact(&mut header).await?;
        let (size, config, key) = packet_meta(&header)?;
        let mut payload = vec![0; size];
        timeout(SIZE_TIMEOUT, stream.read_exact(&mut payload))
            .await
            .context("Прервалась передача кадра Android")??;
        packets
            .send(Packet {
                config,
                key,
                payload,
            })
            .await
            .context("Декодер Android остановлен")?;
    }
}

pub async fn control(
    mut stream: Stream,
    commands: &mut mpsc::Receiver<Vec<u8>>,
    mut resets: mpsc::Receiver<()>,
    output: &Output,
) -> Result<()> {
    let mut status = output.status.subscribe();
    let mut deadline = Some(Instant::now() + SIZE_TIMEOUT);
    let mut reset_open = true;
    loop {
        if matches!(*status.borrow_and_update(), Phase::Streaming) {
            deadline = None;
        }
        tokio::select! {
            biased;
            request = resets.recv(), if reset_open => {
                if request.is_some() {
                    let recovered = matches!(*status.borrow(), Phase::Streaming);
                    if !recovered {
                        stream.write_all(RESET_VIDEO).await?;
                        deadline = Some(Instant::now() + RESET_TIMEOUT);
                    }
                } else {
                    reset_open = false;
                }
            }
            result = status.changed() => { result.context("Поток Android завершён")?; }
            () = async { match deadline { Some(deadline) => sleep_until(deadline).await, None => pending().await } } => {
                return Err(VideoError::FrameTimeout.into());
            }
            bytes = commands.recv() => {
                let Some(bytes) = bytes else { return Ok(()) };
                stream.write_all(&bytes).await?;
            }
        }
    }
}

pub fn decode(
    mut packets: mpsc::Receiver<Packet>,
    reset: mpsc::Sender<()>,
    output: &Output,
    profile: Profile,
) -> Result<()> {
    let mut decoder = Decoder::new().context("Не удалось запустить декодер H.264")?;
    let mut rgb = Vec::new();
    let mut config = Vec::new();
    let mut new_config = false;
    let mut live = false;
    let mut waiting = false;
    let mut failures = 0;
    while let Some(packet) = packets.blocking_recv() {
        if packet.config {
            if !new_config {
                config.clear();
            }
            ensure!(
                config.len() + packet.payload.len() <= MAX_PACKET,
                "Недопустимая конфигурация видеопотока Android"
            );
            config.extend_from_slice(&packet.payload);
            new_config = true;
            continue;
        }
        if waiting && !packet.key {
            continue;
        }
        let payload = if !config.is_empty() && (std::mem::take(&mut new_config) || waiting) {
            let mut with_config = Vec::with_capacity(config.len() + packet.payload.len());
            with_config.extend_from_slice(&config);
            with_config.extend_from_slice(&packet.payload);
            with_config
        } else {
            packet.payload
        };
        waiting = false;
        let frame = match decoder.decode(&payload) {
            Ok(Some(frame)) => frame,
            Ok(None) => continue,
            Err(error) => {
                failures += 1;
                tracing::warn!(причина = %error, попытка = failures, "Декодер Android потерял кадр H.264");
                if failures > 2 {
                    return Err(VideoError::Decoder(error).into());
                }
                live = false;
                waiting = true;
                decoder = Decoder::new().context("Не удалось перезапустить декодер H.264")?;
                output.publish(Phase::Recovering);
                let _ = reset.try_send(());
                continue;
            }
        };
        failures = 0;
        let (width, height) = frame.dimensions();
        ensure!(
            (1..=profile.size).contains(&width) && (1..=profile.size).contains(&height),
            "Недопустимое разрешение кадра Android"
        );
        rgb.resize(width * height * 3, 0);
        frame.write_rgb8(&mut rgb);
        let image = ColorImage::from_rgb([width, height], &rgb);
        if let Ok(mut latest) = output.frame.lock() {
            *latest = Some(image);
        }
        if live {
            output.ctx.request_repaint();
        } else {
            live = true;
            output.publish(Phase::Streaming);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use eframe::egui;
    use openh264::{
        encoder::Encoder,
        formats::{RgbSliceU8, YUVBuffer},
    };
    use tokio::sync::watch;

    use super::*;

    #[test]
    fn packet_meta_limits_frame_and_reads_scrcpy_flags() {
        let mut header = [0; 12];
        assert!(packet_meta(&header).is_err());
        header[0] = 0x40;
        header[8..].copy_from_slice(&300u32.to_be_bytes());
        assert_eq!(packet_meta(&header).unwrap(), (300, false, true));
        header[0] = 0x80;
        assert_eq!(packet_meta(&header).unwrap(), (300, true, false));
        header[8..].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(packet_meta(&header).is_err());
    }

    fn frame(dimensions: (usize, usize)) -> Packet {
        let mut encoder = Encoder::new().unwrap();
        let rgb = vec![127; dimensions.0 * dimensions.1 * 3];
        let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, dimensions));
        Packet {
            config: false,
            key: true,
            payload: encoder.encode(&yuv).unwrap().to_vec(),
        }
    }

    #[test]
    fn decoder_resumes_at_keyframe_and_rotates() {
        let (status, phase) = watch::channel(Phase::Starting);
        let output = Output {
            ctx: egui::Context::default(),
            status,
            frame: Arc::new(Mutex::new(None)),
        };
        let (tx, rx) = mpsc::channel(4);
        let (reset, mut requested) = mpsc::channel(1);
        tx.blocking_send(frame((64, 128))).unwrap();
        // Усечённый SPS приводит к ошибке OpenH264. Промежуточный пакет пропускается до IDR.
        tx.blocking_send(Packet {
            config: false,
            key: false,
            payload: vec![0, 0, 0, 1, 0x67, 0x42, 0x80],
        })
        .unwrap();
        tx.blocking_send(Packet {
            config: false,
            key: false,
            payload: vec![0, 0, 0, 1, 0x41, 0],
        })
        .unwrap();
        tx.blocking_send(frame((128, 64))).unwrap();
        drop(tx);
        decode(rx, reset, &output, profiles(false)[0]).unwrap();
        assert_eq!(requested.try_recv(), Ok(()));
        assert!(matches!(*phase.borrow(), Phase::Streaming));
        assert_eq!(
            output.frame.lock().unwrap().as_ref().unwrap().resolution(),
            [128, 64]
        );
        output.publish(Phase::Ended("Отключено".to_owned()));
        output.publish(Phase::Streaming);
        assert!(matches!(*phase.borrow(), Phase::Ended(_)));
    }
}
