@echo off
rem The gateway with no registers yet, as a Windows service; registers are added on its settings page.
rem Asks for Administrator rights itself. The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','GatewayInstall'"
