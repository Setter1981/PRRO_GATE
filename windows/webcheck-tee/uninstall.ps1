<#
.SYNOPSIS
  Remove the PRRO WebCheck tee: give WebCheck's ProgIDs back to WebCheck.

.DESCRIPTION
  Reverses install.ps1, per registry view:
    1. HKLM\SOFTWARE\Classes\WebCheck.ClassFiscal\CLSID and ...\AddIn.vk_WebCheck\CLSID
       = the CLSIDs recorded in RealClsid / RealAddInClsid
    2. regasm /unregister PrroWebCheckTee.dll
    3. HKLM\SOFTWARE\PrroWebCheckTee is removed
  The spool directory and the backups are left in place.

  Step 1 is done FIRST, for both ProgIDs in every view, and does not depend on the DLL being
  present: after it 1C talks to WebCheck directly again, whatever happens to the rest.

  Run as Administrator, with 1C CLOSED.

.PARAMETER TeeDll
  Path to PrroWebCheckTee.dll (needed only to unregister it). Default: next to this script.
#>
[CmdletBinding()]
param(
    [string]$TeeDll = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Not a parameter default: under `powershell -File`, Windows PowerShell 5.1 leaves
# $PSScriptRoot empty while the param block is being bound.
if ([string]::IsNullOrWhiteSpace($TeeDll)) {
    $TeeDll = Join-Path $PSScriptRoot 'PrroWebCheckTee.dll'
}

$Entries = @(
    @{ ProgId = 'WebCheck.ClassFiscal'; TeeClsid = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'; Value = 'RealClsid' },
    @{ ProgId = 'AddIn.vk_WebCheck';    TeeClsid = '{C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14}'; Value = 'RealAddInClsid' }
)
$SettingKey = 'SOFTWARE\PrroWebCheckTee'

$identity  = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this script as Administrator.'
}

$views = @(
    @{ Name = '64-bit'; View = [Microsoft.Win32.RegistryView]::Registry64;
       Regasm = (Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\regasm.exe') },
    @{ Name = '32-bit'; View = [Microsoft.Win32.RegistryView]::Registry32;
       Regasm = (Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319\regasm.exe') }
)
if (-not [Environment]::Is64BitOperatingSystem) {
    $views = @($views | Where-Object { $_.Name -eq '32-bit' })
}

function Open-Hklm($view) {
    [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $view)
}

# The real CLSIDs, from whichever view recorded them (a ProgID key is usually shared between
# the views; the tee's settings key is not). Read before anything is removed.
$real = @{}
foreach ($entry in $Entries) {
    foreach ($v in $views) {
        $hklm = Open-Hklm $v.View
        try {
            $settings = $hklm.OpenSubKey($SettingKey)
            if ($null -ne $settings) {
                try {
                    $recorded = [string]$settings.GetValue($entry.Value)
                    if (-not $real.ContainsKey($entry.ProgId) -and -not [string]::IsNullOrWhiteSpace($recorded)) {
                        $real[$entry.ProgId] = $recorded
                    }
                } finally { $settings.Dispose() }
            }
        } finally {
            $hklm.Dispose()
        }
    }
}

# 1. Give the ProgIDs back - first, and independently of everything below. A ProgID that
#    cannot be restored does not stop the other one from being restored.
$problems = @()
foreach ($entry in $Entries) {
    foreach ($v in $views) {
        $hklm = Open-Hklm $v.View
        try {
            $key = $hklm.OpenSubKey("SOFTWARE\Classes\$($entry.ProgId)\CLSID", $true)
            if ($null -eq $key) {
                Write-Host "[$($v.Name)] $($entry.ProgId) is not registered in this view."
                continue
            }
            try {
                $current = [string]$key.GetValue('')
                if ($current -ine $entry.TeeClsid) {
                    Write-Host "[$($v.Name)] $($entry.ProgId) does not point at the tee ($current) - left as is."
                } elseif (-not $real.ContainsKey($entry.ProgId)) {
                    $problems += "[$($v.Name)] $($entry.ProgId) points at the tee but its real CLSID ($($entry.Value)) is not recorded. Restore it from a backup-*.reg file in %ProgramData%\PrroWebCheckTee, or re-register WebCheck."
                } else {
                    $key.SetValue('', $real[$entry.ProgId], [Microsoft.Win32.RegistryValueKind]::String)
                    Write-Host "[$($v.Name)] $($entry.ProgId) points at WebCheck again ($($real[$entry.ProgId]))."
                }
            } finally {
                $key.Dispose()
            }
        } finally {
            $hklm.Dispose()
        }
    }
}
if ($problems.Count -gt 0) {
    # Keep the tee registered and its settings in place: something still points at it.
    throw ($problems -join "`n")
}

foreach ($v in $views) {
    # 2. Unregister the tee's own classes.
    if ((Test-Path -LiteralPath $TeeDll) -and (Test-Path -LiteralPath $v.Regasm)) {
        & $v.Regasm (Resolve-Path -LiteralPath $TeeDll).Path /unregister /nologo
        if ($LASTEXITCODE -ne 0) { Write-Warning "[$($v.Name)] regasm /unregister failed; the tee's classes stay registered but nothing points at them." }
    } else {
        Write-Warning "[$($v.Name)] tee DLL or regasm not found; the tee's classes stay registered but nothing points at them."
    }

    # 3. Remove the tee's settings.
    $hklm = Open-Hklm $v.View
    try {
        if ($null -ne $hklm.OpenSubKey($SettingKey)) {
            $hklm.DeleteSubKeyTree($SettingKey)
        }
    } finally {
        $hklm.Dispose()
    }
}

Write-Host ''
Write-Host 'Done. The spool and the backups under %ProgramData%\PrroWebCheckTee were left in place.'
