@echo off
rem The print service no longer starts in users' sessions at logon; those running are not stopped.
rem Asks for Administrator rights itself. Settings and logs stay.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','PrintSessionOff'"
