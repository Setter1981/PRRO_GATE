@echo off
rem Turns the autostart off.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action AutostartOff
pause
