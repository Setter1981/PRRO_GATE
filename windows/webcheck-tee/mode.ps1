<#
.SYNOPSIS
  Who answers 1C's equipment add-in (AddIn.vk_WebCheck): WebCheck, or the gateway.

.DESCRIPTION
    mode.ps1 -Mode answer                 the gateway answers; WebCheck is not created
    mode.ps1 -Mode tee                    WebCheck answers, every call is recorded (the default)

  The tee must be installed (install.ps1). Only the add-in's class has the two modes; the other
  three entry points always go to WebCheck.

  It writes two values, in each registry view the tee is installed in:
    HKLM\SOFTWARE\PrroWebCheckTee\AddInMode  = tee | answer
    HKLM\SOFTWARE\PrroWebCheckTee\AnswerUrl  = the answering service (`answer` only)
  Both are the PC's: every Windows user and session of it. A 1C that is running keeps the mode it
  started its add-in object with - close 1C first.

  SWITCH WITH THE SHIFT CLOSED: WebCheck and the gateway are two different registers, and neither
  knows of a shift opened in the other.

  -Mode tee is refused on a PC installed with install.ps1 -WithoutWebCheck: nothing is behind our
  class there. uninstall.ps1 undoes that one.

  Run as Administrator. status.ps1 shows the mode.

.PARAMETER Mode
  tee or answer.

.PARAMETER Url
  -Mode answer: where `prro-webcheck-mirror answer` listens, http on this PC only.
  Default: http://127.0.0.1:18090

.PARAMETER DryRun
  Look only: report what would be written and change nothing. Needs no Administrator rights.
#>
[CmdletBinding()]
param(
    [string]$Mode = '',
    [string]$Url = '',
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Windows PowerShell 2.0 (Windows Vista) runs on .NET 2.0 - see install.ps1: the same rules here.
$Clr2 = [Environment]::Version.Major -lt 4
if ($Clr2 -and (([IntPtr]::Size -eq 8) -or (Test-Path Env:\PROCESSOR_ARCHITEW6432))) {
    throw 'PowerShell on .NET 2.0 (PowerShell 2.0) on 64-bit Windows is not handled: it cannot reach both registry views. Nothing changed.'
}
function Test-Blank([string]$s) { $s.Trim().Length -eq 0 }

$SettingKey = 'SOFTWARE\PrroWebCheckTee'
$ModeValue  = 'AddInMode'
$UrlValue   = 'AnswerUrl'
$DefaultUrl = 'http://127.0.0.1:18090'

$Mode = $Mode.Trim().ToLowerInvariant()
if (@('tee', 'answer') -notcontains $Mode) {
    throw 'Give -Mode tee or -Mode answer. Nothing changed.'
}
if ($Mode -eq 'answer') {
    if (Test-Blank $Url) { $Url = $DefaultUrl }
    $Url = $Url.Trim()
    $parsed = $null
    if (-not [Uri]::TryCreate($Url, [UriKind]::Absolute, [ref]$parsed) -or $parsed.Scheme -ne 'http' -or -not $parsed.IsLoopback) {
        throw "-Url ${Url}: must be http on this PC, like $DefaultUrl. Nothing changed."
    }
} elseif (-not (Test-Blank $Url)) {
    throw '-Url goes with -Mode answer only. Nothing changed.'
}

#region Machine
# All of this script that reads or changes the PC itself; tests/scripts-tests.ps1 puts a stand-in in
# the place of this block and drives the rest as it is.
function Test-Administrator {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}
function Open-Hklm($view) {
    # .NET 2.0: the process's own view - on a 32-bit Windows, the only one.
    if ($Clr2) { return [Microsoft.Win32.Registry]::LocalMachine }
    [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $view)
}
# View: the name of a [Microsoft.Win32.RegistryView] (the type itself is .NET 4).
$views = @(
    @{ Name = '64-bit'; View = 'Registry64' },
    @{ Name = '32-bit'; View = 'Registry32' }
)
# On .NET 2.0 only a 32-bit Windows gets this far (above).
if ($Clr2 -or -not [Environment]::Is64BitOperatingSystem) {
    $views = @($views | Where-Object { $_.Name -eq '32-bit' })
}
#endregion

if (-not $DryRun -and -not (Test-Administrator)) {
    throw 'Run this script as Administrator.'
}

# The views the tee is installed in: those that hold its settings.
$installed = @()
$nothingBehind = $false
foreach ($v in $views) {
    $hklm = Open-Hklm $v.View
    try {
        $settings = $hklm.OpenSubKey($SettingKey)
        if ($null -ne $settings) {
            $installed += $v
            if ([string]$settings.GetValue('AddInNothingBehind') -eq '1') { $nothingBehind = $true }
            $settings.Close()
        }
    } finally {
        $hklm.Close()
    }
}
if ($installed.Count -eq 0) {
    throw "The tee is not installed on this PC (no HKLM\$SettingKey). Run install.ps1 first; nothing changed."
}
if ($Mode -eq 'tee' -and $nothingBehind) {
    throw 'There is no WebCheck behind our class on this PC (install.ps1 -WithoutWebCheck): nothing could answer 1C in the tee mode. To take our class away: uninstall.ps1. Nothing changed.'
}

foreach ($v in $installed) {
    if ($DryRun) {
        Write-Host "[$($v.Name)] would set $ModeValue = $Mode$(if ($Mode -eq 'answer') { ", $UrlValue = $Url" })"
        continue
    }
    $hklm = Open-Hklm $v.View
    try {
        $settings = $hklm.OpenSubKey($SettingKey, $true)
        try {
            # The address first: `answer` never stands beside the address of another time.
            if ($Mode -eq 'answer') {
                $settings.SetValue($UrlValue, $Url, [Microsoft.Win32.RegistryValueKind]::String)
            }
            $settings.SetValue($ModeValue, $Mode, [Microsoft.Win32.RegistryValueKind]::String)
        } finally { $settings.Close() }
    } finally {
        $hklm.Close()
    }
    Write-Host "[$($v.Name)] $ModeValue = $Mode$(if ($Mode -eq 'answer') { ", $UrlValue = $Url" })"
}

if ($DryRun) {
    Write-Host 'Dry run: nothing was changed.'
} elseif ($Mode -eq 'answer') {
    Write-Host 'Done. The gateway answers the add-in from the next start of 1C; `prro-webcheck-mirror answer` must be running.'
} else {
    Write-Host 'Done. WebCheck answers the add-in from the next start of 1C.'
}
