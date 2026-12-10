use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use time::{Date, Duration, OffsetDateTime, macros::format_description};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::Targets;

pub fn init(directory: &Path) -> Result<WorkerGuard> {
    let log = DailyLog::open(directory).context("Не удалось открыть logs/app.log")?;
    configure(log)
}

pub fn init_stdio(directory: &Path) -> Result<WorkerGuard> {
    let log = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix("mcp-stdio")
        .filename_suffix("log")
        .max_log_files(7)
        .build(directory)
        .context("Не удалось открыть журнал MCP")?;
    configure(log)
}

fn configure(writer: impl Write + Send + 'static) -> Result<WorkerGuard> {
    let (writer, guard) = tracing_appender::non_blocking(writer);
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_target(false)
        .finish()
        .with(Targets::new().with_target("remote_nexus", tracing::Level::INFO))
        .try_init()
        .map_err(|error| anyhow::anyhow!("Не удалось включить журнал: {error}"))?;
    Ok(guard)
}

use tracing_subscriber::prelude::*;

struct DailyLog {
    path: PathBuf,
    file: File,
    day: Date,
}

impl DailyLog {
    fn open(directory: &Path) -> io::Result<Self> {
        let path = directory.join("app.log");
        let current_day = today();
        let file = append(&path)?;
        let day = OffsetDateTime::from(file.metadata()?.modified()?).date();
        let mut log = Self { path, file, day };
        log.rollover(current_day)?;
        prune(directory, current_day)?;
        Ok(log)
    }

    fn rollover(&mut self, day: Date) -> io::Result<()> {
        if self.day == day {
            return Ok(());
        }
        self.file.flush()?;
        if self.file.metadata()?.len() != 0 {
            let archive = self.path.with_file_name(format!("app.{}.log", self.day));
            if archive.exists() {
                io::copy(&mut File::open(&self.path)?, &mut append(&archive)?)?;
                self.file = File::create(&self.path)?;
            } else {
                fs::rename(&self.path, archive)?;
            }
            self.file = append(&self.path)?;
        }
        self.day = day;
        if let Some(directory) = self.path.parent() {
            prune(directory, day)?;
        }
        Ok(())
    }
}

impl Write for DailyLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.rollover(today())?;
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn today() -> Date {
    OffsetDateTime::now_utc().date()
}

fn prune(directory: &Path, day: Date) -> io::Result<()> {
    let cutoff = day.saturating_sub(Duration::days(6));
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(date) = name
            .to_str()
            .and_then(|name| name.strip_prefix("app.")?.strip_suffix(".log"))
        else {
            continue;
        };
        if entry.file_type()?.is_file()
            && Date::parse(date, format_description!("[year]-[month]-[day]"))
                .is_ok_and(|date| date < cutoff)
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}
