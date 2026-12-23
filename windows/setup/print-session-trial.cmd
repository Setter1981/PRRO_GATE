@echo off
rem A trial of the print service in this Windows session: start, ask its printers and the default
rem printer, a test page into a folder, stop. Nothing is installed; no Administrator rights.
rem print-session-trial.cmd -RealPrinter also prints a test page on the default printer.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0print-session-trial.ps1" %*
pause
