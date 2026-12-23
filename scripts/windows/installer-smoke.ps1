<#
.SYNOPSIS
  The installer on a real Windows, silently: install, install again over it, a refusal, uninstall.

.DESCRIPTION
  Drives prro-setup-*.exe (windows/installer) with /S, the gateway component only:

    install -> the service runs with NO registers and its settings page answers -> the same
    installer over it (stop, a copy of the databases, start) -> over an update the gateway has not
    finished: refused, the service untouched -> uninstall -> the service and the programs are gone,
    the databases and settings are still there.

  Uses the installer's REAL names and folders (Program Files, ProgramData, the service list): it
  refuses to run where any of them is there already, and leaves the data folder behind. For a
  disposable PC (CI's runner). Needs an administrator and Windows PowerShell 5.1 (`powershell`:
  a pwsh parent hands its own module path down to the installer's Windows PowerShell). The
  addresses of the tax service, the collector and the updates are replaced by a closed local port:
  no network, no key, no fiscal document.

.PARAMETER Installer
  Path to prro-setup-<version>-<platform>-test.exe. Never the production one: a gateway set up for
  production may contact the production tax service even with no registers.
#>
[CmdletBinding()]
param([Parameter(Mandatory = $true)][string]$Installer)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Installer = (Resolve-Path -LiteralPath $Installer).Path
if ($Installer -cnotmatch '-test\.exe$') { throw "refusing to run: $Installer is not the TEST installer" }
$programs = Join-Path $env:ProgramFiles 'PrroWebCheckRig'
$data = Join-Path $env:ProgramData 'PrroWebCheckRig'
$toml = Join-Path $data 'gateway\prro.toml'
$database = Join-Path $data 'gateway\var\prro.sqlite3'
$exe = Join-Path $programs 'prro.exe'
$state = "$exe.update-state.json"
$log = Join-Path (Split-Path -Parent $Installer) 'prro-setup.log'
$uninstallLog = Join-Path $data 'prro-uninstall.log'
$record = Join-Path $data 'gateway\installed-mode.txt'
$serviceName = 'PrroRehearsalGateway'
$uninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\PrroGateway'
$menu = Join-Path ([Environment]::GetFolderPath('CommonPrograms')) (-join @(0x41F, 0x420, 0x420, 0x41E, 0x20, 0x448, 0x43B, 0x44E, 0x437 | ForEach-Object { [char]$_ }))

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'needs an administrator' }
foreach ($path in @($programs, $data)) { if (Test-Path -LiteralPath $path) { throw "refusing to run: $path is there already - this PC is not disposable" } }
if (Get-Service -Name $serviceName -ErrorAction SilentlyContinue) { throw "refusing to run: the service $serviceName is there already" }

$failures = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}
function Invoke-Silent([string]$file, [string[]]$arguments) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $p = Start-Process -FilePath $file -ArgumentList $arguments -PassThru
    [void]$p.Handle   # without it Windows PowerShell 5.1 does not keep the exit code
    if (-not $p.WaitForExit(300000)) { $p.Kill(); throw "$file did not finish in 5 minutes" }
    Write-Host "        ($(Split-Path -Leaf $file) $($arguments[0]): exit $($p.ExitCode), $([int]$clock.Elapsed.TotalSeconds) s)"
    return $p.ExitCode
}
function Read-Text([string]$path) { if (Test-Path -LiteralPath $path) { return [IO.File]::ReadAllText($path) } else { return '' } }
function Test-Page([string]$tomlText) {
    if ($tomlText -notmatch 'listen = "127\.0\.0\.1:(\d+)"') { return $false }
    try { return ([string](Invoke-WebRequest -Uri "http://127.0.0.1:$($Matches[1])/login" -UseBasicParsing -TimeoutSec 5).Content).Contains('action="/login"') }
    catch { return $false }
}
function Get-State { $s = Get-Service -Name $serviceName -ErrorAction SilentlyContinue; if ($s) { return [string]$s.Status } else { return 'none' } }

# What the gateway itself says of the two choices, asked beside the running service.
function Get-Choices {
    try { [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch { }
    Push-Location -LiteralPath (Split-Path -Parent $toml)
    try { return ((@(& $exe admin telemetry --config prro.toml) + @(& $exe admin update status --config prro.toml)) -join "`n") }
    finally { Pop-Location }
}
$level1 = -join @(0x441, 0x442, 0x430, 0x442, 0x438, 0x441, 0x442, 0x438, 0x43A, 0x430, 0x20, 0x442, 0x430, 0x20, 0x43F, 0x43E, 0x43C, 0x438, 0x43B, 0x43A, 0x438 | ForEach-Object { [char]$_ })   # statystyka ta pomylky

# Closed local ports: neither the tax service, nor the collector, nor the update server is asked.
$env:PRRO_RIG_DPS_ENDPOINT = 'http://127.0.0.1:9'
$env:PRRO_RIG_TELEMETRY_URL = 'https://127.0.0.1:9'
$env:PRRO_RIG_UPDATES_URL = 'https://127.0.0.1:9/manifest.json'
$passed = $false
try {
    Write-Host 'A level of reports that does not exist'
    $code = Invoke-Silent $Installer @('/S', '/REPORTS=5')
    Check 'refused: exit 3, nothing installed' ($code -eq 3 -and -not (Test-Path -LiteralPath $programs) -and (Get-State) -eq 'none') "exit=$code"

    Write-Host 'A silent installation'
    $code = Invoke-Silent $Installer @('/S', '/REPORTS=1', '/UPDATEBUTTONONLY')
    Check 'exits 0' ($code -eq 0) "exit=$code"
    Check 'the service runs' ((Get-State) -eq 'Running') (Get-State)
    $tomlText = Read-Text $toml
    Check 'with NO registers: no listener in prro.toml' (($tomlText -ne '') -and $tomlText -notmatch '\[\[listeners\]\]')
    Check 'and its settings page answers' (Test-Page $tomlText)
    Check 'only the closed local addresses are in it' ($tomlText.Contains('url = "https://127.0.0.1:9"') -and $tomlText.Contains('manifest_url = "https://127.0.0.1:9/manifest.json"') -and -not $tomlText.Contains('omela'))
    $choices = Get-Choices
    Check '/REPORTS=1: the gateway says level 1 is stored' ($choices -match "(?m): $level1\r?$") $choices
    Check '/UPDATEBUTTONONLY: the gateway says auto_install=off' ($choices -match '(?m)^auto_install=off\r?$') $choices
    $path = [string](Get-CimInstance -ClassName Win32_Service -Filter "Name='$serviceName'").PathName
    Check 'the service''s program is the installed one' ($path.IndexOf($exe, [StringComparison]::OrdinalIgnoreCase) -ge 0) $path
    $entry = Get-ItemProperty -LiteralPath $uninstallKey -ErrorAction SilentlyContinue
    # TESTOVYI
    Check 'the list of installed programs says it is the test one' (($null -ne $entry) -and $entry.DisplayName.Contains((-join @(0x422, 0x415, 0x421, 0x422, 0x41E, 0x412, 0x418, 0x419 | ForEach-Object { [char]$_ }))))
    Check 'and the data folder has it recorded' ((Read-Text $record).Trim() -ceq 'test')
    $version = [string](& $exe version)
    Check 'the list of installed programs has it, with the program''s own version' (($null -ne $entry) -and $version.StartsWith("prro $($entry.DisplayVersion)+")) $version
    Check 'the Start menu has its shortcuts, the page''s among them' (@(Get-ChildItem -LiteralPath $menu -ErrorAction SilentlyContinue).Count -eq 4 -and @(Get-ChildItem -LiteralPath $menu -Filter '*.url' -ErrorAction SilentlyContinue).Count -eq 1)
    Check 'only the gateway was put there' (-not (Test-Path -LiteralPath (Join-Path $programs 'print-service.exe')) -and -not (Test-Path -LiteralPath (Join-Path $programs 'prro-webcheck-mirror.exe')))
    Check 'the log is beside the installer' ((Read-Text $log) -match '== Gateway')
    # A word the kit's script prints (HOTOVO): what a person is shown of a failure comes the same way.
    Check 'and the kit''s Ukrainian output is readable in it' ((Read-Text $log).Contains((-join @(0x413, 0x43E, 0x442, 0x43E, 0x432, 0x43E | ForEach-Object { [char]$_ }))))

    Write-Host 'The same installer over it'
    $code = Invoke-Silent $Installer @('/S', '/REPORTS=0')
    Check 'exits 0' ($code -eq 0) "exit=$code"
    $choices = Get-Choices
    Check 'the choices made before stand, whatever /REPORTS says now' ($choices -match "(?m): $level1\r?$" -and $choices -match '(?m)^auto_install=off\r?$') $choices
    Check 'the service runs again and the page answers' ((Get-State) -eq 'Running' -and (Test-Page (Read-Text $toml)))
    Check 'prro.toml is as it was' ((Read-Text $toml) -ceq $tomlText)
    $copies = @(Get-ChildItem -LiteralPath (Join-Path $data 'gateway\installer-backup') -Recurse -File -ErrorAction SilentlyContinue | ForEach-Object { $_.Name })
    Check 'a copy of both databases, the settings and the program was made first' (@(@('prro.sqlite3', 'prro_secure.sqlite3', 'prro.toml', 'prro.exe') | Where-Object { $copies -notcontains $_ }).Count -eq 0) ($copies -join ' ')

    Write-Host 'Over an update the gateway has not finished'
    [IO.File]::WriteAllText($state, '{ "schema_version": 1, "phase": "rollback_refused" }')
    $code = Invoke-Silent $Installer @('/S')
    Remove-Item -LiteralPath $state
    Check 'refused: exit 3' ($code -eq 3) "exit=$code"
    Check 'the log names the state' ((Read-Text $log).Contains('rollback_refused'))
    Check 'the service was not touched' ((Get-State) -eq 'Running' -and (Test-Page $tomlText))

    # Only the record is changed: the gateway itself goes on with its closed local address.
    Write-Host 'Over a gateway recorded as a production one'
    [IO.File]::WriteAllText($record, "production`r`n")
    $code = Invoke-Silent $Installer @('/S')
    [IO.File]::WriteAllText($record, "test`r`n")
    Check 'refused: exit 3, the service was not touched' ($code -eq 3 -and (Get-State) -eq 'Running' -and (Test-Page $tomlText)) "exit=$code"

    Write-Host 'A silent uninstallation'
    # _?= : run from where it is and wait (otherwise it copies itself to TEMP and returns at once);
    # the uninstaller's own file and the folder then stay.
    $code = Invoke-Silent (Join-Path $programs 'uninstall-prro.exe') @('/S', "_?=$programs")
    Check 'exits 0' ($code -eq 0) "exit=$code"
    Check 'the service is gone' ((Get-State) -eq 'none') (Get-State)
    Check 'the programs are gone' (@(Get-ChildItem -LiteralPath $programs -ErrorAction SilentlyContinue | Where-Object { $_.Name -ne 'uninstall-prro.exe' }).Count -eq 0) (@(Get-ChildItem -LiteralPath $programs -ErrorAction SilentlyContinue | ForEach-Object { $_.Name }) -join ' ')
    Check 'the list of installed programs and the Start menu no longer have it' (-not (Test-Path -LiteralPath $uninstallKey) -and -not (Test-Path -LiteralPath $menu))
    Check 'the databases and the settings are still there' ((Test-Path -LiteralPath $database) -and (Test-Path -LiteralPath (Join-Path $data 'gateway\var\prro_secure.sqlite3')) -and (Read-Text $toml) -ceq $tomlText)
    $passed = ($failures -eq 0)
}
finally {
    if (-not $passed) {
        foreach ($file in @($log, $uninstallLog)) { Write-Host "---- $file"; Write-Host (Read-Text $file) }
        foreach ($file in @(Get-ChildItem -Path (Join-Path $data 'gateway\logs') -Filter '*.log' -ErrorAction SilentlyContinue)) { Write-Host "---- $($file.FullName)"; Get-Content -LiteralPath $file.FullName -Tail 40 | Write-Host }
    }
    if (Get-Service -Name $serviceName -ErrorAction SilentlyContinue) {
        # Whatever happened above, do not leave the service behind.
        & sc.exe stop $serviceName | Out-Null
        Start-Sleep -Seconds 5
        & sc.exe delete $serviceName | Out-Null
    }
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "INSTALLER SMOKE FAILED: $failures check(s)."
    exit 1
}
Write-Host 'Installer smoke passed.'
