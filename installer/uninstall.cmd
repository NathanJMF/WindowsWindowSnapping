@echo off
setlocal
if "%~1"=="" (
    if exist "%~dp0..\Uninstall.vbs" (
        start "" "%SystemRoot%\System32\wscript.exe" //B //Nologo "%~dp0..\Uninstall.vbs"
        exit /b 0
    )
)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0uninstall.ps1" %*
exit /b %ERRORLEVEL%
