@echo off
rem Runs the mirror in this window: recorded 1C calls go to the gateway. Stop it with Ctrl+C.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action MirrorStart
pause
