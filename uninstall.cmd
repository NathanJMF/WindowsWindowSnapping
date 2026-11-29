@echo off
setlocal
set "PAUSE_FLAG="
if "%~1"=="" set "PAUSE_FLAG=-PauseOnExit"
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\uninstall.ps1" %PAUSE_FLAG% %*
exit /b %ERRORLEVEL%
