@echo off
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=x64 -host_arch=x64 >nul
cd /d "%~dp0.."
python -I scripts\build-lab-clients.py --rust-only
echo BUILD_EXIT=%ERRORLEVEL%
