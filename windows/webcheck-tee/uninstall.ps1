<#
.SYNOPSIS
  Remove the PRRO WebCheck tee: give "WebCheck.ClassFiscal" back to WebCheck.

.DESCRIPTION
  Reverses install.ps1, per registry view:
    1. HKLM\SOFTWARE\Classes\WebCheck.ClassFiscal\CLSID  = the CLSID recorded in RealClsid
    2. regasm /unregister PrroWebCheckTee.dll
    3. HKLM\SOFTWARE\PrroWebCheckTee is removed
  The spool directory and the backups are left in place.

  Step 1 is done FIRST and does not depend on the DLL being present: after it 1C talks to
  WebCheck directly again, whatever happens to the rest.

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

$TeeClsid   = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'
$ProgId     = 'WebCheck.ClassFiscal'
$ProgIdKey  = "SOFTWARE\Classes\$ProgId\CLSID"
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

# The real CLSID, from whichever view recorded it (the ProgID key is usually shared between
# the views; the tee's settings key is not). Read before anything is removed.
$real = $null
foreach ($v in $views) {
    $hklm = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $v.View)
    try {
        $settings = $hklm.OpenSubKey($SettingKey)
        if ($null -ne $settings) {
            try {
                $recorded = [string]$settings.GetValue('RealClsid')
                if ([string]::IsNullOrWhiteSpace($real) -and -not [string]::IsNullOrWhiteSpace($recorded)) { $real = $recorded }
            } finally { $settings.Dispose() }
        }
    } finally {
        $hklm.Dispose()
    }
}

foreach ($v in $views) {
    $hklm = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $v.View)
    try {

        # 1. Give the ProgID back - first, and independently of everything below.
        $key = $hklm.OpenSubKey($ProgIdKey, $true)
        if ($null -ne $key) {
            try {
                $current = [string]$key.GetValue('')
                if ($current -ieq $TeeClsid) {
                    if ([string]::IsNullOrWhiteSpace($real)) {
                        throw "[$($v.Name)] the ProgID points at the tee but RealClsid is missing. Restore it from a backup-*.reg file in %ProgramData%\PrroWebCheckTee, or re-register WebCheck."
                    }
                    $key.SetValue('', $real, [Microsoft.Win32.RegistryValueKind]::String)
                    Write-Host "[$($v.Name)] $ProgId points at WebCheck again ($real)."
                } else {
                    Write-Host "[$($v.Name)] $ProgId does not point at the tee ($current) - left as is."
                }
            } finally {
                $key.Dispose()
            }
        } else {
            Write-Host "[$($v.Name)] $ProgId is not registered in this view."
        }

        # 2. Unregister the tee's own class.
        if ((Test-Path -LiteralPath $TeeDll) -and (Test-Path -LiteralPath $v.Regasm)) {
            & $v.Regasm (Resolve-Path -LiteralPath $TeeDll).Path /unregister /nologo
            if ($LASTEXITCODE -ne 0) { Write-Warning "[$($v.Name)] regasm /unregister failed; the tee's class stays registered but nothing points at it." }
        } else {
            Write-Warning "[$($v.Name)] tee DLL or regasm not found; the tee's class stays registered but nothing points at it."
        }

        # 3. Remove the tee's settings.
        if ($null -ne $hklm.OpenSubKey($SettingKey)) {
            $hklm.DeleteSubKeyTree($SettingKey)
        }
    } finally {
        $hklm.Dispose()
    }
}

Write-Host ''
Write-Host 'Done. The spool and the backups under %ProgramData%\PrroWebCheckTee were left in place.'
