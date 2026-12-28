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

REM Direct CLI subcommands and non-daemon modes forward all arguments verbatim.
if /I "%~1"=="--version" goto passthrough
if /I "%~1"=="-V" goto passthrough
if /I "%~1"=="--help" goto passthrough
if /I "%~1"=="-h" goto passthrough
if /I "%~1"=="--check" goto passthrough
if /I "%~1"=="--dump-config" goto passthrough
if /I "%~1"=="init" goto passthrough
if /I "%~1"=="doctor" goto passthrough
if /I "%~1"=="--list-inputs" goto passthrough
if /I "%~1"=="--chat" goto passthrough
if /I "%~1"=="--mcp" goto passthrough
if /I "%~1"=="--run" goto passthrough
if /I "%~1"=="--test-audio" goto passthrough
if /I "%~1"=="--eval-server" goto passthrough

REM Any unrecognized flag (neither empty nor daemon launch mode) is forwarded to kv-dive.exe
REM so clap reports a proper diagnostic and exit code instead of silently launching --mic.
if not "%~1"=="" (
  if /I not "%~1"=="--console" if /I not "%~1"=="--listen" if /I not "%~1"=="--mic" goto passthrough
)

tasklist /FI "IMAGENAME eq kv-dive.exe" /NH | find /I "kv-dive.exe" >nul
if not errorlevel 1 goto already_running

if /I "%~1"=="--console" goto console_run
if /I "%~1"=="--listen" goto console_run
if /I "%~1"=="--mic" goto mic_passthrough

REM Default double-click launch: run cleanly in background without keeping a black console window open.
REM Pass paths via environment variables so spaces, CJK characters, parentheses, and apostrophes (')
REM in the installation path never break PowerShell quoting.
set "LOGDIR=%LOCALAPPDATA%\KV-Dive"
if not exist "%LOGDIR%" mkdir "%LOGDIR%" >nul 2>&1
set "KVDIVE_BIN=%BIN%"
set "KVDIVE_WORKDIR=%~dp0"
set "KVDIVE_LOGDIR=%LOGDIR%"
powershell -NoProfile -WindowStyle Hidden -Command "Start-Process -FilePath $env:KVDIVE_BIN -ArgumentList '--mic' -WorkingDirectory $env:KVDIVE_WORKDIR -WindowStyle Hidden -RedirectStandardOutput (Join-Path $env:KVDIVE_LOGDIR 'kvdive.stdout.log') -RedirectStandardError (Join-Path $env:KVDIVE_LOGDIR 'kvdive.stderr.log')"
exit /b %ERRORLEVEL%

:passthrough
"%BIN%" %*
exit /b %ERRORLEVEL%

:already_running
echo Another KV-Dive instance is already running. Use the system tray icon to control or exit it.
if "%~1"=="" timeout /t 3 >nul 2>&1
exit /b 1

:console_run
echo KV-Dive (Native Rust) - Local voice desktop assistant
shift
set "EXTRA_ARGS="
:collect_args
if "%~1"=="" goto run_console_bin
set "EXTRA_ARGS=%EXTRA_ARGS% %1"
shift
goto collect_args
:run_console_bin
"%BIN%" --mic%EXTRA_ARGS%
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" pause
exit /b %RC%

:mic_passthrough
echo KV-Dive (Native Rust) - Local voice desktop assistant
"%BIN%" %*
set "RC=%ERRORLEVEL%"
if not "%RC%"=="0" pause
exit /b %RC%
