@echo off
rem Copies multicat to Program Files. Windows asks for permission once.
title Install multicat
if not exist "%~dp0multicat.exe" (
  echo Unzip the whole folder first, then open this again.
  pause
  exit /b 1
)
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0setup\install-multicat.ps1" -Source "%~dp0."
if errorlevel 1 (
  echo.
  echo multicat was not installed. Nothing else was changed.
  pause
  exit /b 1
)
start "" "%ProgramFiles%\multicat\multicat.exe"
