@echo off
rem Counts of the comparison journal. Numbers only.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action Journal
pause
