@echo off
rem Stops and removes the rtmp-relay Windows service. Your config, certificate and logs are kept.
net session >nul 2>&1
if errorlevel 1 (
  echo Asking for administrator rights...
  powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
  exit /b
)
cd /d "%~dp0"
"%~dp0rtmp-relay.exe" uninstall
echo.
pause
