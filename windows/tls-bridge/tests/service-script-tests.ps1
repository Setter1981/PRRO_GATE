<#
.SYNOPSIS
  Tests of the bridge's service scripts (windows/tls-bridge/tls-bridge-service.ps1 and the two
  .cmd files beside it), with -DryRun only: nothing is installed or changed, and no
  Administrator rights are needed.

.DESCRIPTION
  Self-contained, plain checks (no Pester), as windows/setup/tests:

      powershell -NoProfile -ExecutionPolicy Bypass -File windows\tls-bridge\tests\service-script-tests.ps1

  Windows only (the script reads %ProgramData% and %ProgramFiles%). ASCII only, so Windows
  PowerShell 5.1 reads it right without a byte order mark.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$source = Split-Path -Parent $PSScriptRoot
$script = Join-Path $source 'tls-bridge-service.ps1'
$engine = [System.Diagnostics.Process]::GetCurrentProcess().MainModule.FileName

$failures = 0
$checks = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    $script:checks++
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

function Invoke-DryRun([string[]]$arguments) {
    $all = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $script) + $arguments + @('-DryRun')
    $output = @(& $engine @all 2>&1 | ForEach-Object { "$_" })
    return [pscustomobject]@{ code = $LASTEXITCODE; text = ($output -join "`n") }
}

$programFiles = if ($env:ProgramW6432) { $env:ProgramW6432 } else { $env:ProgramFiles }
$exe = Join-Path $programFiles 'PrroTlsBridge\tls-bridge.exe'

Write-Host 'Install -DryRun: the command the service is installed with'
$run = Invoke-DryRun @('-Action', 'Install', '-Dir', 'C:\Data\Bridge Dir', '-TrustFile', 'C:\Some Vendor\roots.pem')
Check 'exits 0 without Administrator rights' ($run.code -eq 0) "exit=$($run.code) $($run.text)"
Check 'says nothing is changed' ($run.text -match 'DRY RUN - nothing is changed') $run.text
$expected = "Would run:  `"$exe`" service install --dir `"C:\Data\Bridge Dir`" --manage-hosts --trust-file `"C:\Some Vendor\roots.pem`""
Check 'install with the folder, the hosts line and the trust file' ($run.text.Contains($expected)) "expected [$expected] in [$($run.text)]"
Check 'the journal is in the folder' ($run.text.Contains('Journal:    C:\Data\Bridge Dir\log\tls-bridge.log')) $run.text
Check 'the journal is readable by any user, the keys are not' ($run.text.Contains('Rights:     the journal readable by any user of this PC; the keys only by Administrators and the service')) $run.text
$scriptText = [IO.File]::ReadAllText($script)
Check 'the final text does not send the reader to an Administrator for the journal' (-not ($scriptText -match 'Journal \(as Administrator\)')) ''
Check 'the final text says any user can read the journal' ($scriptText.Contains('Journal (any user of this PC can read it')) ''

Write-Host 'Install -DryRun: a trusted-roots file in a folder ordinary users can write to is warned about'
$work = Join-Path ([IO.Path]::GetTempPath()) ('tls-bridge-script-tests-' + [Guid]::NewGuid().ToString('N'))
$closed = Join-Path $work 'closed'
$open = Join-Path $work 'open'
New-Item -ItemType Directory -Force -Path $closed, $open | Out-Null
& (Join-Path $env:SystemRoot 'System32\icacls.exe') $closed /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' "*$([Security.Principal.WindowsIdentity]::GetCurrent().User.Value):(OI)(CI)F" /C /Q | Out-Null
& (Join-Path $env:SystemRoot 'System32\icacls.exe') $open /grant '*S-1-5-32-545:(OI)(CI)M' /C /Q | Out-Null
$run = Invoke-DryRun @('-Action', 'Install', '-TrustFile', (Join-Path $open 'roots.pem'))
Check 'warned: ordinary users can write there' ($run.text -match 'WARNING: ordinary users of this PC can create or change files in') $run.text
Check 'still a dry run, exit 0 (a warning, not a refusal)' ($run.code -eq 0) "exit=$($run.code)"
$run = Invoke-DryRun @('-Action', 'Install', '-TrustFile', (Join-Path $closed 'roots.pem'))
Check 'no warning for a folder only Administrators and the owner can write' (-not ($run.text -match 'WARNING')) $run.text
Remove-Item -LiteralPath $work -Recurse -Force

Write-Host 'Install -DryRun -NoHosts, default folder, no trust file'
$run = Invoke-DryRun @('-Action', 'Install', '-NoHosts')
$default = Join-Path $env:ProgramData 'PrroTlsBridge'
Check 'exits 0' ($run.code -eq 0) "exit=$($run.code)"
Check 'the default folder is %ProgramData%\PrroTlsBridge' ($run.text -match [regex]::Escape("service install --dir $default")) $run.text
Check 'no hosts line without it' (-not ($run.text -match '--manage-hosts')) $run.text
Check 'no trust file unless one is named' (-not ($run.text -match '--trust-file')) $run.text

Write-Host 'Uninstall -DryRun'
$run = Invoke-DryRun @('-Action', 'Uninstall')
Check 'exits 0' ($run.code -eq 0) "exit=$($run.code)"
Check 'runs service uninstall' ($run.text.Contains("Would run:  `"$exe`" service uninstall")) $run.text
Check 'keeps the keys and the journal' ($run.text -match 'Kept:') $run.text

Write-Host 'The scripts'
foreach ($name in @('tls-bridge-service.ps1', 'tls-bridge-service-install.cmd', 'tls-bridge-service-uninstall.cmd', 'tests\service-script-tests.ps1')) {
    $bytes = [IO.File]::ReadAllBytes((Join-Path $source $name))
    $high = @($bytes | Where-Object { $_ -gt 127 }).Count
    Check "$name is ASCII only" ($high -eq 0) "$high byte(s) above 127"
}
$install = [IO.File]::ReadAllText((Join-Path $source 'tls-bridge-service-install.cmd'))
$uninstall = [IO.File]::ReadAllText((Join-Path $source 'tls-bridge-service-uninstall.cmd'))
Check 'install.cmd runs the script with -Action Install and passes its arguments on' ($install -match 'tls-bridge-service\.ps1" -Action Install %\*') $install
Check 'uninstall.cmd runs the script with -Action Uninstall' ($uninstall -match 'tls-bridge-service\.ps1" -Action Uninstall %\*') $uninstall
Check 'neither .cmd changes the hosts file itself' (-not ($install + $uninstall -match 'relay-hosts')) ''

Write-Host ''
Write-Host "$checks checks, $failures failed"
if ($failures -gt 0) { exit 1 }
exit 0
