<#
.SYNOPSIS
  Show where WebCheck's ProgIDs point and what the tee has recorded. Read-only.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Entries = @(
    @{ ProgId = 'WebCheck.ClassFiscal'; TeeClsid = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'; Value = 'RealClsid' },
    @{ ProgId = 'AddIn.vk_WebCheck';    TeeClsid = '{C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14}'; Value = 'RealAddInClsid' }
)
$SettingKey = 'SOFTWARE\PrroWebCheckTee'
$Spool      = Join-Path (Join-Path $env:ProgramData 'PrroWebCheckTee') 'spool'

$views = @(
    @{ Name = '64-bit'; View = [Microsoft.Win32.RegistryView]::Registry64 },
    @{ Name = '32-bit'; View = [Microsoft.Win32.RegistryView]::Registry32 }
)
if (-not [Environment]::Is64BitOperatingSystem) {
    $views = @($views | Where-Object { $_.Name -eq '32-bit' })
}

foreach ($entry in $Entries) {
    foreach ($v in $views) {
        $hklm = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $v.View)
        try {
            $key = $hklm.OpenSubKey("SOFTWARE\Classes\$($entry.ProgId)\CLSID")
            if ($null -eq $key) {
                Write-Host "[$($v.Name)] $($entry.ProgId) : not registered"
                continue
            }
            try { $current = [string]$key.GetValue('') } finally { $key.Dispose() }

            $real = '(none)'
            $settings = $hklm.OpenSubKey($SettingKey)
            if ($null -ne $settings) {
                try {
                    $value = [string]$settings.GetValue($entry.Value)
                    if (-not [string]::IsNullOrWhiteSpace($value)) { $real = $value }
                } finally { $settings.Dispose() }
            }

            if ($current -ieq $entry.TeeClsid) {
                Write-Host "[$($v.Name)] $($entry.ProgId) -> the TEE; real WebCheck CLSID: $real"
            } else {
                Write-Host "[$($v.Name)] $($entry.ProgId) -> $current (WebCheck directly); recorded real CLSID: $real"
            }
        } finally {
            $hklm.Dispose()
        }
    }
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
