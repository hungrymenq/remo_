use std::path::Path;

use anyhow::Result;

pub async fn status(executable: &Path) -> Result<bool> {
    platform::manage(executable, None).await
}

pub async fn set(executable: &Path, enabled: bool) -> Result<bool> {
    platform::manage(executable, Some(enabled)).await
}

#[cfg(target_os = "windows")]
mod platform {
    use std::{path::Path, time::Duration};

    use anyhow::{Context, Result, bail};
    use tokio::{process::Command, time::timeout};

    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$taskName = 'remote-nexus-' + $identity.User.Value
$taskPath = '\'
$executable = $env:REMOTE_NEXUS_AUTOSTART_EXE
$task = Get-ScheduledTask -TaskPath $taskPath | Where-Object TaskName -eq $taskName
switch ($env:REMOTE_NEXUS_AUTOSTART_MODE) {
    'enable' {
        $action = New-ScheduledTaskAction -Execute $executable -Argument '--autostart'
        $trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity.Name
        $principal = New-ScheduledTaskPrincipal -UserId $identity.Name -LogonType Interactive -RunLevel Limited
        $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
        Register-ScheduledTask -TaskName $taskName -TaskPath $taskPath -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Description 'Запуск remote-nexus при входе в Windows' -Force | Out-Null
        [Console]::WriteLine('1')
    }
    'disable' {
        if ($task -and ($task.Actions.Execute -eq $executable)) {
            Unregister-ScheduledTask -TaskName $taskName -TaskPath $taskPath -Confirm:$false
        }
        [Console]::WriteLine('0')
    }
    default {
        if ($task -and ($task.State -ne 'Disabled') -and ($task.Actions.Execute -eq $executable)) {
            [Console]::WriteLine('1')
        } else {
            [Console]::WriteLine('0')
        }
    }
}
"#;

    pub async fn manage(executable: &Path, enabled: Option<bool>) -> Result<bool> {
        let system_root = std::env::var_os("SystemRoot").context("Папка Windows недоступна")?;
        let powershell =
            Path::new(&system_root).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let mode = match enabled {
            Some(true) => "enable",
            Some(false) => "disable",
            None => "status",
        };
        let mut command = Command::new(powershell);
        command
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                SCRIPT,
            ])
            .env("REMOTE_NEXUS_AUTOSTART_EXE", executable)
            .env("REMOTE_NEXUS_AUTOSTART_MODE", mode)
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .kill_on_drop(true);
        let output = timeout(Duration::from_secs(15), command.output())
            .await
            .context("Планировщик Windows не ответил за 15 секунд")?
            .context("Не удалось открыть планировщик Windows")?;
        if !output.status.success() {
            bail!(
                "Планировщик Windows вернул ошибку (код {:?})",
                output.status.code()
            );
        }
        match String::from_utf8_lossy(&output.stdout).trim() {
            "1" => Ok(true),
            "0" => Ok(false),
            _ => bail!("Планировщик Windows вернул неизвестное состояние"),
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::{
        fs, io,
        path::{Path, PathBuf},
    };

    use anyhow::{Context, Result, bail};

    use super::super::write_atomic;

    pub async fn manage(executable: &Path, enabled: Option<bool>) -> Result<bool> {
        let executable = executable.to_owned();
        tokio::task::spawn_blocking(move || manage_entry(&executable, enabled))
            .await
            .context("Операция с автозапуском прервана")?
    }

    fn manage_entry(executable: &Path, enabled: Option<bool>) -> Result<bool> {
        let location = entry_path()?;
        let command = exec_line(executable)?;
        if enabled == Some(true) {
            let directory = location.parent().context("Нет каталога автозапуска")?;
            fs::create_dir_all(directory).context("Не удалось создать каталог автозапуска")?;
            let entry =
                format!("[Desktop Entry]\nType=Application\nName=remote-nexus\n{command}\n");
            write_atomic(&location, entry.as_bytes(), true)
                .context("Не удалось сохранить запись автозапуска")?;
            return Ok(true);
        }
        let contents = match fs::read_to_string(&location) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("Не удалось прочитать запись автозапуска"),
        };
        if !contents.lines().any(|line| line == command) {
            return Ok(false);
        }
        if enabled == Some(false) {
            fs::remove_file(location).context("Не удалось удалить запись автозапуска")?;
            return Ok(false);
        }
        Ok(!contents
            .lines()
            .any(|line| line == "Hidden=true" || line == "X-GNOME-Autostart-enabled=false"))
    }

    fn entry_path() -> Result<PathBuf> {
        let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let config = match config.filter(|path| path.is_absolute()) {
            Some(config) => config,
            None => std::env::home_dir()
                .context("Домашний каталог недоступен")?
                .join(".config"),
        };
        Ok(config.join("autostart/remote-nexus.desktop"))
    }

    fn exec_line(executable: &Path) -> Result<String> {
        let executable = executable
            .to_str()
            .context("Путь приложения имеет неподдерживаемую кодировку")?;
        if executable.chars().any(char::is_control) {
            bail!("Путь приложения содержит управляющие символы");
        }
        let mut escaped = String::new();
        for character in executable.chars() {
            match character {
                '\\' => escaped.push_str("\\\\\\\\"),
                '"' | '$' | '`' => {
                    escaped.push_str("\\\\");
                    escaped.push(character);
                }
                '%' => escaped.push_str("%%"),
                _ => escaped.push(character),
            }
        }
        Ok(format!("Exec=\"{escaped}\" --autostart"))
    }
}
