@echo off
rem Is the Maria-304 tap installed and running, and what does it say.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0maria-tap.ps1" -Action Status
pause
