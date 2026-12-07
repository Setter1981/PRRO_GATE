@echo off
rem Gateway and mirror will start when this user signs in to Windows.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action AutostartOn
pause
