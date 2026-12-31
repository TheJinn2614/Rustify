@echo off
rem Tests, builds and scans, then saves the results to tmp\report.txt.
rem Usage: check.cmd [music folder]      (default D:\Music)
setlocal
chcp 65001 >nul
cd /d "%~dp0"
set "MUSIC=%~1"
if not defined MUSIC set "MUSIC=D:\Music"
set "PATH=%USERPROFILE%\.cargo\bin;%PATH%"
set "REPORT=tmp\report.txt"
set "APP=target\release\rustify-cli.exe"
if not exist tmp mkdir tmp
echo rustify check> "%REPORT%"

where cargo >nul 2>nul
if not errorlevel 1 goto build
echo Rust is not installed. Installing it with winget...
winget install --id Rustlang.Rustup -e
where cargo >nul 2>nul
if not errorlevel 1 goto build
echo Rust was not found after installing.>> "%REPORT%"
goto failed

:build
cargo --version >> "%REPORT%" 2>&1
echo Building and testing. The first time takes a few minutes.
cargo test
if errorlevel 1 (
    cargo test >> "%REPORT%" 2>&1
    goto failed
)
echo Tests passed>> "%REPORT%"
cargo build --release
if errorlevel 1 (
    cargo build --release >> "%REPORT%" 2>&1
    goto failed
)

echo Scanning %MUSIC%...
echo.>> "%REPORT%"
"%APP%" scan "%MUSIC%" >> "%REPORT%" 2>&1
if errorlevel 1 goto failed
echo.>> "%REPORT%"
"%APP%" stats >> "%REPORT%" 2>&1
if errorlevel 1 goto failed
echo.>> "%REPORT%"
"%APP%" list --limit 30 >> "%REPORT%" 2>&1
if errorlevel 1 goto failed
echo.
type "%REPORT%"
echo.
echo All good. Results saved to %REPORT%
pause
exit /b 0

:failed
echo FAILED>> "%REPORT%"
echo.
type "%REPORT%"
echo.
echo Something failed. Details are in %REPORT%
pause
exit /b 1
