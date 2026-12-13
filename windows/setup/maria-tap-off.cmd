@echo off
rem Stops the Maria-304 tap's Windows service and removes it and its program. Put 1C's old
rem connection string back FIRST. The script asks for Administrator rights itself and goes on
rem in a window of its own that stays open. The spool stays.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0maria-tap.ps1" -Action Off
