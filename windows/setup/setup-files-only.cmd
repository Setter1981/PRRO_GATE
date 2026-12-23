@echo off
rem Puts the kit into its folder and leaves WebCheck's entry points as they are: for a PC without
rem WebCheck, or one going straight to webcheck-answer-on.cmd.
rem Asks for Administrator rights itself. The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0setup.ps1\"','-FilesOnly'"
