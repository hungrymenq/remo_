@echo off
chcp 65001 >nul
if errorlevel 1 exit /b 1
setlocal
cd /d "%~dp0.."
if errorlevel 1 exit /b 1

:menu
echo.
echo [1] Обновить код и собрать
echo [2] Создать коммит и отправить
echo [3] Проверить обновления в Git
echo [4] Собрать
echo [5] Опубликовать новый релиз
echo [0] Выйти
choice /c 123450 /n /m "Выбор: "
if errorlevel 7 goto failed
if errorlevel 6 exit /b 0
if errorlevel 5 goto release
if errorlevel 4 goto build
if errorlevel 3 goto check
if errorlevel 2 goto push
if errorlevel 1 goto update
goto failed

:update
powershell -NoProfile -File "%~dp0update.ps1" -Build
if errorlevel 1 goto failed
goto menu

:push
set "REMOTE_NEXUS_COMMIT_MESSAGE="
set /p "REMOTE_NEXUS_COMMIT_MESSAGE=Сообщение коммита (Enter — автоматически): "
powershell -NoProfile -Command "& (Join-Path $PWD 'scripts/push.ps1') -Message $env:REMOTE_NEXUS_COMMIT_MESSAGE"
if errorlevel 1 goto failed
goto menu

:check
git fetch origin main
if errorlevel 1 goto failed
powershell -NoProfile -Command "$localHash = git rev-parse HEAD; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; $remoteHash = git rev-parse 'origin/main'; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; if ($localHash -eq $remoteHash) { Write-Host 'Версии совпадают.' } else { Write-Host 'Есть различия с origin/main.'; Write-Host ('HEAD ' + $localHash); Write-Host ('origin/main ' + $remoteHash) }"
if errorlevel 1 goto failed
goto menu

:build
powershell -NoProfile -File "%~dp0build.ps1"
if errorlevel 1 goto failed
goto menu

:release
powershell -NoProfile -File "%~dp0release.ps1"
if errorlevel 1 goto failed
goto menu

:failed
echo Операция завершилась с ошибкой.
goto menu
