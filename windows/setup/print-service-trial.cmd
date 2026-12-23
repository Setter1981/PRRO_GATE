@echo off
rem A trial of the print service as a Windows service: install, start, a test page into a folder,
rem stop, uninstall. No printer is used and nothing stays installed. The script asks for
rem Administrator rights itself and goes on in a window of its own that stays open.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0print-service-trial.ps1"
