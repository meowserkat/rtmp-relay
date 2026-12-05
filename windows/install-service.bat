@echo off
rem Installs rtmp-relay as a Windows service that starts automatically with Windows, then starts it.
rem Keep this file next to rtmp-relay.exe. The data folder (config.toml, tls, logs) is this folder.
net session >nul 2>&1
if errorlevel 1 (
  echo Asking for administrator rights...
  powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
  exit /b
)
cd /d "%~dp0"
"%~dp0rtmp-relay.exe" install
echo.
pause
