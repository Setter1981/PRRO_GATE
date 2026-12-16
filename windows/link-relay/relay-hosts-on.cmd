@echo off
rem Rehearsal only: adds "127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal" to the hosts
rem file, so the gateway connects to link-relay on this computer. Start link-relay FIRST
rem (tls-bridge needs no order). The script asks for Administrator rights itself and goes on
rem in a window of its own.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0relay-hosts.ps1" -Action On
