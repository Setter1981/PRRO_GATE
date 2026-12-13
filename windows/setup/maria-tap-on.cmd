@echo off
rem The Maria-304 tap as a Windows service between 1C and the register. Asks for Administrator
rem rights itself. The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0maria-tap.ps1\"','-Action','On'"
