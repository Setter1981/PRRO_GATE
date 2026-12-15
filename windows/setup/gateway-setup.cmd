@echo off
rem One-time setup of the rehearsal gateway: settings, databases, the TEST registers and their cashiers.
rem Reads WebCheck's settings.ini and the kit's gateway-answers.json; -DryRun shows the summary only.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action GatewaySetup %*
pause
