@echo off
rem Stops the Maria-304 tap's Windows service and takes it off the list. Put 1C's old
rem connection string back FIRST. Asks for Administrator rights itself. The spool stays.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0maria-tap.ps1\"','-Action','Off'"
