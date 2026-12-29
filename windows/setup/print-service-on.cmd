@echo off
rem The print service as a Windows service. Asks for Administrator rights itself.
rem The window stays open so the result can be read.
rem -PublicNetworks: the firewall rule covers networks Windows calls public, too (off by default;
rem the next run without it narrows the rule again).
set "PUBLIC_NETWORKS="
if /i "%~1"=="-PublicNetworks" set "PUBLIC_NETWORKS=,'-PublicNetworks'"
if not "%~1"=="" if not defined PUBLIC_NETWORKS (
  echo Unknown option: %1
  echo The only option is -PublicNetworks. Nothing was done.
  pause
  exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath powershell -Verb RunAs -ArgumentList '-NoProfile','-ExecutionPolicy','Bypass','-NoExit','-File','\"%~dp0rehearsal.ps1\"','-Action','PrintServiceOn'%PUBLIC_NETWORKS%"
