@echo off
rem Removes the answering service. Its data and journal stay. Refused while the gateway answers 1C.
rem Asks for Administrator rights itself. The window stays open so the result can be read.
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','AnswerServiceOff'"
