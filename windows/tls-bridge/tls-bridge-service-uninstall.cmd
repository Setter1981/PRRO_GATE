@echo off
rem Takes the TLS bridge's service (PrroTlsBridge) off: stops it (it takes the hosts line and its
rem CA back out as it stops), removes it, deletes the program copy. The keys and the journal
rem stay. Asks for Administrator rights itself and goes on in a window of its own.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0tls-bridge-service.ps1" -Action Uninstall %*
