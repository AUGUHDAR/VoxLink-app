@echo off
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=x64 -host_arch=x64 >nul
set "LIB=C:\Program Files (x86)\Windows Kits\10\Debuggers\lib\x64;%LIB%"
cd /d "%~dp0..\build\source"
cargo build -p voxlink-cli --features lab-server-url --target-dir "%~dp0..\build\cargo"
echo CARGO_EXIT=%ERRORLEVEL%
