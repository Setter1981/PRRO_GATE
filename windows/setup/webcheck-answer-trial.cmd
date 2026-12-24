@echo off
rem A trial of the whole chain without 1C. IT ISSUES REAL DOCUMENTS of the register it is given:
rem     webcheck-answer-trial.cmd http://127.0.0.1:PORT REGISTER CASHIER
rem (the gateway's address, one register of it, the cashier's tax number). Asks for the word yes
rem first. No Administrator rights; nothing stays installed or switched.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0webcheck-answer-trial.ps1" %*
pause
