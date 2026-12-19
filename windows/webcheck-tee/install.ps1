<#
.SYNOPSIS
  Put the PRRO WebCheck tee between 1C and WebCheck.

.DESCRIPTION
  1C reaches WebCheck in one of four ways, and the tee takes over each:

    WebCheck.ClassFiscal         plain COM object            Новый COMОбъект("WebCheck.ClassFiscal")
    AddIn.vk_WebCheck            equipment-driver add-in     "подключаемое оборудование"
    WebCheckServer.ClassFiscal   the server variant's COM object
    AddIn.vk_WebCheckServer      the server variant's add-in

  For each of the four that is registered on this PC the script makes the ProgID point at the
  tee's class, and tells the tee which class the ProgID pointed at before, so the tee can pass
  every call on to the real WebCheck. One that is not registered is skipped.

  Per registry view (32-bit / 64-bit) it changes:
    1. HKLM\SOFTWARE\PrroWebCheckTee\RealClsid / RealAddInClsid /
       RealServerClsid / RealServerAddInClsid                     (new)     = WebCheck's CLSIDs
    2. the COM registration of PrroWebCheckTee.dll                (new)     via regasm /codebase
    3. HKLM\SOFTWARE\Classes\<ProgID>\CLSID                       (changed) = the tee's CLSID

  uninstall.ps1 reverses all three. A backup of each ProgID key is exported before step 3.
  Nothing is changed until everything has been looked at; the ProgIDs are switched last.

  It may be run again over an install (say, after PrroWebCheckTee.dll was replaced by a newer
  one): a ProgID that already points at the tee is left so, without a new backup, and its
  recorded real CLSID is kept as it is; the DLL is registered again (so its newer classes
  exist); the ProgIDs not yet switched are switched.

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

# Windows PowerShell 2.0 - the newest there is for Windows Vista - runs on .NET 2.0, so nothing
# newer is used here: no $PSScriptRoot, [string]::IsNullOrWhiteSpace or RegistryKey.Dispose().
# .NET 2.0 cannot pick a registry view (RegistryKey.OpenBaseKey is .NET 4): there the script works
# on the one view a 32-bit Windows has, and refuses a 64-bit Windows.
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

# The four entry points: ProgID 1C asks for, the tee class that answers instead, and the
# registry value the tee reads the real class from (RealWebCheck.cs).
$Entries = @(
    @{ ProgId = 'WebCheck.ClassFiscal';       TeeClsid = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'; Value = 'RealClsid' },
    @{ ProgId = 'AddIn.vk_WebCheck';          TeeClsid = '{C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14}'; Value = 'RealAddInClsid' },
    @{ ProgId = 'WebCheckServer.ClassFiscal'; TeeClsid = '{BC537C5E-6C47-4F49-9F0D-CDC1F78B3BC1}'; Value = 'RealServerClsid' },
    @{ ProgId = 'AddIn.vk_WebCheckServer';    TeeClsid = '{3B462E66-CAAE-4886-9587-579FA15C31AF}'; Value = 'RealServerAddInClsid' }
)
$TeeClsids  = @($Entries | ForEach-Object { $_.TeeClsid })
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
# Which build: "PrroWebCheckTee (net40)" is the one for an old .NET (README, "Old Windows").
Write-Host "Tee DLL: $TeeDll [$([Diagnostics.FileVersionInfo]::GetVersionInfo($TeeDll).FileDescription)]"

# Per-user registrations shadow HKLM in HKCR; the tee would then be bypassed silently.
foreach ($entry in $Entries) {
    foreach ($hive in 'HKCU:\Software\Classes', 'HKCU:\Software\Classes\WOW6432Node') {
        if (Test-Path -LiteralPath (Join-Path $hive $entry.ProgId)) {
            throw "$($entry.ProgId) is registered per-user under $hive. Remove that registration first; this script only handles the machine-wide one."
        }
    }
}

# View: the name of a [Microsoft.Win32.RegistryView] (the type itself is .NET 4).
$views = @(
    @{ Name = '64-bit'; View = 'Registry64'; RegFlag = '/reg:64';
       Regasm = (Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\regasm.exe') },
    @{ Name = '32-bit'; View = 'Registry32'; RegFlag = '/reg:32';
       Regasm = (Join-Path $env:WINDIR 'Microsoft.NET\Framework\v4.0.30319\regasm.exe') }
)
# On .NET 2.0 only a 32-bit Windows gets this far (above).
if ($Clr2 -or -not [Environment]::Is64BitOperatingSystem) {
    $views = @($views | Where-Object { $_.Name -eq '32-bit' })
}

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'

function Open-Hklm($view) {
    # .NET 2.0: the process's own view - on a 32-bit Windows, the only one.
    if ($Clr2) { return [Microsoft.Win32.Registry]::LocalMachine }
    [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $view)
}

# --- Phase 1: look, change nothing. -------------------------------------------------------
# On 64-bit Windows a ProgID key under HKLM\SOFTWARE\Classes is usually ONE key seen from
# both views, while HKLM\SOFTWARE\PrroWebCheckTee is a separate key per view. So each real
# CLSID is worked out once, up front, before the first write changes what the views show.
$plan = @()
foreach ($entry in $Entries) {
    $progIdKey = "SOFTWARE\Classes\$($entry.ProgId)\CLSID"
    $real = $null
    $registeredIn = @()
    # Names of the views in which the ProgID already points at the tee (an earlier install):
    # left exactly as they are below - no backup, the recorded real CLSID not rewritten.
    $switchedIn = @()
    foreach ($v in $views) {
        $hklm = Open-Hklm $v.View
        try {
            $key = $hklm.OpenSubKey($progIdKey)
            if ($null -ne $key) {
                try { $current = [string]$key.GetValue('') } finally { $key.Close() }
                if (Test-Blank $current) {
                    throw "[$($v.Name)] $($entry.ProgId) has no CLSID value - WebCheck's registration looks broken; nothing changed."
                }
                $registeredIn += $v
                if ($current -ine $entry.TeeClsid) {
                    if ($null -ne $real -and $real -ine $current) {
                        throw "$($entry.ProgId) points at different classes in the 32-bit and 64-bit views ($real / $current). This script does not handle that; nothing changed."
                    }
                    $real = $current
                } else {
                    $switchedIn += $v.Name
                }
            }
            if ($null -eq $real) {
                # Already installed in this view: the real CLSID is the one recorded earlier.
                $settings = $hklm.OpenSubKey($SettingKey)
                if ($null -ne $settings) {
                    try {
                        $recorded = [string]$settings.GetValue($entry.Value)
                        if (-not (Test-Blank $recorded)) { $real = $recorded }
                    } finally { $settings.Close() }
                }
            }
        } finally {
            $hklm.Close()
        }
    }

    if ($registeredIn.Count -eq 0) {
        Write-Host "$($entry.ProgId): not registered on this PC - skipped."
        continue
    }
    if (Test-Blank $real) {
        throw "$($entry.ProgId) already points at the tee, but the real WebCheck CLSID is not recorded anywhere. Restore the ProgID from a backup-*.reg file in $DataRoot or re-register WebCheck; nothing changed."
    }
    if (@($TeeClsids | Where-Object { $_ -ieq $real }).Count -gt 0) {
        throw "$($entry.ProgId): the real CLSID found is one of the tee's own ($real). Run uninstall.ps1; nothing changed."
    }
    if ($switchedIn.Count -eq $registeredIn.Count) {
        Write-Host "$($entry.ProgId): already points at the tee; recorded real WebCheck class $real"
    } else {
        Write-Host "$($entry.ProgId): real WebCheck class $real"
    }
    $plan += @{ Entry = $entry; Real = $real; Views = $registeredIn; Switched = $switchedIn; ProgIdKey = $progIdKey }
}

if ($plan.Count -eq 0) {
    throw 'None of WebCheck.ClassFiscal, AddIn.vk_WebCheck, WebCheckServer.ClassFiscal, AddIn.vk_WebCheckServer is registered machine-wide on this PC. Is WebCheck installed? Nothing changed.'
}
$usedViews = @()
foreach ($v in $views) {
    foreach ($item in $plan) {
        if (@($item.Views | Where-Object { $_.Name -eq $v.Name }).Count -gt 0) {
            $usedViews += $v
            break
        }
    }
}
foreach ($v in $usedViews) {
    if (-not (Test-Path -LiteralPath $v.Regasm)) {
        throw "[$($v.Name)] regasm not found at $($v.Regasm) (.NET Framework 4.x missing?). Nothing changed."
    }
}

if ($DryRun) {
    foreach ($v in $usedViews) {
        Write-Host "[$($v.Name)] would run $($v.Regasm) on $TeeDll"
    }
    foreach ($item in $plan) {
        foreach ($v in $item.Views) {
            if ($item.Switched -contains $v.Name) {
                Write-Host "[$($v.Name)] $($item.Entry.ProgId): already points at the tee $($item.Entry.TeeClsid) - would leave it and its recorded $($item.Entry.Value) as they are"
            } else {
                Write-Host "[$($v.Name)] $($item.Entry.ProgId): would record $($item.Entry.Value) = $($item.Real) and point the ProgID at the tee $($item.Entry.TeeClsid)"
            }
        }
    }
    Write-Host 'Dry run: nothing was changed.'
    return
}

New-Item -ItemType Directory -Force -Path $DataRoot | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $DataRoot 'spool') | Out-Null

# --- Phase 2: back up, record, register - and only then switch the ProgIDs. ---------------
foreach ($item in $plan) {
    foreach ($v in $item.Views) {
        if ($item.Switched -contains $v.Name) {
            # An earlier install's: its recorded real CLSID is the only record of WebCheck's own
            # class there is - never rewritten.
            Write-Host "[$($v.Name)] $($item.Entry.ProgId): already points at the tee; left as it is, its recorded real class kept."
            continue
        }
        $backup = Join-Path $DataRoot "backup-$($item.Entry.ProgId)-$($v.Name)-$stamp.reg"
        & reg.exe export "HKLM\SOFTWARE\Classes\$($item.Entry.ProgId)" $backup $v.RegFlag /y | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "[$($v.Name)] could not export a backup of $($item.Entry.ProgId). No ProgID was changed." }

        $hklm = Open-Hklm $v.View
        try {
            $settings = $hklm.CreateSubKey($SettingKey)
            try {
                $settings.SetValue($item.Entry.Value, $item.Real, [Microsoft.Win32.RegistryValueKind]::String)
            } finally { $settings.Close() }
        } finally {
            $hklm.Close()
        }
        Write-Host "[$($v.Name)] $($item.Entry.ProgId): real class recorded; backup: $backup"
    }
}

foreach ($v in $usedViews) {
    & $v.Regasm $TeeDll /codebase /nologo
    if ($LASTEXITCODE -ne 0) { throw "[$($v.Name)] regasm failed. No ProgID was changed." }
    Write-Host "[$($v.Name)] tee registered."
}

# Last, and only after everything above succeeded in every view: hand the ProgIDs to the tee.
foreach ($item in $plan) {
    foreach ($v in $item.Views) {
        if ($item.Switched -contains $v.Name) {
            continue
        }
        $hklm = Open-Hklm $v.View
        try {
            $key = $hklm.OpenSubKey($item.ProgIdKey, $true)
            try {
                $key.SetValue('', $item.Entry.TeeClsid, [Microsoft.Win32.RegistryValueKind]::String)
            } finally { $key.Close() }
            Write-Host "[$($v.Name)] $($item.Entry.ProgId) now points at the tee."
        } finally {
            $hklm.Close()
        }
    }
}

Write-Host ''
Write-Host "Done. Calls are recorded to $(Join-Path $DataRoot 'spool')."
Write-Host 'Start 1C and make one call; a calls-YYYYMMDD.jsonl file should appear there.'
Write-Host 'To undo: uninstall.ps1 (as Administrator, 1C closed).'
