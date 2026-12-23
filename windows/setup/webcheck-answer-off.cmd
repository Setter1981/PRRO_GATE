@echo off
rem 1C is answered as before webcheck-answer-on.cmd: by WebCheck. Close 1C first.
rem Asks for Administrator rights itself. The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','WebCheckAnswerOff'"
