@echo off
rem The Maria-304 tap as a Windows service between 1C and the register. The script asks for
rem Administrator rights itself and goes on in a window of its own that stays open.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0maria-tap.ps1" -Action On
