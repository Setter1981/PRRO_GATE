@echo off
rem Shows where WebCheck's entry points point and what has been recorded, then the Windows checks
rem (Smart App Control, Defender, Mark of the Web) and the Defender exclusions the kit added. Changes nothing.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0setup.ps1" -Status
pause
