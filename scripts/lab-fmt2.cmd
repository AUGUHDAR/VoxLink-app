@echo off
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=x64 -host_arch=x64 >nul
set "CARGO_INCREMENTAL=0"
cd /d "%~dp0.."
cargo fmt
