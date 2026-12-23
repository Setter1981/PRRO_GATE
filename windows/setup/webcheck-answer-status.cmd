@echo off
rem Who answers 1C on this PC, the answering service, the registers. Changes nothing.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action WebCheckAnswerStatus
pause
