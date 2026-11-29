@echo off
setlocal
if "%~1"=="" (
    if exist "%~dp0Uninstall.vbs" (
        start "" "%SystemRoot%\System32\wscript.exe" //B //Nologo "%~dp0Uninstall.vbs"
        exit /b 0
    )
)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\uninstall.ps1" %*
exit /b %ERRORLEVEL%
