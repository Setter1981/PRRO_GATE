@echo off
rem Stops the rehearsal gateway's Windows service and takes it off the list. Asks for
rem Administrator rights itself. Databases, settings and logs stay.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','GatewayServiceOff'"
