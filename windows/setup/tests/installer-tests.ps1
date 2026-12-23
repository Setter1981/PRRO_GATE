<#
.SYNOPSIS
  Tests of the installer's step script (windows/installer/installer.ps1): the refusals and what it
  reads. Functions only: no service, no registry, no program of the PC is asked.

.DESCRIPTION
  Runs in Windows PowerShell 5.1 and in pwsh:

      powershell -NoProfile -ExecutionPolicy Bypass -File windows\setup\tests\installer-tests.ps1

  The steps themselves (services, files, the uninstaller) are run by scripts/windows/installer-smoke.ps1.
  This file is ASCII on purpose, as gateway-setup-tests.ps1 is.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$failures = 0
$checks = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    $script:checks++
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

$windows = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-installer-tests-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $work | Out-Null
if (-not $env:ProgramData) { $env:ProgramData = $work }   # pwsh outside Windows
try {
    # As build.sh ships it: a byte-order mark and CRLF.
    $script = Join-Path $work 'installer.ps1'
    $text = [IO.File]::ReadAllText((Join-Path $windows 'installer/installer.ps1'), [Text.Encoding]::UTF8)
    [IO.File]::WriteAllText($script, (($text -replace "`r`n", "`n") -replace "`n", "`r`n"), (New-Object System.Text.UTF8Encoding $true))
    . $script -Step None

    Write-Host 'The version already installed'
    $v = Get-VersionNumber 'prro 0.2.4+16706dfe (x86_64-pc-windows-msvc)'
    Check 'read from the program''s own line' ("$v" -eq '0.2.4') "$v"
    Check 'another program''s line is no version' ($null -eq (Get-VersionNumber 'print-service 0.2.4'))
    Check 'same version: allowed' ((Get-VersionRefusal $v '0.2.4') -eq '')
    Check 'older installed: allowed' ((Get-VersionRefusal $v '0.10.0') -eq '')
    Check 'newer installed: refused, both named' ((Get-VersionRefusal (Get-VersionNumber 'prro 0.10.0') '0.9.9') -match '0\.10\.0.*0\.9\.9')
    Check 'a program that does not say its version: refused' ((Get-VersionRefusal $null '0.2.4') -ne '')

    Write-Host 'An update the gateway began itself'
    $state = Join-Path $work 'prro.exe.update-state.json'
    Check 'no state file: go on' ((Get-UpdateRefusal $state) -eq '')
    foreach ($phase in @('confirmed', 'rolled_back', 'not_installed')) {
        [IO.File]::WriteAllText($state, "{ `"schema_version`": 1, `"phase`": `"$phase`" }")
        Check "finished ($phase): go on" ((Get-UpdateRefusal $state) -eq '')
    }
    foreach ($phase in @('quiescing', 'backed_up', 'preflight_passed', 'swapping', 'awaiting_confirmation', 'rolling_back', 'rollback_refused', 'a_later_phase')) {
        [IO.File]::WriteAllText($state, "{ `"schema_version`": 1, `"phase`": `"$phase`" }")
        $said = Get-UpdateRefusal $state
        Check "unfinished ($phase): refused, the phase and the file named" ($said.Contains($phase) -and $said.Contains($state))
    }
    foreach ($bad in @('', 'not json', '{ "schema_version": 1 }', '[]')) {
        [IO.File]::WriteAllText($state, $bad)
        Check "a state file that cannot be read ('$bad'): refused" ((Get-UpdateRefusal $state).Contains($state))
    }

    Write-Host 'Whose service it is'
    Check 'a quoted command line' ((Get-CommandExe '"C:\Program Files\PrroWebCheckRig\prro.exe" service run --config "C:\x y\prro.toml"') -eq 'C:\Program Files\PrroWebCheckRig\prro.exe')
    Check 'an unquoted one with spaces' ((Get-CommandExe 'C:\Some Folder\prro.exe service run') -eq 'C:\Some Folder\prro.exe')
    Check 'nothing to read' ((Get-CommandExe '') -eq '')
    Check 'inside the folder, whatever the case' (Test-PathInside 'c:\program files\PrroWebCheckRig\prro.exe' 'C:\Program Files\PrroWebCheckRig')
    Check 'a folder whose name only begins the same is another' (-not (Test-PathInside 'C:\Program Files\PrroWebCheckRig2\prro.exe' 'C:\Program Files\PrroWebCheckRig'))
    Check 'no path is not inside' (-not (Test-PathInside '' 'C:\Program Files\PrroWebCheckRig'))

    Write-Host 'Which databases are copied'
    $gateway = Join-Path $work 'gateway'
    $names = { param($toml) (@(Get-DatabaseFiles $toml $gateway) | ForEach-Object { Split-Path -Leaf $_ }) -join ' ' }
    $files = @(Get-DatabaseFiles "app_name = `"prro`"`n`n[database]`ndb_path = `"var/prro.sqlite3`"`nsecure_db_path = `"var/prro_secure.sqlite3`"`n`n[admin_ui]`n" $gateway)
    Check 'the kit''s own settings: both, under the gateway folder' ($files.Count -eq 2 -and $files[0].StartsWith($gateway) -and (& $names "[database]`ndb_path = `"var/prro.sqlite3`"`n") -eq 'prro.sqlite3 prro_secure.sqlite3') ($files -join ' ')
    Check 'other names, CRLF, a literal string' ((& $names "[database]`r`ndb_path = `"data/a.db`"`r`nsecure_db_path = 'data/b.db'`r`n[x]`r`n") -eq 'a.db b.db') (& $names "[database]`r`ndb_path = `"data/a.db`"`r`nsecure_db_path = 'data/b.db'`r`n[x]`r`n")
    Check 'a db_path of another section is not taken' ((& $names "[other]`ndb_path = `"z.db`"`n") -eq 'prro.sqlite3 prro_secure.sqlite3')

    Write-Host 'What the person is shown of a script that failed'
    $error1 = -join @([char]0x41E, [char]0x428, [char]0x418, [char]0x411, [char]0x41A, [char]0x410)   # OSHIBKA
    Check 'from the script''s last error to its end' ((Get-FailureTail @('one', "$error1`: first", 'two', "$error1`: second", '  detail', '')) -eq "$error1`: second`r`n  detail")
    Check 'no error line: the last six' ((Get-FailureTail @('1', '2', '3', '4', '5', '6', '7')) -eq "2`r`n3`r`n4`r`n5`r`n6`r`n7")
    Check 'a silent script says so' ((Get-FailureTail @()) -ne '')
}
finally { Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue }

Write-Host ''
if ($failures -gt 0) {
    Write-Host "INSTALLER TESTS FAILED: $failures of $checks check(s)."
    exit 1
}
Write-Host "Installer tests passed: $checks checks ($($PSVersionTable.PSEdition) $($PSVersionTable.PSVersion))."
