<#
.SYNOPSIS
  Check the tee DLL on this PC WITHOUT installing it and WITHOUT touching WebCheck.

.DESCRIPTION
  Loads PrroWebCheckTee.dll into this PowerShell process (.NET Framework 4.x - the runtime 1C
  will load it into), wraps a stand-in object instead of the real WebCheck, makes a few calls
  and checks what came back and what was recorded. The spool goes to a temporary folder that
  is removed at the end.

  Changes nothing: no registry, no %ProgramData%, no COM registration. Needs no Administrator
  rights. What it does NOT check: creating the real WebCheck object through COM - that
  happens for the first time when 1C starts after install.ps1.

.PARAMETER TeeDll
  Path to PrroWebCheckTee.dll. Default: next to this script.
#>
[CmdletBinding()]
param(
    [string]$TeeDll = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if ([string]::IsNullOrWhiteSpace($TeeDll)) {
    $TeeDll = Join-Path $PSScriptRoot 'PrroWebCheckTee.dll'
}
$TeeDll = (Resolve-Path -LiteralPath $TeeDll).Path

$failures = 0
function Check([string]$what, [bool]$ok) {
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what"; $script:failures++ }
}

Add-Type -TypeDefinition @'
public class PrroTeeSmokeStandIn
{
    public object CheckLine = "check-line";
    public object ServerSetGet = "server-set-get";
    public string LastArgument;
    public bool FiscalReceipt(string strXML) { LastArgument = strXML; return strXML == "<ok/>"; }
    public string StatusBarXML() { return "<status/>"; }
    public bool SetSignSettings(string strXML) { LastArgument = strXML; return true; }
    public bool OpenShift(string strXML) { throw new System.InvalidOperationException("boom"); }
}
'@

$spool = Join-Path ([IO.Path]::GetTempPath()) ('prro-tee-smoke-' + [Guid]::NewGuid().ToString('N'))
$env:PRRO_WEBCHECK_TEE_SPOOL = $spool
try {
    Write-Host "Runtime: .NET $([Environment]::Version), $([IntPtr]::Size * 8)-bit process"
    $assembly = [Reflection.Assembly]::LoadFile($TeeDll)
    $type = $assembly.GetType('PrroWebCheckTee.ClassFiscalTee', $true)
    $flags = [Reflection.BindingFlags]'NonPublic, Instance'
    $ctor = $type.GetConstructor($flags, $null, [Type[]]@([object]), $null)
    $standIn = New-Object PrroTeeSmokeStandIn
    # .PSObject.BaseObject: hand the tee the object itself, not PowerShell's wrapper around it.
    $tee = $ctor.Invoke([object[]]@(, $standIn.PSObject.BaseObject))

    Check 'a call returns the real answer (true)'  ($tee.FiscalReceipt('<ok/>') -eq $true)
    Check 'a call returns the real answer (false)' ($tee.FiscalReceipt('<no/>') -eq $false)
    Check 'a string answer comes back unchanged'   ($tee.StatusBarXML() -eq '<status/>')

    $secret = 'S3cr3t-P@ss'
    $xml = "<InputParameters><Parameters fn='4000000001' KeyPass='$secret'/></InputParameters>"
    Check 'SetSignSettings is forwarded' ($tee.SetSignSettings($xml) -eq $true)
    Check 'the real object received the password unchanged' ($standIn.LastArgument -eq $xml)

    $thrown = $null
    try { [void]$tee.OpenShift('<x/>') } catch { $thrown = $_.Exception }
    while ($null -ne $thrown -and $null -ne $thrown.InnerException) { $thrown = $thrown.InnerException }
    Check "the real object's exception reaches the caller" (($null -ne $thrown) -and ($thrown -is [InvalidOperationException]) -and ($thrown.Message -eq 'boom'))

    $files = @(Get-ChildItem -LiteralPath $spool -Filter 'calls-*.jsonl' -ErrorAction SilentlyContinue)
    Check 'one spool file was created' ($files.Count -eq 1)
    if ($files.Count -eq 1) {
        $text = [IO.File]::ReadAllText($files[0].FullName, [Text.Encoding]::UTF8)
        $lines = @($text -split "`n" | Where-Object { $_ -ne '' })
        Check 'five calls were recorded, one line each' ($lines.Count -eq 5)
        $verbs = @($lines | ForEach-Object { ($_ | ConvertFrom-Json).verb })
        Check 'in the order they were made' (($verbs -join ',') -eq 'FiscalReceipt,FiscalReceipt,StatusBarXML,SetSignSettings,OpenShift')
        Check 'the key password is NOT in the spool' (-not $text.Contains($secret))
        Check 'the fiscal number is in the spool' ($text.Contains('4000000001'))
        Check 'the failed call carries its error' ((($lines[4] | ConvertFrom-Json).error) -eq 'System.InvalidOperationException: boom')
    }
} finally {
    Remove-Item Env:\PRRO_WEBCHECK_TEE_SPOOL -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $spool) { Remove-Item -LiteralPath $spool -Recurse -Force }
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "SMOKE FAILED: $failures check(s)."
    exit 1
}
Write-Host 'Smoke passed. Nothing on this PC was changed.'
