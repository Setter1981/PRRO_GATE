@echo off
rem The rehearsal gateway as a Windows service. Asks for Administrator rights itself.
rem The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','GatewayServiceOn'"
