@echo off
setlocal
title Tandem
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\tandem-launcher.ps1" %*
echo.
pause
