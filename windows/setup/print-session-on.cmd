@echo off
rem A terminal server: the print service starts in every user's session at logon. Asks for
rem Administrator rights itself. The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','PrintSessionOn'"
