@echo off
rem Gives WebCheck's entry points back to WebCheck, then removes exactly the Defender exclusions the
rem kit recorded at install. Asks for Administrator rights itself.
rem The recorded calls (the spool) and the registry backups are left in place.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0setup.ps1\"','-Uninstall'"
