@echo off
rem The gateway answers 1C instead of WebCheck. Close 1C first; WebCheck's own files and settings
rem are not touched. Back again: webcheck-answer-off.cmd.
rem Asks for Administrator rights itself. The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','WebCheckAnswerOn'"
