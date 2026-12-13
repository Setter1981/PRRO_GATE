@echo off
rem Rehearsal only: removes exactly the line "127.0.0.1 cabinet.tax.gov.ua # link-relay
rem rehearsal" from the hosts file, so the gateway goes straight to the tax service again. The
rem script asks for Administrator rights itself and goes on in a window of its own.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0relay-hosts.ps1" -Action Off
