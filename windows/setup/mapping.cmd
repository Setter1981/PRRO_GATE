@echo off
rem Opens the window where the rehearsal's mappings are set: which WebCheck register is repeated
rem on which TEST register of the gateway, cashiers, payment forms.
start "" powershell -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "%~dp0mapping.ps1"
