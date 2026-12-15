@echo off
rem Shift reconciliation: for each shift closed that day, WebCheck's Z report (from the
rem recording) beside the gateway's (read from its test register), line by line, and
rem EQUAL or DIFFERS. Numbers only - the output can be forwarded. Sends nothing anywhere.
rem
rem Usage:   reconcile.cmd [--date YYYY-MM-DD or --last] [register in 1C=test register]
rem Example: reconcile.cmd --date 2026-12-17 4001252340=4001601370
rem Without a date: the last day of the recording. Without a pair: every pair of mapping.cmd.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0rehearsal.ps1" -Action Reconcile -ReconcileArgs "%*"
pause
