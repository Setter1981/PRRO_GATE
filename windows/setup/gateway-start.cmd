@echo off
rem Runs the rehearsal gateway in this window. Stop it with Ctrl+C.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action GatewayStart
pause
