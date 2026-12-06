@echo off
rem Shows where WebCheck's entry points point and what has been recorded. Changes nothing.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0status.ps1"
pause
