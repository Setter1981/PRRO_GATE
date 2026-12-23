<#
.SYNOPSIS
  Tests of the installer's step script (windows/installer/installer.ps1) and of test / production
  (windows/setup/rig-mode.ps1): the refusals and what they read. Functions only: no service, no registry, no program of the PC is asked.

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

    Write-Host 'Our own processes are not "still running from the folder"'
    $processes = @(
        @{ id = 100; parent = 4; started = '20261223233300.000000+000' }    # the desktop
        @{ id = 200; parent = 100; started = '20261223233305.000000+000' }  # uninstall-prro.exe, in place (_?=)
        @{ id = 300; parent = 200; started = '20261223233306.000000+000' }  # this script's PowerShell
        @{ id = 400; parent = 100; started = '20261223233301.000000+000' }  # a gateway in a window
        @{ id = 500; parent = 600; started = '20261223233302.000000+000' }  # its parent's number went to a later program
        @{ id = 600; parent = 100; started = '20261223233309.000000+000' }
        @{ id = 700; parent = 700; started = '20261223233302.000000+000' }
    ) | ForEach-Object { [pscustomobject]$_ }
    Check 'the uninstaller that waits for the script is ours, the gateway beside it is not' ((@(Get-ProcessLine 300 $processes) -join ' ') -eq '300 200 100') (@(Get-ProcessLine 300 $processes) -join ' ')
    Check 'a number taken over by a later program is not a parent' ((@(Get-ProcessLine 500 $processes) -join ' ') -eq '500')
    Check 'its own parent: no endless walk' ((@(Get-ProcessLine 700 $processes) -join ' ') -eq '700')
    Check 'no table: the process itself' ((@(Get-ProcessLine 300 @()) -join ' ') -eq '300')

    Write-Host 'Which databases are copied'
    $gateway = Join-Path $work 'gateway'
    $names = { param($toml) (@(Get-DatabaseFiles $toml $gateway) | ForEach-Object { Split-Path -Leaf $_ }) -join ' ' }
    $files = @(Get-DatabaseFiles "app_name = `"prro`"`n`n[database]`ndb_path = `"var/prro.sqlite3`"`nsecure_db_path = `"var/prro_secure.sqlite3`"`n`n[admin_ui]`n" $gateway)
    Check 'the kit''s own settings: both, under the gateway folder' ($files.Count -eq 2 -and $files[0].StartsWith($gateway) -and (& $names "[database]`ndb_path = `"var/prro.sqlite3`"`n") -eq 'prro.sqlite3 prro_secure.sqlite3') ($files -join ' ')
    Check 'other names, CRLF, a literal string' ((& $names "[database]`r`ndb_path = `"data/a.db`"`r`nsecure_db_path = 'data/b.db'`r`n[x]`r`n") -eq 'a.db b.db') (& $names "[database]`r`ndb_path = `"data/a.db`"`r`nsecure_db_path = 'data/b.db'`r`n[x]`r`n")
    Check 'a db_path of another section is not taken' ((& $names "[other]`ndb_path = `"z.db`"`n") -eq 'prro.sqlite3 prro_secure.sqlite3')

    Write-Host 'Test or production (windows/setup/rig-mode.ps1)'
    $modeScript = Join-Path $work 'rig-mode.ps1'
    $text = [IO.File]::ReadAllText((Join-Path $windows 'setup/rig-mode.ps1'), [Text.Encoding]::UTF8)
    [IO.File]::WriteAllText($modeScript, (($text -replace "`r`n", "`n") -replace "`n", "`r`n"), (New-Object System.Text.UTF8Encoding $true))
    . $modeScript
    $kitFolder = Join-Path $work 'a-kit'
    New-Item -ItemType Directory -Force -Path $kitFolder | Out-Null
    Check 'a kit without the marker is a test one' ((Get-KitMode $kitFolder) -ceq 'test')
    foreach ($pair in @(@("test`r`n", 'test'), @("production`r`n", 'production'), @('Production', 'unknown'), @('', 'unknown'), @('test production', 'unknown'))) {
        [IO.File]::WriteAllText((Join-Path $kitFolder 'kit-mode.txt'), $pair[0])
        Check "the marker '$($pair[0].Trim())': $($pair[1])" ((Get-KitMode $kitFolder) -ceq $pair[1])
    }
    $dps = { param($address) "[admin_ui]`r`nlisten = `"127.0.0.1:8443`"`r`n[supervisor.dps]`r`nendpoint = `"$address`"`r`n[updates]`r`nendpoint = `"https://127.0.0.1:1`"`r`n" }
    foreach ($pair in @(@('https://cabinet.tax.gov.ua:9443', 'test'), @('http://127.0.0.1:9', 'test'), @('http://localhost:5000', 'test'),
            @($ProductionDps, 'production'), @('https://cabinet.tax.gov.ua', 'production'), @('https://cabinet.tax.gov.ua.example.invalid:9443', 'production'), @('not an address', 'unknown'))) {
        Check "the settings' address $($pair[0]): $($pair[1])" ((Get-TomlMode (& $dps $pair[0])) -ceq $pair[1]) (Get-TomlMode (& $dps $pair[0]))
    }
    Check 'the production address is the tax service''s own' ($ProductionDps -ceq 'https://prro.tax.gov.ua:443')
    $data = Join-Path $work 'installed'
    $there = { (@(Get-InstalledModes $data)) -join ' ' }
    Check 'an empty place: nothing found' ((& $there) -eq '')
    New-Item -ItemType Directory -Force -Path (Join-Path $data 'var') | Out-Null
    [IO.File]::WriteAllText((Join-Path $data 'var/prro.sqlite3'), '')
    Check 'databases without settings: found, of no known mode' ((& $there) -eq 'unrecorded')
    [IO.File]::WriteAllText((Join-Path $data 'prro.toml'), (& $dps 'https://cabinet.tax.gov.ua:9443'))
    Check 'a gateway from before the record: known by its address' ((& $there) -eq 'test')
    [IO.File]::WriteAllText((Join-Path $data 'installed-mode.txt'), "production`r`n")
    Check 'the record and the address disagree: both are found' ((& $there) -eq 'production test')
    foreach ($row in @(
            @('test', @(), $true), @('production', @(), $true), @('test', @('test'), $true), @('production', @('production'), $true),
            @('test', @('production'), $false), @('production', @('test'), $false), @('production', @('production', 'test'), $false), @('test', @('production', 'test'), $false),
            @('production', @('unrecorded'), $false), @('test', @('unrecorded'), $true), @('test', @('unknown'), $false), @('production', @('unknown'), $false),
            @('unknown', @(), $false), @('unknown', @('test'), $false))) {
        $said = Get-ModeRefusal $row[0] $row[1] $data
        Check "a $($row[0]) kit over '$($row[1] -join ' ')': $(if ($row[2]) { 'allowed' } else { 'refused' })" (($said -eq '') -eq $row[2]) $said
    }
    Check 'the refusal names where the data is' ((Get-ModeRefusal 'production' @('test') $data).Contains($data))
    Check 'a production kit under CI or with a test override: does not run, the variable named' ((Get-ProductionRunRefusal 'production' @('PATH', 'CI')).Contains('CI') -and (Get-ProductionRunRefusal 'production' @('PRRO_RIG_DATA')).Contains('PRRO_RIG_DATA'))
    Check 'without them it does; a test kit always does' ((Get-ProductionRunRefusal 'production' @('PATH', 'CID')) -eq '' -and (Get-ProductionRunRefusal 'test' @('CI', 'PRRO_RIG_DATA')) -eq '')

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
