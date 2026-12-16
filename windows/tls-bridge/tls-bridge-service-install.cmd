@echo off
rem The TLS bridge as a Windows service (PrroTlsBridge): starts with Windows, keeps the hosts
rem line while it runs. Put tls-bridge.exe beside this file. The script asks for Administrator
rem rights itself and goes on in a window of its own. Arguments go to tls-bridge-service.ps1:
rem   tls-bridge-service-install.cmd -TrustFile "C:\path\to\the program's roots.pem"
rem   tls-bridge-service-install.cmd -DryRun
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0tls-bridge-service.ps1" -Action Install %*
