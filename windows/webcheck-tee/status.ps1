<#
.SYNOPSIS
  Show where WebCheck's ProgIDs point and what the tee has recorded. Read-only.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Windows PowerShell 2.0 (Windows Vista) runs on .NET 2.0 - see install.ps1: the same rules here.
# (The heartbeat summary below needs PowerShell 3.0: on 2.0 each file shows as unreadable.)
$Clr2 = [Environment]::Version.Major -lt 4
if ($Clr2 -and (([IntPtr]::Size -eq 8) -or (Test-Path Env:\PROCESSOR_ARCHITEW6432))) {
    throw 'PowerShell on .NET 2.0 (PowerShell 2.0) on 64-bit Windows is not handled: it cannot reach both registry views.'
}
function Test-Blank([string]$s) { $s.Trim().Length -eq 0 }

$Entries = @(
    @{ ProgId = 'WebCheck.ClassFiscal';       TeeClsid = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'; Value = 'RealClsid' },
    @{ ProgId = 'AddIn.vk_WebCheck';          TeeClsid = '{C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14}'; Value = 'RealAddInClsid' },
    @{ ProgId = 'WebCheckServer.ClassFiscal'; TeeClsid = '{BC537C5E-6C47-4F49-9F0D-CDC1F78B3BC1}'; Value = 'RealServerClsid' },
    @{ ProgId = 'AddIn.vk_WebCheckServer';    TeeClsid = '{3B462E66-CAAE-4886-9587-579FA15C31AF}'; Value = 'RealServerAddInClsid' }
)
$SettingKey = 'SOFTWARE\PrroWebCheckTee'
$Spool      = Join-Path (Join-Path $env:ProgramData 'PrroWebCheckTee') 'spool'

#region Machine
# All of this script that reads or changes the PC itself; tests/scripts-tests.ps1 puts a stand-in in
# the place of this block and drives the rest as it is.
# View: the name of a [Microsoft.Win32.RegistryView] (the type itself is .NET 4).
$views = @(
    @{ Name = '64-bit'; View = 'Registry64' },
    @{ Name = '32-bit'; View = 'Registry32' }
)
# On .NET 2.0 only a 32-bit Windows gets this far (above).
if ($Clr2 -or -not [Environment]::Is64BitOperatingSystem) {
    $views = @($views | Where-Object { $_.Name -eq '32-bit' })
}
function Open-Hklm($view) {
    # .NET 2.0: the process's own view - on a 32-bit Windows, the only one.
    if ($Clr2) { return [Microsoft.Win32.Registry]::LocalMachine }
    [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $view)
}
#endregion

$ours = @()

foreach ($entry in $Entries) {
    foreach ($v in $views) {
        $hklm = Open-Hklm $v.View
        try {
            $key = $hklm.OpenSubKey("SOFTWARE\Classes\$($entry.ProgId)\CLSID")
            if ($null -eq $key) {
                Write-Host "[$($v.Name)] $($entry.ProgId) : not registered"
                continue
            }
            try { $current = [string]$key.GetValue('') } finally { $key.Close() }

            $real = '(none)'
            $nothingBehind = $false
            $settings = $hklm.OpenSubKey($SettingKey)
            if ($null -ne $settings) {
                try {
                    $value = [string]$settings.GetValue($entry.Value)
                    if (-not (Test-Blank $value)) { $real = $value }
                    elseif ([string]$settings.GetValue('AddInNothingBehind') -eq '1') { $nothingBehind = $true }
                } finally { $settings.Close() }
            }

            if ($current -ieq $entry.TeeClsid) { $ours += $entry.ProgId }
            if (($current -ieq $entry.TeeClsid) -and $nothingBehind) {
                Write-Host "[$($v.Name)] $($entry.ProgId) -> our class; no WebCheck behind it (install.ps1 -WithoutWebCheck)"
            } elseif ($current -ieq $entry.TeeClsid) {
                Write-Host "[$($v.Name)] $($entry.ProgId) -> the TEE; real WebCheck CLSID: $real"
            } else {
                Write-Host "[$($v.Name)] $($entry.ProgId) -> $current (WebCheck directly); recorded real CLSID: $real"
            }
        } finally {
            $hklm.Close()
        }
    }
}

# Who answers the add-in's calls (mode.ps1). Read as the class reads it (RealWebCheck.cs,
# TeeSettings): the first view that has the value.
$setting = @{ 'AddInMode' = ''; 'AnswerUrl' = '' }
foreach ($name in @($setting.Keys)) {
    foreach ($v in $views) {
        $hklm = Open-Hklm $v.View
        try {
            $settings = $hklm.OpenSubKey($SettingKey)
            if ($null -ne $settings) {
                try {
                    if (Test-Blank $setting[$name]) { $setting[$name] = [string]$settings.GetValue($name) }
                } finally { $settings.Close() }
            }
        } finally {
            $hklm.Close()
        }
    }
}
$mode = $setting['AddInMode'].Trim()
$url  = $setting['AnswerUrl'].Trim()
if (Test-Blank $url) { $url = 'http://127.0.0.1:18090' }
Write-Host ''
if ($ours -notcontains 'AddIn.vk_WebCheck') {
    Write-Host "AddIn.vk_WebCheck mode: none - the add-in is not ours (WebCheck answers it, if it is registered)."
} elseif ((Test-Blank $mode) -or ($mode -ieq 'tee')) {
    Write-Host 'AddIn.vk_WebCheck mode: tee - WebCheck answers, the calls are recorded.'
} elseif ($mode -ieq 'answer') {
    Write-Host "AddIn.vk_WebCheck mode: ANSWER - the gateway answers through $url; WebCheck is not used."
} else {
    Write-Host "AddIn.vk_WebCheck mode: '$mode' IS NOT A MODE - 1C cannot create the add-in. Run mode.ps1."
}

if (Test-Path -LiteralPath $Spool) {
    $files = @(Get-ChildItem -LiteralPath $Spool -Filter 'calls-*.jsonl' | Sort-Object Name)
    Write-Host ''
    Write-Host "Spool: $Spool ($($files.Count) file(s))"
    foreach ($f in $files | Select-Object -Last 5) {
        $lines = (Get-Content -LiteralPath $f.FullName | Measure-Object -Line).Lines
        Write-Host ("  {0}  {1} call(s)  {2:N0} bytes  last write {3:yyyy-MM-dd HH:mm:ss}" -f $f.Name, $lines, $f.Length, $f.LastWriteTime)
    }
} else {
    Write-Host ''
    Write-Host "Spool: $Spool does not exist yet."
}

# Heartbeats (docs/operations/companion-heartbeat.md): the tee's, and the mirror's if it is
# pointed at the same folder. Read only.
$Companions = $env:PRRO_WEBCHECK_TEE_COMPANIONS
if ([string]::IsNullOrEmpty($Companions)) {
    $Companions = Join-Path (Join-Path $env:ProgramData 'PrroWebCheckTee') 'companions'
}
Write-Host ''
$beats = @()
if (Test-Path -LiteralPath $Companions) {
    $beats = @(Get-ChildItem -LiteralPath $Companions -Filter '*.heartbeat.json' | Sort-Object Name)
}
if ($beats.Count -eq 0) {
    Write-Host "Heartbeats: none in $Companions (the tee writes its own once 1C has made a call through it)."
}
foreach ($file in $beats) {
    try {
        $beat = Get-Content -LiteralPath $file.FullName -Raw -Encoding UTF8 | ConvertFrom-Json
    } catch {
        Write-Host "Heartbeat $($file.Name): unreadable ($($_.Exception.Message))"
        continue
    }
    # PowerShell 7 turns the timestamp into a DateTime by itself; 5.1 leaves the string.
    if ($beat.updated_at -is [DateTime]) {
        $updated = $beat.updated_at.ToUniversalTime()
    } else {
        $updated = [DateTime]::Parse([string]$beat.updated_at, [Globalization.CultureInfo]::InvariantCulture,
            [Globalization.DateTimeStyles]::AdjustToUniversal)
    }
    $age = [int]([DateTime]::UtcNow - $updated).TotalSeconds
    $stopped = ($null -ne $beat.counters.PSObject.Properties['stopped']) -and ($beat.counters.stopped -eq 1)
    $state = if ($stopped) { 'STOPPED' } elseif ($age -gt 180) { 'STALE (not running?)' } else { 'alive' }
    Write-Host ("Heartbeat {0} {1}  pid {2}  updated {3} ({4} s ago)  -> {5}" -f
        $beat.component, $beat.version, $beat.pid, $beat.updated_at, $age, $state)
    $hostProperty = $beat.PSObject.Properties['host']
    if ($null -ne $hostProperty -and $null -ne $hostProperty.Value) {
        $h = $hostProperty.Value
        $parts = @($h.PSObject.Properties | Where-Object { $null -ne $_.Value } | ForEach-Object { "$($_.Name)=$($_.Value)" })
        Write-Host ("  host: {0}" -f ($parts -join '  '))
    }
    $counters = @($beat.counters.PSObject.Properties | ForEach-Object { "$($_.Name)=$($_.Value)" })
    Write-Host ("  counters: {0}" -f ($counters -join '  '))
    $errors = @($beat.last_errors)
    if ($errors.Count -gt 0) {
        Write-Host "  last errors ($($errors.Count) kept, newest last):"
        foreach ($e in $errors | Select-Object -Last 5) {
            Write-Host ("    {0}  {1}  {2}" -f $e.at, $e.kind, $e.text)
        }
    }
}
