@echo off
rem Is the Maria-304 tap installed and running, and what does it say. Its spool is readable by
rem administrators only: the script asks for the rights itself and goes on in a window of its
rem own that stays open.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0maria-tap.ps1" -Action Status
