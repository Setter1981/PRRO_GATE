@echo off
rem Stops the print service and takes it off the list of Windows services. Asks for
rem Administrator rights itself. Settings and log stay.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','PrintServiceOff'"
