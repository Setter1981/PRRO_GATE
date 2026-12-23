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

  -Mode answer installs for the gateway to ANSWER the add-in instead of WebCheck (mode.ps1): of
  the four only AddIn.vk_WebCheck is taken over, and the mode and the address are written before
  its ProgID is switched, so 1C never meets the class in the wrong mode. Where no ProgID was the
  tee's before, HKLM\SOFTWARE\PrroWebCheckTee\InstalledFor = answer says so: going back means
  uninstall.ps1 there, and `mode.ps1 -Mode tee` where the tee was in use already. A later
  install.ps1 without -Mode is a tee of its own and takes that mark away.

  -Mode answer -WithoutWebCheck is for a PC that has no WebCheck: AddIn.vk_WebCheck is created with
  our class and nothing behind it (AddInNothingBehind = 1). Refused where any of the four ProgIDs
  belongs to a WebCheck, and refused for the tee: there is nothing to pass a call on to.

  WebCheck's own files and settings are not touched in any of the forms.

  Run as Administrator, with 1C CLOSED. Not run automatically by anything.

.PARAMETER TeeDll
  Path to PrroWebCheckTee.dll. Default: next to this script.

.PARAMETER Mode
  Left out or tee: the tee, as described above; a mode set by mode.ps1 before is left as it is.
  answer: the gateway answers the add-in.

.PARAMETER Url
  -Mode answer: where `prro-webcheck-mirror answer` listens, http on this PC only.
  Default: http://127.0.0.1:18090

.PARAMETER WithoutWebCheck
  With -Mode answer only: register our class under WebCheck's name with nothing behind it.

.PARAMETER DryRun
  Look only: report what would be done and change nothing. Needs no Administrator rights.
#>
[CmdletBinding()]
param(
    [string]$TeeDll = '',
    [string]$Mode = '',
    [string]$Url = '',
    [switch]$WithoutWebCheck,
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
$AddIn      = 'AddIn.vk_WebCheck'
$DefaultUrl = 'http://127.0.0.1:18090'

$Mode = $Mode.Trim().ToLowerInvariant()
if (@('', 'tee', 'answer') -notcontains $Mode) {
    throw '-Mode is tee or answer. Nothing changed.'
}
$answering = $Mode -eq 'answer'
if ($WithoutWebCheck -and -not $answering) {
    throw '-WithoutWebCheck goes with -Mode answer only: without WebCheck there is nothing to pass a call on to and nothing to record. Nothing changed.'
}
if ($answering) {
    if (Test-Blank $Url) { $Url = $DefaultUrl }
    $Url = $Url.Trim()
    $parsed = $null
    if (-not [Uri]::TryCreate($Url, [UriKind]::Absolute, [ref]$parsed) -or $parsed.Scheme -ne 'http' -or -not $parsed.IsLoopback) {
        throw "-Url ${Url}: must be http on this PC, like $DefaultUrl. Nothing changed."
    }
} elseif (-not (Test-Blank $Url)) {
    throw '-Url goes with -Mode answer only. Nothing changed.'
}
# The entry points this run looks at: for `answer` only the add-in is taken over, but a PC said to
# be without WebCheck must not have any of the four.
$looked = @($Entries | Where-Object { -not $answering -or $WithoutWebCheck -or $_.ProgId -eq $AddIn })

#region Machine
# All of this script that reads or changes the PC itself; tests/scripts-tests.ps1 puts a stand-in in
# the place of this block and drives the rest as it is.
function Test-Administrator {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}
# Per-user registrations shadow HKLM in HKCR; the tee would then be bypassed silently.
function Find-PerUserRegistration([string]$progId) {
    foreach ($hive in 'HKCU:\Software\Classes', 'HKCU:\Software\Classes\WOW6432Node') {
        if (Test-Path -LiteralPath (Join-Path $hive $progId)) { return $hive }
    }
    return ''
}
function Open-Hklm($view) {
    # .NET 2.0: the process's own view - on a 32-bit Windows, the only one.
    if ($Clr2) { return [Microsoft.Win32.Registry]::LocalMachine }
    [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $view)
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
function Test-Regasm($v) { Test-Path -LiteralPath $v.Regasm }
function Register-Classes($v, [string]$dll) {
    & $v.Regasm $dll /codebase /nologo | Out-Host
    return ($LASTEXITCODE -eq 0)
}
function Export-ProgId($v, [string]$progId, [string]$file) {
    & reg.exe export "HKLM\SOFTWARE\Classes\$progId" $file $v.RegFlag /y | Out-Null
    return ($LASTEXITCODE -eq 0)
}
#endregion

if (-not $DryRun -and -not (Test-Administrator)) {
    throw 'Run this script as Administrator.'
}
if (-not (Test-Path -LiteralPath $TeeDll)) {
    throw "Tee DLL not found: $TeeDll"
}
$TeeDll = (Resolve-Path -LiteralPath $TeeDll).Path
# Which build: "PrroWebCheckTee (net40)" is the one for an old .NET (README, "Old Windows").
Write-Host "Tee DLL: $TeeDll [$([Diagnostics.FileVersionInfo]::GetVersionInfo($TeeDll).FileDescription)]"

foreach ($entry in $looked) {
    $hive = Find-PerUserRegistration $entry.ProgId
    if (-not (Test-Blank $hive)) {
        throw "$($entry.ProgId) is registered per-user under $hive. Remove that registration first; this script only handles the machine-wide one."
    }
}

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'

# A value of the tee's settings, from the first view that has it; '' = none.
function Read-Setting([string]$name) {
    foreach ($v in $views) {
        $hklm = Open-Hklm $v.View
        try {
            $settings = $hklm.OpenSubKey($SettingKey)
            if ($null -ne $settings) {
                try { $value = [string]$settings.GetValue($name) } finally { $settings.Close() }
                if (-not (Test-Blank $value)) { return $value }
            }
        } finally {
            $hklm.Close()
        }
    }
    return ''
}

# Does any of the four ProgIDs point at our class already?
function Test-TeeInUse {
    foreach ($entry in $Entries) {
        foreach ($v in $views) {
            $hklm = Open-Hklm $v.View
            try {
                $key = $hklm.OpenSubKey("SOFTWARE\Classes\$($entry.ProgId)\CLSID")
                if ($null -ne $key) {
                    try { $current = [string]$key.GetValue('') } finally { $key.Close() }
                    if ($current -ieq $entry.TeeClsid) { return $true }
                }
            } finally {
                $hklm.Close()
            }
        }
    }
    return $false
}
# Ours is here for `answer` alone: nobody used the tee before (see .DESCRIPTION).
$onlyForAnswer = $answering -and (((Read-Setting 'InstalledFor') -eq 'answer') -or -not (Test-TeeInUse))
$nothingBehind = (Read-Setting 'AddInNothingBehind') -eq '1'

# --- Phase 1: look, change nothing. -------------------------------------------------------
# On 64-bit Windows a ProgID key under HKLM\SOFTWARE\Classes is usually ONE key seen from
# both views, while HKLM\SOFTWARE\PrroWebCheckTee is a separate key per view. So each real
# CLSID is worked out once, up front, before the first write changes what the views show.
$plan = @()
foreach ($entry in $looked) {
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

    if ($WithoutWebCheck) {
        if ($null -ne $real) {
            throw "$($entry.ProgId) belongs to a WebCheck on this PC ($real): -WithoutWebCheck is for a PC that has none. Run -Mode answer without it (after an uninstalled WebCheck: uninstall.ps1 first). Nothing changed."
        }
        if ($entry.ProgId -eq $AddIn) {
            Write-Host "$($entry.ProgId): our class, with nothing behind it"
            $plan += @{ Entry = $entry; Real = ''; Views = $views; Switched = $switchedIn; ProgIdKey = $progIdKey }
            continue
        }
    }
    if ($registeredIn.Count -eq 0) {
        Write-Host "$($entry.ProgId): not registered on this PC - skipped."
        continue
    }
    if ((Test-Blank $real) -and $nothingBehind -and $entry.ProgId -eq $AddIn) {
        throw "$($entry.ProgId) is our class with nothing behind it: this PC was installed as one without WebCheck. For a newer DLL run -Mode answer -WithoutWebCheck again; for the tee WebCheck has to be installed first. Nothing changed."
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

if ($plan.Count -eq 0 -and $answering) {
    throw "$AddIn is not registered machine-wide on this PC. Install WebCheck's add-in first; or, on a PC that has no WebCheck at all, add -WithoutWebCheck. Nothing changed."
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
    if (-not (Test-Regasm $v)) {
        throw "[$($v.Name)] regasm not found at $($v.Regasm) (.NET Framework 4.x missing?). Nothing changed."
    }
}

if ($DryRun) {
    foreach ($v in $usedViews) {
        Write-Host "[$($v.Name)] would run $($v.Regasm) on $TeeDll"
    }
    foreach ($item in $plan) {
        foreach ($v in $item.Views) {
            if (Test-Blank $item.Real) {
                Write-Host "[$($v.Name)] $($item.Entry.ProgId): would point the ProgID at our class $($item.Entry.TeeClsid), with nothing behind it"
            } elseif ($item.Switched -contains $v.Name) {
                Write-Host "[$($v.Name)] $($item.Entry.ProgId): already points at the tee $($item.Entry.TeeClsid) - would leave it and its recorded $($item.Entry.Value) as they are"
            } else {
                Write-Host "[$($v.Name)] $($item.Entry.ProgId): would record $($item.Entry.Value) = $($item.Real) and point the ProgID at the tee $($item.Entry.TeeClsid)"
            }
        }
    }
    if ($answering) {
        foreach ($v in $usedViews) {
            Write-Host "[$($v.Name)] would set AddInMode = answer, AnswerUrl = $Url"
        }
    }
    Write-Host 'Dry run: nothing was changed.'
    return
}

New-Item -ItemType Directory -Force -Path $DataRoot | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $DataRoot 'spool') | Out-Null

# --- Phase 2: back up, record, register - and only then switch the ProgIDs. ---------------
foreach ($item in $plan) {
    if (Test-Blank $item.Real) { continue }   # -WithoutWebCheck: nothing stood there to keep.
    foreach ($v in $item.Views) {
        if ($item.Switched -contains $v.Name) {
            # An earlier install's: its recorded real CLSID is the only record of WebCheck's own
            # class there is - never rewritten.
            Write-Host "[$($v.Name)] $($item.Entry.ProgId): already points at the tee; left as it is, its recorded real class kept."
            continue
        }
        $backup = Join-Path $DataRoot "backup-$($item.Entry.ProgId)-$($v.Name)-$stamp.reg"
        if (-not (Export-ProgId $v $item.Entry.ProgId $backup)) { throw "[$($v.Name)] could not export a backup of $($item.Entry.ProgId). No ProgID was changed." }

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
    if (-not (Register-Classes $v $TeeDll)) { throw "[$($v.Name)] regasm failed. No ProgID was changed." }
    Write-Host "[$($v.Name)] tee registered."
}

# The marks, and for `answer` the address and the mode - before the ProgID is switched.
foreach ($v in $usedViews) {
    $hklm = Open-Hklm $v.View
    try {
        $settings = $hklm.CreateSubKey($SettingKey)
        try {
            if ($WithoutWebCheck) {
                $settings.SetValue('AddInNothingBehind', '1', [Microsoft.Win32.RegistryValueKind]::String)
            } elseif ($nothingBehind) {
                # A WebCheck was installed since: the add-in has its real class again.
                $settings.DeleteValue('AddInNothingBehind', $false)
            }
            if ($onlyForAnswer) {
                $settings.SetValue('InstalledFor', 'answer', [Microsoft.Win32.RegistryValueKind]::String)
            } elseif (-not $answering) {
                $settings.DeleteValue('InstalledFor', $false)
            }
            if ($answering) {
                # The address first: `answer` never stands beside the address of another time.
                $settings.SetValue('AnswerUrl', $Url, [Microsoft.Win32.RegistryValueKind]::String)
                $settings.SetValue('AddInMode', 'answer', [Microsoft.Win32.RegistryValueKind]::String)
            }
        } finally { $settings.Close() }
    } finally {
        $hklm.Close()
    }
}

# Last, and only after everything above succeeded in every view: hand the ProgIDs to the tee.
foreach ($item in $plan) {
    foreach ($v in $item.Views) {
        if ($item.Switched -contains $v.Name) {
            continue
        }
        $hklm = Open-Hklm $v.View
        try {
            if (Test-Blank $item.Real) {
                $key = $hklm.CreateSubKey($item.ProgIdKey)
            } else {
                $key = $hklm.OpenSubKey($item.ProgIdKey, $true)
            }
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
if ($answering) {
    Write-Host "Done. The gateway answers $AddIn from the next start of 1C, through $Url;"
    Write-Host '`prro-webcheck-mirror answer` must be running. WebCheck''s own files and settings were not touched.'
    if ($onlyForAnswer) {
        Write-Host 'To undo: uninstall.ps1 (as Administrator, 1C closed).'
    } else {
        Write-Host 'To undo: mode.ps1 -Mode tee (as Administrator, 1C closed) - the tee was in use here before.'
    }
    return
}
Write-Host "Done. Calls are recorded to $(Join-Path $DataRoot 'spool')."
Write-Host 'Start 1C and make one call; a calls-YYYYMMDD.jsonl file should appear there.'
Write-Host 'To undo: uninstall.ps1 (as Administrator, 1C closed).'
