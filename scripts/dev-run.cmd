@echo off
setlocal
cd /d "%~dp0.."

rem Kill the previous dev instance first: the single-instance mutex and the locked
rem exe would otherwise make "cargo build" fail and the new process exit early.
taskkill /F /T /IM smart-shift.exe >nul 2>&1

cargo build --manifest-path src-tauri\Cargo.toml
if errorlevel 1 exit /b 1

src-tauri\target\debug\smart-shift.exe --show
