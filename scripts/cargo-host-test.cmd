@echo off
rem Run host cargo tests with MSVC + Windows SDK environment.
rem Usage: cargo-host-test.cmd [cargo test args...]
rem CARGO_INCREMENTAL=0 is required: a corrupted incremental dir makes
rem rustc crash with STATUS_STACK_BUFFER_OVERRUN (0xc0000409), even after
rem deleting the dir.
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=x64 -host_arch=x64 >nul
if errorlevel 1 exit /b 1
set "LIB=C:\Program Files (x86)\Windows Kits\10\Debuggers\lib\x64;%LIB%"
set "CARGO_INCREMENTAL=0"
cd /d "%~dp0.."
cargo test %*
