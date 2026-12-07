@echo off
rem What is set up and what is running. Changes nothing.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action Status
pause
