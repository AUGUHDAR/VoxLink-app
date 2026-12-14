@echo off
rem Rebuild lab CLI binaries with MSVC + Windows SDK environment.
rem Usage: build-lab-clients.cmd [build-lab-clients.py args...]
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=x64 -host_arch=x64 >nul
if errorlevel 1 exit /b 1
set "LIB=C:\Program Files (x86)\Windows Kits\10\Debuggers\lib\x64;%LIB%"
cd /d "%~dp0.."
python -I scripts\build-lab-clients.py %*
