use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};

use super::ssh_client::{Client, Event, Events, Status, collect, latency};
use crate::config::hosts::HostOs;

const LINUX: &str = r#"
LC_ALL=C; export LC_ALL
awk '/^cpu / { t=0; for(i=2;i<=9;i++) t+=$i; printf "cpu %.0f %.0f\n", t, $5+$6; exit }' /proc/stat
awk '/^MemTotal:/ { t=$2 } /^MemAvailable:/ { a=$2 } END { printf "mem %.0f %.0f\n", t-a, t }' /proc/meminfo
df -Pk / | awk 'NR==2 { print "disk", $3, $2 }'
awk -F: 'NR>2 { if ($1 ~ /^[[:space:]]*lo[[:space:]]*$/) next; split($2,a," "); r+=a[1]; t+=a[9] } END { printf "net %.0f %.0f\n",r,t }' /proc/net/dev
"#;

const WINDOWS: &str = r#"
$ErrorActionPreference='Stop'
$os=Get-CimInstance Win32_OperatingSystem
$cpu=(Get-CimInstance Win32_Processor | Measure-Object LoadPercentage -Average).Average
$disk=Get-CimInstance Win32_LogicalDisk | Where-Object DeviceID -eq $os.SystemDrive
$net=Get-NetAdapterStatistics
Write-Output ('load '+[int]$cpu)
Write-Output ('mem '+($os.TotalVisibleMemorySize-$os.FreePhysicalMemory)+' '+$os.TotalVisibleMemorySize)
Write-Output ('disk '+($disk.Size-$disk.FreeSpace)+' '+$disk.Size)
Write-Output ('net '+[uint64]($net | Measure-Object ReceivedBytes -Sum).Sum+' '+[uint64]($net | Measure-Object SentBytes -Sum).Sum)
"#;

#[derive(Clone, Copy, Default, serde::Serialize)]
pub struct Sample {
    pub cpu: Option<f32>,
    pub memory: f32,
    pub disk: f32,
    pub rx: Option<f64>,
    pub tx: Option<f64>,
}

#[derive(Default)]
struct Counters {
    load: Option<f32>,
    cpu: Option<(u64, u64)>,
    memory: Option<(u64, u64)>,
    disk: Option<(u64, u64)>,
    net: Option<(u64, u64)>,
}

pub(super) async fn run(client: &Client, events: &Events, os: HostOs) {
    let command = command(os);
    let mut interval = tokio::time::interval(Duration::from_secs(3));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut previous = None;
    loop {
        interval.tick().await;
        if let Some(ms) = latency(client).await {
            events.send(Event::Status(Status::Online(ms)));
        }
        let result = async { parse(&collect(client, &command).await?) }.await;
        match result {
            Ok(current) => {
                let instant = Instant::now();
                let sample = current.sample(previous.as_ref(), instant);
                previous = Some((current, instant));
                events.send(Event::Monitor(sample.map_err(|error| error.to_string())));
            }
            Err(error) => events.send(Event::Monitor(Err(error.to_string()))),
        }
    }
}

pub(crate) async fn measure(client: &Client, os: HostOs) -> Result<Sample> {
    let command = command(os);
    let previous = parse(&collect(client, &command).await?)?;
    let instant = Instant::now();
    tokio::time::sleep(Duration::from_secs(1)).await;
    parse(&collect(client, &command).await?)?.sample(Some(&(previous, instant)), Instant::now())
}

fn command(os: HostOs) -> std::borrow::Cow<'static, str> {
    match os {
        HostOs::Linux => std::borrow::Cow::Borrowed(LINUX),
        HostOs::Windows => {
            let bytes: Vec<_> = WINDOWS.encode_utf16().flat_map(u16::to_le_bytes).collect();
            std::borrow::Cow::Owned(format!(
                "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {}",
                STANDARD.encode(bytes)
            ))
        }
    }
}

fn parse(raw: &[u8]) -> Result<Counters> {
    let mut result = Counters::default();
    for line in std::str::from_utf8(raw)
        .context("Не удалось прочитать ответ мониторинга")?
        .lines()
    {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else { continue };
        let Some(value) = fields.next().and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        let pair = fields
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .map(|other| (value, other));
        match name {
            "load" => result.load = Some(value.min(100) as f32),
            "cpu" => result.cpu = pair,
            "mem" => result.memory = pair,
            "disk" => result.disk = pair,
            "net" => result.net = pair,
            _ => {}
        }
    }
    ensure!(
        result.memory.is_some() && result.disk.is_some(),
        "Сервер вернул неполные данные мониторинга"
    );
    Ok(result)
}

impl Counters {
    fn sample(&self, previous: Option<&(Self, Instant)>, now: Instant) -> Result<Sample> {
        let ratio = |value: Option<(u64, u64)>| {
            value
                .filter(|(_, total)| *total > 0)
                .map(|(used, total)| (100.0 * used as f32 / total as f32).clamp(0.0, 100.0))
        };
        let mut sample = Sample {
            cpu: self.load,
            memory: ratio(self.memory).context("Не удалось определить объём памяти")?,
            disk: ratio(self.disk).context("Не удалось определить объём диска")?,
            ..Default::default()
        };
        if let Some((old, instant)) = previous {
            if let (Some((total, idle)), Some((old_total, old_idle))) = (self.cpu, old.cpu)
                && let Some(total) = total.checked_sub(old_total)
                && let Some(idle) = idle.checked_sub(old_idle)
            {
                sample.cpu = ratio(Some((total.saturating_sub(idle), total)));
            }
            if let (Some((rx, tx)), Some((old_rx, old_tx))) = (self.net, old.net) {
                let seconds = now.duration_since(*instant).as_secs_f64().max(0.001);
                sample.rx = rx.checked_sub(old_rx).map(|bytes| bytes as f64 / seconds);
                sample.tx = tx.checked_sub(old_tx).map(|bytes| bytes as f64 / seconds);
            }
        }
        Ok(sample)
    }
}
