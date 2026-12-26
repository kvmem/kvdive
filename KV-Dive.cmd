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
  echo Another KV-Dive instance is already running. Exit it before starting a new one.
  pause
  exit /b 1
)
echo KV-Dive (Native Rust) - Local voice desktop assistant
if /I "%~1"=="--listen" goto listen
if /I "%~1"=="--mic" goto listen
choice /M "Start local microphone voice control"
if errorlevel 2 exit /b 0
if not errorlevel 1 exit /b 1
:listen
"%BIN%" --mic
if errorlevel 1 pause
