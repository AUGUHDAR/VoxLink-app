@echo off
rem Run from the workspace directory; do not cd through a CJK path in GBK cmd.
rem Usage: tauri-build.cmd [extra cargo-tauri args...]
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=x64 -host_arch=x64 >nul
if errorlevel 1 exit /b 1
set "LIB=C:\Program Files (x86)\Windows Kits\10\Debuggers\lib\x64;C:\Program Files (x86)\Windows Kits\10\Lib\10.0.19041.0\um\x64;C:\Program Files (x86)\Windows Kits\10\Lib\10.0.19041.0\ucrt\x64;%LIB%"
set "INCLUDE=C:\Program Files (x86)\Windows Kits\10\Include\10.0.19041.0\um;C:\Program Files (x86)\Windows Kits\10\Include\10.0.19041.0\ucrt;C:\Program Files (x86)\Windows Kits\10\Include\10.0.19041.0\shared;%INCLUDE%"
cd /d "%~dp0..\app\rust\desktop\src-tauri"
cargo tauri build --no-bundle %*
