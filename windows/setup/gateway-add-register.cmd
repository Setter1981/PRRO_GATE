@echo off
rem Adds one more TEST register to the rehearsal gateway (its own port and cashier) and records it
rem in the mappings. The gateway must be stopped.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action GatewayAddRegister
pause
