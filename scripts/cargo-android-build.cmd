@echo off
rem Run from the workspace directory; do not cd through a CJK path in GBK cmd.
call "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\Common7\Tools\VsDevCmd.bat" -arch=x64 -host_arch=x64 >nul
if errorlevel 1 exit /b 1
set "LIB=C:\Program Files (x86)\Windows Kits\10\Debuggers\lib\x64;C:\Program Files (x86)\Windows Kits\10\Lib\10.0.19041.0\um\x64;C:\Program Files (x86)\Windows Kits\10\Lib\10.0.19041.0\ucrt\x64;%LIB%"
set "INCLUDE=C:\Program Files (x86)\Windows Kits\10\Include\10.0.19041.0\um;C:\Program Files (x86)\Windows Kits\10\Include\10.0.19041.0\ucrt;C:\Program Files (x86)\Windows Kits\10\Include\10.0.19041.0\shared;%INCLUDE%"
set "ANDROID_NDK_HOME=D:\Env\android\sdk\ndk\26.3.11579264"
set "NB=%ANDROID_NDK_HOME%\toolchains\llvm\prebuilt\windows-x86_64\bin"
set "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=%NB%\aarch64-linux-android21-clang.cmd"
set "CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER=%NB%\armv7a-linux-androideabi21-clang.cmd"
set "CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER=%NB%\x86_64-linux-android21-clang.cmd"
set "CC_aarch64_linux_android=%NB%\aarch64-linux-android21-clang.cmd"
set "CXX_aarch64_linux_android=%NB%\aarch64-linux-android21-clang++.cmd"
set "AR_aarch64_linux_android=%NB%\llvm-ar.exe"
set "CC_armv7_linux_androideabi=%NB%\armv7a-linux-androideabi21-clang.cmd"
set "CXX_armv7_linux_androideabi=%NB%\armv7a-linux-androideabi21-clang++.cmd"
set "AR_armv7_linux_androideabi=%NB%\llvm-ar.exe"
set "CC_x86_64_linux_android=%NB%\x86_64-linux-android21-clang.cmd"
set "CXX_x86_64_linux_android=%NB%\x86_64-linux-android21-clang++.cmd"
set "AR_x86_64_linux_android=%NB%\llvm-ar.exe"
if "%~1"=="" exit /b 2
cargo build -p voxlink-cli --release --target %1
