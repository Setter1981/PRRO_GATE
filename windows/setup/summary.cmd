@echo off
rem Counts what the recorded calls would become on the gateway side. Prints numbers only -
rem no receipt content - so the output can be shared. Sends nothing anywhere.
rem
rem Usage:  summary.cmd <register number in 1C>=<test register number> [more options]
rem Example: summary.cmd 4001601370=4001601370
if "%~1"=="" (
  echo Usage: summary.cmd ^<register number in the spool^>=^<register number on the gateway^>
  echo Example: summary.cmd 4001601370=4001601370
  pause
  exit /b 2
)
set "SPOOL=%ProgramData%\PrroWebCheckTee\spool"
if not exist "%SPOOL%\calls-*.jsonl" (
  echo No recorded calls yet in %SPOOL%
  pause
  exit /b 1
)
setlocal enabledelayedexpansion
set "FILES="
for %%F in ("%SPOOL%\calls-*.jsonl") do set FILES=!FILES! "%%F"
"%~dp0prro-webcheck-mirror.exe" translate --summary --fn-map %1 %2 %3 %4 %5 %6 !FILES!
endlocal
pause
