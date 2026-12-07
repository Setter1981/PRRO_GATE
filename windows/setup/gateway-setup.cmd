@echo off
rem One-time setup of the rehearsal gateway: settings, databases, the TEST register and its cashier.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action GatewaySetup
pause
