@echo off
rem Gives WebCheck's entry points back to WebCheck. Asks for Administrator rights itself.
rem The recorded calls (the spool) and the registry backups are left in place.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0uninstall.ps1\"'"
