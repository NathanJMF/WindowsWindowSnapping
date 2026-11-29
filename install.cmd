@echo off
setlocal
if "%~1"=="" (
    if exist "%~dp0Install.vbs" (
        start "" "%SystemRoot%\System32\wscript.exe" //B //Nologo "%~dp0Install.vbs"
        exit /b 0
    )
)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\install.ps1" %*
exit /b %ERRORLEVEL%
