@echo off
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=x64 -host_arch=x64 >nul
set "LIB=C:\Program Files (x86)\Windows Kits\10\Debuggers\lib\x64;%LIB%"
set "CARGO_INCREMENTAL=0"
cd /d "%~dp0.."
cargo fmt --check
cargo clippy -p voxlink-core -p voxlink-cli --all-targets -- -D warnings
