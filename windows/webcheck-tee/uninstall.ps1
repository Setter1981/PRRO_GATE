<#
.SYNOPSIS
  Remove the PRRO WebCheck tee: give WebCheck's ProgIDs back to WebCheck.

.DESCRIPTION
  Reverses install.ps1, per registry view:
    1. HKLM\SOFTWARE\Classes\<ProgID>\CLSID of each of the four ProgIDs that points at the tee
       (WebCheck.ClassFiscal, AddIn.vk_WebCheck, WebCheckServer.ClassFiscal,
       AddIn.vk_WebCheckServer) = the CLSID recorded in RealClsid / RealAddInClsid /
       RealServerClsid / RealServerAddInClsid
       (an AddIn.vk_WebCheck that install.ps1 -WithoutWebCheck made is removed: nothing stood there)
    2. regasm /unregister PrroWebCheckTee.dll
    3. HKLM\SOFTWARE\PrroWebCheckTee is removed
  The spool directory and the backups are left in place.

  Step 1 is done FIRST, for all four ProgIDs in every view, and does not depend on the DLL being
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

# Windows PowerShell 2.0 (Windows Vista) runs on .NET 2.0 - see install.ps1: the same rules here.
$Clr2 = [Environment]::Version.Major -lt 4
if ($Clr2 -and (([IntPtr]::Size -eq 8) -or (Test-Path Env:\PROCESSOR_ARCHITEW6432))) {
    throw 'PowerShell on .NET 2.0 (PowerShell 2.0) on 64-bit Windows is not handled: it cannot reach both registry views. Nothing changed.'
}
function Test-Blank([string]$s) { $s.Trim().Length -eq 0 }

# Not a parameter default: under `powershell -File`, Windows PowerShell 5.1 leaves
# $PSScriptRoot empty while the param block is being bound (and 2.0 has none in a script).
if (Test-Blank $TeeDll) {
    $TeeDll = Join-Path (Split-Path -Parent $MyInvocation.MyCommand.Path) 'PrroWebCheckTee.dll'
}

$Entries = @(
    @{ ProgId = 'WebCheck.ClassFiscal';       TeeClsid = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'; Value = 'RealClsid' },
    @{ ProgId = 'AddIn.vk_WebCheck';          TeeClsid = '{C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14}'; Value = 'RealAddInClsid' },
    @{ ProgId = 'WebCheckServer.ClassFiscal'; TeeClsid = '{BC537C5E-6C47-4F49-9F0D-CDC1F78B3BC1}'; Value = 'RealServerClsid' },
    @{ ProgId = 'AddIn.vk_WebCheckServer';    TeeClsid = '{3B462E66-CAAE-4886-9587-579FA15C31AF}'; Value = 'RealServerAddInClsid' }
)
$SettingKey = 'SOFTWARE\PrroWebCheckTee'
$AddIn      = 'AddIn.vk_WebCheck'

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
    @{ Name = '64-bit'; View = 'Registry64';
       Regasm = (Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\regasm.exe') },
    @{ Name = '32-bit'; View = 'Registry32';
       Regasm = (Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319\regasm.exe') }
)
# On .NET 2.0 only a 32-bit Windows gets this far (above).
if ($Clr2 -or -not [Environment]::Is64BitOperatingSystem) {
    $views = @($views | Where-Object { $_.Name -eq '32-bit' })
}
function Test-Regasm($v) { Test-Path -LiteralPath $v.Regasm }
function Unregister-Classes($v, [string]$dll) {
    & $v.Regasm $dll /unregister /nologo | Out-Host
    return ($LASTEXITCODE -eq 0)
}
#endregion

if (-not (Test-Administrator)) {
    throw 'Run this script as Administrator.'
}

# The real CLSIDs, from whichever view recorded them (a ProgID key is usually shared between
# the views; the tee's settings key is not). Read before anything is removed.
$real = @{}
$nothingBehind = $false
foreach ($entry in $Entries) {
    foreach ($v in $views) {
        $hklm = Open-Hklm $v.View
        try {
            $settings = $hklm.OpenSubKey($SettingKey)
            if ($null -ne $settings) {
                try {
                    $recorded = [string]$settings.GetValue($entry.Value)
                    if (-not $real.ContainsKey($entry.ProgId) -and -not (Test-Blank $recorded)) {
                        $real[$entry.ProgId] = $recorded
                    }
                    if ([string]$settings.GetValue('AddInNothingBehind') -eq '1') { $nothingBehind = $true }
                } finally { $settings.Close() }
            }
        } finally {
            $hklm.Close()
        }
    }
}

# 1. Give the ProgIDs back - first, and independently of everything below. A ProgID that
#    cannot be restored does not stop the others from being restored.
$problems = @()
foreach ($entry in $Entries) {
    foreach ($v in $views) {
        $ourOwn = $false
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
                } elseif (-not $real.ContainsKey($entry.ProgId) -and $nothingBehind -and $entry.ProgId -eq $AddIn) {
                    $ourOwn = $true
                } elseif (-not $real.ContainsKey($entry.ProgId)) {
                    $problems += "[$($v.Name)] $($entry.ProgId) points at the tee but its real CLSID ($($entry.Value)) is not recorded. Restore it from a backup-*.reg file in %ProgramData%\PrroWebCheckTee, or re-register WebCheck."
                } else {
                    $key.SetValue('', $real[$entry.ProgId], [Microsoft.Win32.RegistryValueKind]::String)
                    Write-Host "[$($v.Name)] $($entry.ProgId) points at WebCheck again ($($real[$entry.ProgId]))."
                }
            } finally {
                $key.Close()
            }
            if ($ourOwn) {
                $hklm.DeleteSubKeyTree("SOFTWARE\Classes\$($entry.ProgId)")
                Write-Host "[$($v.Name)] $($entry.ProgId) removed: there was no WebCheck behind it."
            }
        } finally {
            $hklm.Close()
        }
    }
}
if ($problems.Count -gt 0) {
    # Keep the tee registered and its settings in place: something still points at it.
    throw ($problems -join "`n")
}

foreach ($v in $views) {
    # 2. Unregister the tee's own classes.
    if ((Test-Path -LiteralPath $TeeDll) -and (Test-Regasm $v)) {
        if (-not (Unregister-Classes $v (Resolve-Path -LiteralPath $TeeDll).Path)) { Write-Warning "[$($v.Name)] regasm /unregister failed; the tee's classes stay registered but nothing points at them." }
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
        $hklm.Close()
    }
}

Write-Host ''
Write-Host 'Done. The spool and the backups under %ProgramData%\PrroWebCheckTee were left in place.'
