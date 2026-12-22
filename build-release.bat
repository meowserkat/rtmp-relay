@echo off
rem Builds rtmp-relay and puts a ready-to-copy portable folder in dist\rtmp-relay
rem plus dist\rtmp-relay-portable.zip. Copy either to another Windows 10/11 PC and run rtmp-relay.exe.
setlocal
cd /d "%~dp0"

echo Building release...
cargo build --release --locked
if errorlevel 1 (
  echo.
  echo BUILD FAILED
  pause
  exit /b 1
)

set "DIST=dist\rtmp-relay"
if not exist "%DIST%" mkdir "%DIST%"
copy /y "target\release\rtmp-relay.exe" "%DIST%\" >nul
copy /y "config.example.toml" "%DIST%\" >nul
copy /y "README.md" "%DIST%\" >nul
copy /y "ADVANCED.md" "%DIST%\" >nul
copy /y "CHANGELOG.md" "%DIST%\" >nul
copy /y "windows\install-service.bat" "%DIST%\" >nul
copy /y "windows\uninstall-service.bat" "%DIST%\" >nul

rem Zip only the program files, never a config.toml / tls / log that may exist in dist from testing.
set "STAGE=%TEMP%\rtmp-relay-pack\rtmp-relay"
if exist "%TEMP%\rtmp-relay-pack" rmdir /s /q "%TEMP%\rtmp-relay-pack"
mkdir "%STAGE%"
copy /y "%DIST%\rtmp-relay.exe" "%STAGE%\" >nul
copy /y "%DIST%\config.example.toml" "%STAGE%\" >nul
copy /y "%DIST%\README.md" "%STAGE%\" >nul
copy /y "%DIST%\ADVANCED.md" "%STAGE%\" >nul
copy /y "%DIST%\CHANGELOG.md" "%STAGE%\" >nul
copy /y "%DIST%\install-service.bat" "%STAGE%\" >nul
copy /y "%DIST%\uninstall-service.bat" "%STAGE%\" >nul
powershell -NoProfile -Command "Compress-Archive -Force -Path '%STAGE%' -DestinationPath 'dist\rtmp-relay-portable.zip'"
rmdir /s /q "%TEMP%\rtmp-relay-pack"

echo.
echo Done.
echo   Folder: %CD%\%DIST%
echo   Zip:    %CD%\dist\rtmp-relay-portable.zip
echo Copy either one to the other PC and run rtmp-relay.exe. Nothing else needs to be installed.
pause
