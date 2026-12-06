@echo off
rem Installs the parallel-run kit (tee for 1C + mirror). Asks for Administrator rights itself.
rem The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0setup.ps1\"'"
