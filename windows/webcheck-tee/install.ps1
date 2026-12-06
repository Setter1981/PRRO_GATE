<#
.SYNOPSIS
  Put the PRRO WebCheck tee between 1C and WebCheck.

.DESCRIPTION
  1C creates the COM object "WebCheck.ClassFiscal". This script makes that ProgID point at the
  tee, and tells the tee which class the ProgID pointed at before, so the tee can pass every
  call on to the real WebCheck.

  It changes exactly three things, per registry view (32-bit / 64-bit) in which WebCheck is
  registered:
    1. HKLM\SOFTWARE\PrroWebCheckTee\RealClsid          (new)  = WebCheck's CLSID
    2. the COM registration of PrroWebCheckTee.dll       (new)  via regasm /codebase
    3. HKLM\SOFTWARE\Classes\WebCheck.ClassFiscal\CLSID  (changed) = the tee's CLSID

  uninstall.ps1 reverses all three. A backup of the ProgID key is exported before step 3.

  Run as Administrator, with 1C CLOSED. Not run automatically by anything.

.PARAMETER TeeDll
  Path to PrroWebCheckTee.dll. Default: next to this script.

.PARAMETER DryRun
  Look only: report what would be done and change nothing. Needs no Administrator rights.
#>
[CmdletBinding()]
param(
    [string]$TeeDll = '',
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Not a parameter default: under `powershell -File`, Windows PowerShell 5.1 leaves
# $PSScriptRoot empty while the param block is being bound.
if ([string]::IsNullOrWhiteSpace($TeeDll)) {
    $TeeDll = Join-Path $PSScriptRoot 'PrroWebCheckTee.dll'
}

$TeeClsid   = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'
$ProgId     = 'WebCheck.ClassFiscal'
$ProgIdKey  = "SOFTWARE\Classes\$ProgId\CLSID"
$SettingKey = 'SOFTWARE\PrroWebCheckTee'
$DataRoot   = Join-Path $env:ProgramData 'PrroWebCheckTee'

$identity  = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $DryRun -and -not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script as Administrator.'
}
if (-not (Test-Path -LiteralPath $TeeDll)) {
    throw "Tee DLL not found: $TeeDll"
}
$TeeDll = (Resolve-Path -LiteralPath $TeeDll).Path

# Per-user registrations shadow HKLM in HKCR; the tee would then be bypassed silently.
foreach ($hive in 'HKCU:\Software\Classes', 'HKCU:\Software\Classes\WOW6432Node') {
    if (Test-Path -LiteralPath (Join-Path $hive $ProgId)) {
        throw "$ProgId is registered per-user under $hive. Remove that registration first; this script only handles the machine-wide one."
    }
}

$views = @(
    @{ Name = '64-bit'; View = [Microsoft.Win32.RegistryView]::Registry64; RegFlag = '/reg:64';
       Regasm = (Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\regasm.exe') },
    @{ Name = '32-bit'; View = [Microsoft.Win32.RegistryView]::Registry32; RegFlag = '/reg:32';
       Regasm = (Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319\regasm.exe') }
)
if (-not [Environment]::Is64BitOperatingSystem) {
    $views = @($views | Where-Object { $_.Name -eq '32-bit' })
}

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'

function Open-Hklm($view) {
    [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $view)
}

# --- Phase 1: look, change nothing. -------------------------------------------------------
# On 64-bit Windows the ProgID key under HKLM\SOFTWARE\Classes is usually ONE key seen from
# both views, while HKLM\SOFTWARE\PrroWebCheckTee is a separate key per view. So the real
# CLSID is worked out once, up front, before the first write changes what the views show.
$real = $null
foreach ($v in $views) {
    $hklm = Open-Hklm $v.View
    try {
        $v.Registered = $false
        $key = $hklm.OpenSubKey($ProgIdKey)
        if ($null -ne $key) {
            try { $current = [string]$key.GetValue('') } finally { $key.Dispose() }
            if ([string]::IsNullOrWhiteSpace($current)) {
                throw "[$($v.Name)] $ProgId has no CLSID value - WebCheck's registration looks broken; nothing changed."
            }
            $v.Registered = $true
            if ($current -ine $TeeClsid) {
                if ($null -ne $real -and $real -ine $current) {
                    throw "$ProgId points at different classes in the 32-bit and 64-bit views ($real / $current). This script does not handle that; nothing changed."
                }
                $real = $current
            }
        }
        if ($null -eq $real) {
            # Already installed in this view: the real CLSID is the one recorded earlier.
            $settings = $hklm.OpenSubKey($SettingKey)
            if ($null -ne $settings) {
                try {
                    $recorded = [string]$settings.GetValue('RealClsid')
                    if (-not [string]::IsNullOrWhiteSpace($recorded)) { $real = $recorded }
                } finally { $settings.Dispose() }
            }
        }
    } finally {
        $hklm.Dispose()
    }
}

$targets = @($views | Where-Object { $_.Registered })
if ($targets.Count -eq 0) {
    throw "$ProgId is not registered machine-wide on this PC. Is WebCheck installed? Nothing changed."
}
if ([string]::IsNullOrWhiteSpace($real)) {
    throw "$ProgId already points at the tee, but the real WebCheck CLSID is not recorded anywhere. Restore the ProgID from a backup-*.reg file in $DataRoot or re-register WebCheck; nothing changed."
}
if ($real -ieq $TeeClsid) {
    throw 'The recorded real CLSID is the tee''s own. Run uninstall.ps1; nothing changed.'
}
foreach ($v in $targets) {
    if (-not (Test-Path -LiteralPath $v.Regasm)) {
        throw "[$($v.Name)] regasm not found at $($v.Regasm) (.NET Framework 4.x missing?). Nothing changed."
    }
}
Write-Host "Real WebCheck class: $real"

if ($DryRun) {
    foreach ($v in $targets) {
        Write-Host "[$($v.Name)] would record RealClsid, run $($v.Regasm) on $TeeDll, and point $ProgId at the tee $TeeClsid."
    }
    Write-Host 'Dry run: nothing was changed.'
    return
}

New-Item -ItemType Directory -Force -Path $DataRoot | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $DataRoot 'spool') | Out-Null

# --- Phase 2: record, register, and only then switch the ProgID. --------------------------
foreach ($v in $targets) {
    $backup = Join-Path $DataRoot "backup-$($v.Name)-$stamp.reg"
    & reg.exe export "HKLM\SOFTWARE\Classes\$ProgId" $backup $v.RegFlag /y | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "[$($v.Name)] could not export a backup of the ProgID key. The ProgID was NOT changed." }

    $hklm = Open-Hklm $v.View
    try {
        $settings = $hklm.CreateSubKey($SettingKey)
        try {
            $settings.SetValue('RealClsid', $real, [Microsoft.Win32.RegistryValueKind]::String)
        } finally { $settings.Dispose() }
    } finally {
        $hklm.Dispose()
    }

    & $v.Regasm $TeeDll /codebase /nologo
    if ($LASTEXITCODE -ne 0) { throw "[$($v.Name)] regasm failed. The ProgID was NOT changed." }
    Write-Host "[$($v.Name)] tee registered; backup of the ProgID key: $backup"
}

# Last, and only after everything above succeeded in every view: hand the ProgID to the tee.
foreach ($v in $targets) {
    $hklm = Open-Hklm $v.View
    try {
        $key = $hklm.OpenSubKey($ProgIdKey, $true)
        try {
            $key.SetValue('', $TeeClsid, [Microsoft.Win32.RegistryValueKind]::String)
        } finally { $key.Dispose() }
        Write-Host "[$($v.Name)] $ProgId now points at the tee."
    } finally {
        $hklm.Dispose()
    }
}

Write-Host ''
Write-Host "Done. Calls are recorded to $(Join-Path $DataRoot 'spool')."
Write-Host 'Start 1C and make one call; a calls-YYYYMMDD.jsonl file should appear there.'
Write-Host 'To undo: uninstall.ps1 (as Administrator, 1C closed).'
