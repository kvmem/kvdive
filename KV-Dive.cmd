@echo off
setlocal
title KV-Dive
cd /d "%~dp0"
set "BIN=%~dp0kv-dive.exe"
if not exist "%BIN%" set "BIN=%~dp0target\release\kv-dive.exe"
if not exist "%BIN%" (
  echo [KV-Dive] Release binary not found at "%BIN%". Building with cargo...
  cargo build --release
  if errorlevel 1 (
    pause
    exit /b 1
  )
)
if /I "%~1"=="--version" (
  "%BIN%" --version
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="-V" (
  "%BIN%" -V
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--help" (
  "%BIN%" --help
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="-h" (
  "%BIN%" -h
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--check" (
  "%BIN%" --check
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--dump-config" (
  "%BIN%" --dump-config
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="init" (
  "%BIN%" %*
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="doctor" (
  "%BIN%" %*
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--list-inputs" (
  "%BIN%" --list-inputs
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--chat" (
  "%BIN%" %*
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--mcp" (
  "%BIN%" %*
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--run" (
  "%BIN%" %*
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--test-audio" (
  "%BIN%" %*
  exit /b %ERRORLEVEL%
)
if /I "%~1"=="--eval-server" (
  "%BIN%" %*
  exit /b %ERRORLEVEL%
)
tasklist /FI "IMAGENAME eq kv-dive.exe" /NH | find /I "kv-dive.exe" >nul
if not errorlevel 1 (
  echo Another KV-Dive instance is already running. Use the system tray icon to control or exit it.
  if not "%~1"=="" exit /b 1
  timeout /t 3 >nul
  exit /b 1
)
if /I "%~1"=="--console" goto console_run
if /I "%~1"=="--listen" goto console_run
if /I "%~1"=="--mic" goto console_run

REM Default double-click launch: run cleanly in background without keeping a black console window open.
set "LOGDIR=%LOCALAPPDATA%\KV-Dive"
if not exist "%LOGDIR%" mkdir "%LOGDIR%" >nul 2>&1
powershell -NoProfile -WindowStyle Hidden -Command "Start-Process -FilePath '%BIN%' -ArgumentList '--mic' -WorkingDirectory '%~dp0' -WindowStyle Hidden -RedirectStandardOutput '%LOGDIR%\kvdive.stdout.log' -RedirectStandardError '%LOGDIR%\kvdive.stderr.log'"
exit /b %ERRORLEVEL%

:console_run
echo KV-Dive (Native Rust) - Local voice desktop assistant
"%BIN%" --mic
if errorlevel 1 pause
