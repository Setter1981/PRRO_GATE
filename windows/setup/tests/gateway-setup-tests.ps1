<#
.SYNOPSIS
  Tests of the rehearsal kit's gateway setup: windows/setup/rig-webcheck.ps1 and
  windows/setup/rehearsal.ps1 -Action GatewaySetup, against a FAKE WebCheck folder and a FAKE prro.exe.

.DESCRIPTION
  Self-contained; runs in Windows PowerShell 5.1 and in pwsh:

      powershell -NoProfile -ExecutionPolicy Bypass -File windows\setup\tests\gateway-setup-tests.ps1
      pwsh -NoProfile -File windows\setup\tests\gateway-setup-tests.ps1

  Everything happens in a fresh temporary folder:
    - a fake WebCheck folder: settings.ini in cp1251 with three registers (two production, one
      test), ospus.ini with password values, Logo\ChekFooterSection.ini, and DB\, Keys\, Lic\,
      Backup\ files that the guard must refuse;
    - a copy of the kit's scripts re-encoded the way build.sh ships them (UTF-8 BOM, CRLF);
    - prro.exe replaced (PRRO_RIG_GATEWAY_EXE) by a .cmd stub that logs its arguments and answers
      `admin add-operator --help` (with / without --outcome-codes), and prro-webcheck-import.exe
      replaced (PRRO_RIG_IMPORT_EXE) by a .cmd stub that logs its arguments and fakes the
      import (dry run / real / failing).
  PRRO_WEBCHECK_DIR always names the fake folder: the real %ProgramData%\WebCheck is never read.
  No network, no key, no password.

  This file is ASCII on purpose (Windows PowerShell 5.1 reads a script without a byte-order mark
  as ANSI); the Russian / Ukrainian texts it expects are spelled by code points (Cyr).
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Cyr([string]$codes) { -join @($codes -split ' ' | ForEach-Object { [char][Convert]::ToInt32($_, 16) }) }

$source = Split-Path -Parent $PSScriptRoot
$engine = [System.Diagnostics.Process]::GetCurrentProcess().MainModule.FileName
$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-gw-setup-tests-' + [Guid]::NewGuid().ToString('N'))
$kit = Join-Path $work 'kit'
$fakeWebCheck = Join-Path $work 'ProgramData\WebCheck'
$noWebCheck = Join-Path $work 'ProgramData\NoWebCheckHere'
$stub = Join-Path $kit 'prro.cmd'
$importStub = Join-Path $kit 'prro-webcheck-import.cmd'
$stubLog = Join-Path $kit 'prro-calls.log'
$answersFile = Join-Path $kit 'gateway-answers.json'
$keyFile = Join-Path $work 'test-cashier.key'

$realWebCheck = Join-Path $env:ProgramData 'WebCheck'
if ($fakeWebCheck -ieq $realWebCheck -or $noWebCheck -ieq $realWebCheck) { throw 'refusing to run: the fake WebCheck folder is the real one' }

# Texts the scripts print (Ukrainian, verbatim from the operator).
$notChosenText = Cyr '043d 0435 0020 043e 0431 0440 0430 043d 0456 0020 2014 0020 043d 0435 0020 0447 0456 043f 0430 0454 043c 043e'   # ne obrani - ne chipaiemo
$cashiersText = Cyr '041a 0430 0441 0438 0440 0438 0020 0442 0430 0020 043a 043b 044e 0447 0456 0020 2014 0020 0437 0020 0057 0065 0062 0043 0068 0065 0063 006b'   # Kasyry ta kliuchi - z WebCheck
$noPasswordsText = Cyr '043f 0430 0440 043e 043b 0456 0020 043d 0430 0020 0435 043a 0440 0430 043d 0020 043d 0435 0020 0432 0438 0432 043e 0434 044f 0442 044c 0441 044f'   # paroli na ekran ne vyvodiatsia
$productionText = Cyr '0411 041e 0415 0412 0410 042f'   # BOEVAYA (production)
$nothingChangesText = Cyr '043d 0438 0447 0435 0433 043e 0020 043d 0435 0020 043c 0435 043d 044f 0435 0442 0441 044f'   # nichego ne menyaetsya
$shopName = Cyr '0422 0435 0441 0442 043e 0432 0438 0439 0020 043c 0430 0433 0430 0437 0438 043d'   # Testovyi mahazyn
$twiceText = Cyr '0432 043a 0430 0437 0430 043d 0430 0020 0434 0432 0456 0447 0456'   # vkazana dvichi
$twoWebCheckText = Cyr '0434 0432 0456 0020 043a 0430 0441 0438 0020 0057 0065 0062 0043 0068 0065 0063 006b'   # dvi kasy WebCheck
$portText = Cyr '043f 043e 0440 0442'   # port
$alreadyText = Cyr '0432 0436 0435 0020 043d 0430 043b 0430 0448 0442 043e 0432 0430 043d 0430'   # vzhe nalashtovana
$unchangedText = Cyr '043d 0456 0447 043e 0433 043e 0020 043d 0435 0020 0437 043c 0456 043d 044e 0454 0442 044c 0441 044f'   # nichoho ne zminiuietsia

$failures = 0
$checks = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    $script:checks++
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

# ---- the fake world -------------------------------------------------------------------------

New-Item -ItemType Directory -Force -Path $kit, $fakeWebCheck | Out-Null
foreach ($folder in @('DB', 'Keys', 'Lic', 'Backup', 'Logo')) { New-Item -ItemType Directory -Force -Path (Join-Path $fakeWebCheck $folder) | Out-Null }
foreach ($canary in @('DB\4000000001.db', 'DB\x', 'Keys\x', 'Lic\x', 'Backup\x')) {
    [IO.File]::WriteAllText((Join-Path $fakeWebCheck $canary), 'canary: must never be opened by the kit')
}
$cp1251 = [Text.Encoding]::GetEncoding(1251)
$settingsIni = @(
    '[Main]'
    "Name=$shopName"
    '[Fns]'
    '1=4000000001'
    '2=4000000002'
    '3=4000000003'
    '[F1]'
    'TIN=1234567890'
    'FiscalMode=1'
    'Path=C:\ProgramData\WebCheck\DB\4000000001.db'
    'Offline=1'
    'AutomatOfflineOn=1'
    'OfflineMin=50'
    'OfflineMax=500'
    'PrinterWidth=80'
    'AllowableCash=1'
    'useecheckmegovua=0'
    'KeyPassword=must-not-be-read'
    '[F2]'
    'TIN=87654321'
    'FiscalMode=0'
    'OfflineMin=10'
    'OfflineMax=100'
    'PrinterWidth=57'
    '[F3]'
    'TIN=1122334455'
    'FiscalMode=1'
) -join "`r`n"
[IO.File]::WriteAllBytes((Join-Path $fakeWebCheck 'settings.ini'), $cp1251.GetBytes($settingsIni))
$ospusIni = @('[OSPUS]', 'Server=acsk.example.invalid', 'KeyPass=secret-one', 'password=secret-two', 'UserPASSWORD=secret-three', 'Other=ok') -join "`r`n"
[IO.File]::WriteAllBytes((Join-Path $fakeWebCheck 'ospus.ini'), $cp1251.GetBytes($ospusIni))
[IO.File]::WriteAllBytes((Join-Path $fakeWebCheck 'Logo\ChekFooterSection.ini'), $cp1251.GetBytes("[Footer]`r`nLine1=Thanks"))
[IO.File]::WriteAllText($keyFile, 'not a real key')

# The kit's scripts as build.sh ships them: a byte-order mark and CRLF.
$bom = New-Object System.Text.UTF8Encoding($true)
foreach ($name in @('rehearsal.ps1', 'rig-mapping.ps1', 'rig-webcheck.ps1', 'rig-trust.ps1', 'rig-mode.ps1', 'rig-answer.ps1', 'rig-print.ps1', 'setup.ps1', 'mapping.ps1')) {
    $text =[IO.File]::ReadAllText((Join-Path $source $name), [Text.Encoding]::UTF8)
    $text = ($text -replace "`r`n", "`n") -replace "`n", "`r`n"
    [IO.File]::WriteAllText((Join-Path $kit $name), $text, $bom)
}

# prro.exe stand-in: logs every call; `admin add-operator --help` names --outcome-codes (what the
# import program needs of the gateway); FAKE_PRRO_NO_IMPORT - an older build without it.
$stubText = @(
    '@echo off'
    '>>"%~dp0prro-calls.log" echo %*'
    'if "%~1"=="version" echo prro 0.0.1+0a1b2c3d (x86_64-pc-windows-gnu)'
    'if not "%~2"=="add-operator" exit /b 0'
    'if not "%~3"=="--help" exit /b 0'
    'if defined FAKE_PRRO_NO_IMPORT exit /b 0'
    'echo       --outcome-codes  For a calling program'
    'exit /b 0'
) -join "`r`n"
[IO.File]::WriteAllText($stub, $stubText + "`r`n", [Text.Encoding]::ASCII)
# prro-webcheck-import.exe stand-in: logs every call (prefixed with its name, into the same log),
# answers --dry-run (a preview line) and the real run; FAKE_PRRO_IMPORT_FAIL - the real run fails.
$importStubText = @(
    '@echo off'
    '>>"%~dp0prro-calls.log" echo prro-webcheck-import %*'
    'echo %* | findstr /c:"--dry-run" >nul'
    'if not errorlevel 1 goto dryrun'
    'if defined FAKE_PRRO_IMPORT_FAIL goto fail'
    'echo imported: Test Cashier One, tax ****0001'
    'exit /b 0'
    ':dryrun'
    'echo Test Cashier One, tax ****0001, key file: found'
    'exit /b 0'
    ':fail'
    'echo error: the WebCheck database could not be read 1>&2'
    'exit /b 65'
) -join "`r`n"
[IO.File]::WriteAllText($importStub, $importStubText + "`r`n", [Text.Encoding]::ASCII)

$savedEnv = @{}
foreach ($name in @('PRRO_WEBCHECK_DIR', 'PRRO_RIG_GATEWAY_EXE', 'PRRO_RIG_IMPORT_EXE', 'PRRO_RIG_DATA', 'PRRO_WEBCHECK_TEE_SPOOL', 'PRRO_RIG_DPS_ENDPOINT', 'FAKE_PRRO_NO_IMPORT', 'FAKE_PRRO_IMPORT_FAIL', 'PRRO_RIG_FREE_PORTS', 'PRRO_RIG_ANY_FOLDER', 'PRRO_RIG_TELEMETRY_URL', 'PRRO_RIG_UPDATES_URL')) {
    $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name)
}
$env:PRRO_WEBCHECK_DIR = $fakeWebCheck
$env:PRRO_RIG_GATEWAY_EXE = $stub
$env:PRRO_RIG_IMPORT_EXE = $importStub
$env:PRRO_WEBCHECK_TEE_SPOOL = Join-Path $work 'spool'
$env:PRRO_RIG_DPS_ENDPOINT = $null
$env:PRRO_RIG_TELEMETRY_URL = $null
$env:PRRO_RIG_UPDATES_URL = $null
$env:FAKE_PRRO_NO_IMPORT = $null
$env:FAKE_PRRO_IMPORT_FAIL = $null
# The kit's default listener ports: a rehearsal gateway already running on this PC may hold them.
# Every other port the tests use is probed for real (the busy-port tests hold their own).
$env:PRRO_RIG_FREE_PORTS = '18080,18081'
# The kit under test lies in a temporary folder, not in Program Files.
$env:PRRO_RIG_ANY_FOLDER = '1'

function Write-Answers([string]$json) { [IO.File]::WriteAllText($answersFile, $json, (New-Object System.Text.UTF8Encoding $false)) }
function Remove-Answers { if (Test-Path -LiteralPath $answersFile) { Remove-Item -LiteralPath $answersFile } }
$oneChosen = '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101" } ] }'

function Get-PreviewDirs { return @(Get-ChildItem -LiteralPath ([IO.Path]::GetTempPath()) -Directory -Filter 'prro-rig-preview-*' -ErrorAction SilentlyContinue | ForEach-Object { $_.Name }) }

# One GatewaySetup in a child process of the same PowerShell, with its own empty data folder and
# the given lines on its standard input. Returns { code, out, data, calls }.
function Invoke-Setup([string]$arguments = '', [string[]]$stdin = @(), [hashtable]$extraEnv = @{}, [string]$action = 'GatewaySetup', [string]$data = '') {
    if (-not $data) { $data = Join-Path $work ('data-' + [Guid]::NewGuid().ToString('N').Substring(0, 8)) }
    $env:PRRO_RIG_DATA = $data
    if (Test-Path -LiteralPath $stubLog) { Remove-Item -LiteralPath $stubLog }
    foreach ($k in $extraEnv.Keys) { [Environment]::SetEnvironmentVariable($k, $extraEnv[$k]) }
    try {
        $script = (Join-Path $kit 'rehearsal.ps1') -replace "'", "''"
        $command = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; & '$script' -Action $action $arguments; exit `$LASTEXITCODE"
        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $engine
        $psi.Arguments = '-NoProfile -ExecutionPolicy Bypass -Command "' + $command + '"'
        $psi.WorkingDirectory = $work
        $psi.UseShellExecute = $false
        $psi.RedirectStandardInput = $true
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $psi.StandardOutputEncoding = [Text.Encoding]::UTF8
        $p = [System.Diagnostics.Process]::Start($psi)
        foreach ($line in $stdin) { $p.StandardInput.WriteLine($line) }
        $p.StandardInput.Close()
        $out = $p.StandardOutput.ReadToEndAsync()
        $err = $p.StandardError.ReadToEndAsync()
        if (-not $p.WaitForExit(180000)) { $p.Kill(); throw 'GatewaySetup did not finish in 3 minutes' }
        $p.WaitForExit()
        $calls = @()
        if (Test-Path -LiteralPath $stubLog) { $calls = @([IO.File]::ReadAllLines($stubLog) | Where-Object { $_.Trim() }) }
        return [pscustomobject]@{ code = $p.ExitCode; out = ($out.Result + $err.Result); data = $data; calls = $calls }
    }
    finally {
        foreach ($k in $extraEnv.Keys) { [Environment]::SetEnvironmentVariable($k, $null) }
    }
}

function Get-Calls($run, [string]$pattern) { return @($run.calls | Where-Object { $_ -match $pattern }) }
function Get-ImportCalls($run) { return @(Get-Calls $run '^prro-webcheck-import ') }
# The gateway's add-operator, not its --help probe.
function Get-AddOperatorCalls($run) { return @(Get-Calls $run '\badd-operator\b' | Where-Object { $_ -notmatch '--help' }) }
function Show-Output($run) { Write-Host ('    | ' + (($run.out -split "`r?`n") -join "`n    | ")) }
# The body of one prro.toml table: from its "[name]" line to the next table header (or the end).
function Get-TomlSection([string]$text, [string]$name) {
    $m = [regex]::Match($text, '(?ms)^\[' + [regex]::Escape($name) + '\]$(.*?)(?=^\[|\z)')
    if ($m.Success) { return $m.Groups[1].Value }
    return ''
}
$autoCodesLines = @('auto_replenish_codes = true', 'auto_replenish_min_free = 50', 'auto_replenish_batch = 500')
$commandUrlLine = 'command_url = "http://fs.tax.gov.ua:8609/fs/cmd"'
function Test-AutoCodes([string]$toml) {
    $section = Get-TomlSection $toml 'offline'
    foreach ($line in $autoCodesLines) { if ($section -notmatch ('(?m)^' + [regex]::Escape($line) + '$')) { return $false } }
    return ([regex]::Matches($toml, '(?m)^auto_replenish_').Count -eq 3)
}
function Test-CommandUrl([string]$toml) {
    return ((Get-TomlSection $toml 'supervisor.dps') -match ('(?m)^' + [regex]::Escape($commandUrlLine) + '$') -and [regex]::Matches($toml, '(?m)^command_url\b').Count -eq 1)
}
function Test-AdminUi([string]$toml, [int]$port) {
    $section = Get-TomlSection $toml 'admin_ui'
    return ($section -match '(?m)^enabled = true$' -and $section -match ('(?m)^listen = "127\.0\.0\.1:' + $port + '"$') -and $section -notmatch '(?m)^enabled = false')
}
# [telemetry] / [updates] as the kit writes them: $telemetryUrl / $manifestUrl '' = no such section.
$testKey = 'pek_kit_test_only_0001'
$defaultTelemetryUrl = 'https://telemetry.omela.pp.ua'
$defaultManifestUrl = 'https://updates.omela.pp.ua/gateway/windows-x64/manifest.json'
# A new gateway (GatewayInstall) updates from the stable channel of the build it was given.
$stableManifestUrl = 'https://updates.omela.pp.ua/channels/stable/x86_64-pc-windows-gnu/manifest.json'
function Test-SiteSections([string]$toml, [string]$telemetryUrl, [string]$key, [string]$manifestUrl, [string]$enabled = 'false') {
    $telemetry = Get-TomlSection $toml 'telemetry'
    $updates = Get-TomlSection $toml 'updates'
    if ($telemetryUrl) { $ok = $telemetry -match ('(?m)^url = "' + [regex]::Escape($telemetryUrl) + '"$') }
    else { $ok = -not ($toml -match '(?m)^\[telemetry\]') }
    if ($key) { $ok = $ok -and $telemetry -match ('(?m)^enrollment_key = "' + [regex]::Escape($key) + '"$') }
    else { $ok = $ok -and $toml -notmatch 'enrollment_key' }
    if ($manifestUrl) { $ok = $ok -and $updates -match "(?m)^enabled = $enabled$" -and [regex]::Matches($updates, '(?m)^enabled\b').Count -eq 1 -and $updates -match ('(?m)^manifest_url = "' + [regex]::Escape($manifestUrl) + '"$') }
    else { $ok = $ok -and -not ($toml -match '(?m)^\[updates\]') }
    return [bool]$ok
}
# Hold loopback ports the way another program would (a port that cannot be bound is already held).
function Start-Holding([int[]]$ports) {
    $held = @()
    foreach ($port in $ports) {
        $listener = New-Object System.Net.Sockets.TcpListener ([Net.IPAddress]::Loopback, $port)
        try { $listener.Start(); $held += $listener } catch { }
    }
    return , $held
}
function Stop-Holding($held) { foreach ($listener in @($held)) { try { $listener.Stop() } catch { } } }

# A gateway that is running but not serving yet: every request on the port is answered
# `503` with the given error code (GATEWAY_STARTING / GATEWAY_UPDATING), from another runspace
# while this one waits for the kit's child process.
function Start-NotYetGateway([int]$port, [string]$code) {
    $listener = New-Object System.Net.Sockets.TcpListener ([Net.IPAddress]::Loopback, $port)
    $listener.Start()
    $ps = [powershell]::Create()
    [void]$ps.AddScript({
        param($listener, $code)
        $body = [Text.Encoding]::UTF8.GetBytes('{"ok":false,"error_code":"' + $code + '"}')
        $head = [Text.Encoding]::ASCII.GetBytes("HTTP/1.1 503 Service Unavailable`r`nContent-Type: application/json`r`nContent-Length: $($body.Length)`r`nConnection: close`r`n`r`n")
        while ($true) {
            try { $client = $listener.AcceptTcpClient() } catch { break }
            try {
                $stream = $client.GetStream()
                $buffer = New-Object byte[] 4096
                [void]$stream.Read($buffer, 0, $buffer.Length)
                $stream.Write($head, 0, $head.Length)
                $stream.Write($body, 0, $body.Length)
                $stream.Flush()
                Start-Sleep -Milliseconds 100
            }
            catch { }
            finally { $client.Close() }
        }
    }).AddArgument($listener).AddArgument($code)
    return [pscustomobject]@{ listener = $listener; ps = $ps; handle = $ps.BeginInvoke() }
}
function Stop-NotYetGateway($gateway) {
    try { $gateway.listener.Stop() } catch { }
    try { [void]$gateway.ps.EndInvoke($gateway.handle) } catch { }
    $gateway.ps.Dispose()
}

try {
    # ---- the guard, the INI reader, the parsers (in this process) ---------------------------
    . (Join-Path $kit 'rig-mapping.ps1')
    . (Join-Path $kit 'rig-webcheck.ps1')

    Write-Host 'The kit scripts parse'
    foreach ($name in @('rehearsal.ps1', 'rig-mapping.ps1', 'rig-webcheck.ps1', 'rig-trust.ps1', 'rig-mode.ps1', 'setup.ps1', 'mapping.ps1')) {
        $tokens = $null
        $errors = $null
        [void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path $kit $name), [ref]$tokens, [ref]$errors)
        Check "$name has no parse errors" (@($errors).Count -eq 0) (@($errors) -join '; ')
    }

    Write-Host 'Guard: only settings.ini, ospus.ini, Logo\ChekFooterSection.ini under the WebCheck folder'
    $allowed = @('settings.ini', 'SETTINGS.INI', 'ospus.ini', 'Logo\ChekFooterSection.ini', 'Logo/ChekFooterSection.ini',
        'DB\..\settings.ini', (Join-Path $fakeWebCheck 'settings.ini'))
    foreach ($name in $allowed) {
        $ok = $true
        try { [void](Resolve-WebCheckFile $fakeWebCheck $name) } catch { $ok = $false }
        Check "allows $name" $ok
    }
    $refused = @('DB\x', 'Keys\x', 'Lic\x', 'Backup\x', 'DB\4000000001.db', 'db\X', 'DB', 'Keys', '.\Backup\x', '..\x',
        '..\WebCheck\DB\x', 'Logo\..\Keys\x', 'settings.ini\..\Lic\x', 'Logo\..\..\WebCheck\Backup\x', 'Logo',
        'Logo\other.ini', 'settings.ini:secret', 'settings.ini::$DATA', 'settings.bak', '', ' ',
        (Join-Path $fakeWebCheck 'DB\x'), (Join-Path $fakeWebCheck 'Keys\x'), ('\\?\' + (Join-Path $fakeWebCheck 'DB\x')),
        (Join-Path $env:windir 'win.ini'))
    foreach ($name in $refused) {
        $threw = $false
        try { [void](Resolve-WebCheckFile $fakeWebCheck $name) } catch { $threw = $true }
        Check "refuses '$name'" $threw
    }
    $threw = $false
    try { [void](Read-WebCheckIni $fakeWebCheck 'DB\4000000001.db') } catch { $threw = $true }
    Check 'reading goes through the guard (DB\4000000001.db refused by the reader)' $threw

    Write-Host 'settings.ini (cp1251)'
    $ini = Read-WebCheckIni $fakeWebCheck 'settings.ini'
    Check 'a Cyrillic value is decoded as cp1251' ($ini['Main']['Name'] -ceq $shopName) "got [$($ini['Main']['Name'])]"
    Check 'sections and keys are case-insensitive' ($ini['fns']['1'] -eq '4000000001' -and $ini['f1']['tin'] -eq '1234567890')
    Check 'a value named *pass* is not read' (-not $ini['F1'].ContainsKey('KeyPassword'))
    $wc = Get-WebCheckRegisters $fakeWebCheck
    Check 'no problem reading the fake WebCheck' (-not $wc.problem) $wc.problem
    Check 'three registers, in [Fns] order' ((@($wc.registers | ForEach-Object { $_.fn }) -join ',') -eq '4000000001,4000000002,4000000003')
    Check 'FiscalMode 1 = production, 0 = test' ((@($wc.registers | ForEach-Object { $_.production }) -join ',') -eq 'True,False,True')
    Check 'TIN per register' ((@($wc.registers | ForEach-Object { $_.tin }) -join ',') -eq '1234567890,87654321,1122334455')
    Check 'PrinterWidth per register' ((@($wc.registers | ForEach-Object { $_.printer_width }) -join ',') -eq '80,57,')
    $codes = Get-WebCheckOfflineCodes $wc.registers[0]
    Check 'OfflineMin / OfflineMax of the first register' ($null -ne $codes -and $codes.min -eq 50 -and $codes.max -eq 500)
    Check 'no offline codes when WebCheck has none' ($null -eq (Get-WebCheckOfflineCodes $wc.registers[2]))
    Check 'no offline codes when min > max' ($null -eq (Get-WebCheckOfflineCodes ([pscustomobject]@{ offline_min = '9'; offline_max = '3' })))
    $missing = Get-WebCheckRegisters $noWebCheck
    Check 'no WebCheck folder: a plain problem, no registers' ($missing.problem -and @($missing.registers).Count -eq 0)

    Write-Host 'ospus.ini: nothing named *pass*'
    $ospus = Read-WebCheckIni $fakeWebCheck 'ospus.ini'
    Check 'no key containing pass survives' (@($ospus['OSPUS'].Keys | Where-Object { $_ -match 'pass' }).Count -eq 0) (@($ospus['OSPUS'].Keys) -join ',')
    Check 'the other values are there' ($ospus['OSPUS']['Other'] -eq 'ok' -and $ospus['OSPUS']['Server'] -eq 'acsk.example.invalid')
    Check 'the footer file is readable through the guard' ((Read-WebCheckIni $fakeWebCheck 'Logo\ChekFooterSection.ini')['Footer']['Line1'] -eq 'Thanks')

    Write-Host 'Tax numbers on screen: last 4 digits'
    Check '1234567890 -> ****7890' ((Format-TaxNumber '1234567890') -eq '****7890')
    Check 'a short number is fully hidden' ((Format-TaxNumber '123') -eq '****')
    Check 'an empty number shows no digits' ((Format-TaxNumber '') -notmatch '\d')

    Write-Host 'The gateway register is never a WebCheck register'
    $p = @(Test-GatewayRegisterNotWebCheck $wc.registers '4000000001')
    Check 'a production WebCheck register is refused, saying production' ($p.Count -eq 1 -and $p[0].Contains($productionText)) ($p -join ' ')
    Check 'a test WebCheck register is refused too' (@(Test-GatewayRegisterNotWebCheck $wc.registers '4000000002').Count -eq 1)
    Check 'our own test register is fine' (@(Test-GatewayRegisterNotWebCheck $wc.registers '4000000101').Count -eq 0)

    Write-Host 'The answers file'
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101" }, { "webcheck_fn": "4000000002", "gateway_fn": "4000000102", "tax_number": "12345678", "port": 18090 } ] }'
    $a = Read-GatewayAnswers $answersFile 18080
    Check 'two registers, no problems' (@($a.registers).Count -eq 2 -and @($a.problems).Count -eq 0) (@($a.problems) -join '; ')
    Check 'default port 18080, given port kept' ($a.registers[0].port -eq 18080 -and $a.registers[1].port -eq 18090)
    $plan = New-PlanRegister $wc $a.registers[0].webcheck_fn $a.registers[0].gateway_fn $a.registers[0].tax_number $a.registers[0].port
    Check 'no tax_number -> the TIN of the mirrored register in WebCheck' ($plan.tax_number -eq '1234567890' -and $plan.tax_from_webcheck)
    Check 'offline codes come with the mirrored register' ($null -ne $plan.offline -and $plan.offline.max -eq 500)
    $plan2 = New-PlanRegister $wc $a.registers[1].webcheck_fn $a.registers[1].gateway_fn $a.registers[1].tax_number $a.registers[1].port
    Check 'a given tax_number is kept' ($plan2.tax_number -eq '12345678' -and -not $plan2.tax_from_webcheck)
    Write-Answers '{ "schema_version": 1, "registers": [ { "gateway_fn": "4000000101" } ] }'
    Check 'webcheck_fn is required (nothing is chosen by default)' (@((Read-GatewayAnswers $answersFile).problems).Count -eq 1)
    Write-Answers '{ "schema_version": 2, "registers": [] }'
    Check 'schema_version must be 1' (@((Read-GatewayAnswers $answersFile).problems).Count -eq 1)
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "123" } ] }'
    Check 'a malformed gateway_fn is a problem' (@((Read-GatewayAnswers $answersFile).problems).Count -eq 1)
    Write-Answers 'this is not json'
    Check 'not JSON is a problem, not a crash' (@((Read-GatewayAnswers $answersFile).problems).Count -eq 1)
    Write-Answers '{ "schema_version": 1, "registers": [] }'
    $empty = Read-GatewayAnswers $answersFile
    Check 'an empty list = nothing chosen, no problem' (@($empty.registers).Count -eq 0 -and @($empty.problems).Count -eq 0)
    Remove-Answers

    Write-Host 'Each register once on one gateway (rig-mapping.ps1)'
    $row = { param($w, $g, $p) [pscustomobject]@{ webcheck = $w; gateway = $g; port = $p } }
    Check 'two different registers on two ports: fine' (@(Test-RegisterUniqueness @((& $row '4000000001' '4000000101' 18080), (& $row '4000000002' '4000000102' 18081))).Count -eq 0)
    $u = @(Test-RegisterUniqueness @((& $row '4000000001' '4000000101' 18080), (& $row '4000000001' '4000000102' 18081)))
    Check 'rule 1: the same WebCheck register twice' ($u.Count -eq 1 -and $u[0].Contains("WebCheck 4000000001 $twiceText")) ($u -join ' / ')
    $u = @(Test-RegisterUniqueness @((& $row '4000000001' '4000000101' 18080), (& $row '4000000002' '4000000101' 18081)))
    Check 'rule 2: two WebCheck registers on one gateway register, both named' ($u.Count -eq 1 -and $u[0].Contains($twoWebCheckText) -and $u[0].Contains('(4000000001, 4000000002)') -and $u[0].Contains('4000000101')) ($u -join ' / ')
    $u = @(Test-RegisterUniqueness @((& $row '4000000001' '4000000101' 18080), (& $row '4000000001' '4000000101' 18080)))
    Check 'rule 3: the same gateway register twice in another way (the row repeated)' (@($u | Where-Object { $_.Contains("4000000101 $twiceText") }).Count -eq 1) ($u -join ' / ')
    $u = @(Test-RegisterUniqueness @((& $row '4000000001' '4000000101' 18080), (& $row '4000000002' '4000000102' 18080)))
    Check 'rule 4: two gateway registers on one port, both named' ($u.Count -eq 1 -and $u[0].StartsWith("$portText 18080") -and $u[0].Contains('4000000101, 4000000102')) ($u -join ' / ')
    $u = @(Test-RegistersAgainstRecorded @((& $row '4000000002' '4000000101' 18080)) @((& $row '4000000001' '4000000101' 18080)))
    Check 'rule 5: a gateway register already set up under another WebCheck register' ($u.Count -eq 1 -and $u[0].Contains($alreadyText) -and $u[0].Contains('4000000001') -and $u[0].Contains('4000000002')) ($u -join ' / ')
    $mine = @((& $row '4000000001' '4000000101' 18080), (& $row '4000000002' '4000000102' 18081))
    $again = @((& $row '4000000002' '4000000102' 18081), (& $row '4000000001' '4000000101' 18080))
    Check 'an identical re-run is not a duplicate (in any order)' ((Test-SameRegisters $again $mine) -and @(Test-RegistersAgainstRecorded $again $mine).Count -eq 0)
    Check 'a different port is not identical' (-not (Test-SameRegisters @((& $row '4000000001' '4000000101' 18090)) @((& $row '4000000001' '4000000101' 18080))))
    $saved = @(Test-RigMapping ([pscustomobject]@{ registers = @((& $row '4000000001' '4000000101' 18080), (& $row '4000000002' '4000000101' 18081)); cashiers = @(); pay_forms = @() }))
    Check 'the mapping window refuses on save with the same rule' (@($saved | Where-Object { $_.Contains($twoWebCheckText) }).Count -eq 1) ($saved -join ' / ')

    Write-Host 'The summary'
    $setup = [pscustomobject]@{ source = 'test'; registers = @($plan); cashier_mode = 'import'; cashier_reason = ''; writes = @('X:\prro.toml') }
    $plan.preview = @('Test Cashier One, tax ****0001')
    $text = (@(Get-GatewaySetupSummary $wc $setup) -join "`n")
    Check 'shows the masked tax number' ($text.Contains('****7890'))
    Check 'never a full tax number' (-not ($text.Contains('1234567890') -or $text.Contains('87654321') -or $text.Contains('1122334455')))
    $split = $text.IndexOf($notChosenText)
    Check 'the not-chosen registers are listed apart ("ne obrani - ne chipaiemo")' ($split -gt 0 -and $text.IndexOf('4000000002') -gt $split -and $text.IndexOf('4000000003') -gt $split -and $text.IndexOf('4000000001') -lt $split)
    Check 'says cashiers and keys come from WebCheck, passwords not shown' ($text.Contains($cashiersText) -and $text.Contains($noPasswordsText))
    Check 'says the offline codes are asked for automatically (auto_replenish_codes = true)' ($text.Contains('auto_replenish_codes = true'))
    $setup | Add-Member -NotePropertyName admin_port -NotePropertyValue 8444
    $text = (@(Get-GatewaySetupSummary $wc $setup) -join "`n")
    Check 'names the admin page http://127.0.0.1:<port>/ and the factory PIN 2101' ($text.Contains('http://127.0.0.1:8444/') -and $text.Contains('2101'))

    Write-Host 'The admin page''s port: 8443, else the next free one up to 8452, else none'
    Check 'chooser: all free -> 8443' ((Select-AdminPort @() { param($p) $true }) -eq 8443)
    Check 'chooser: 8443 taken -> 8444' ((Select-AdminPort @() { param($p) $p -ne 8443 }) -eq 8444)
    Check 'chooser: 8443-8451 taken -> 8452' ((Select-AdminPort @() { param($p) $p -eq 8452 }) -eq 8452)
    Check 'chooser: all ten taken -> 0 (set-up refuses)' ((Select-AdminPort @() { param($p) $false }) -eq 0)
    Check 'chooser: never a register''s own port' ((Select-AdminPort @(8443) { param($p) $true }) -eq 8444)
    $probe = New-Object System.Net.Sockets.TcpListener ([Net.IPAddress]::Loopback, 0)
    $probe.Start()
    $busy = $probe.LocalEndpoint.Port
    Check 'a port held on 127.0.0.1 is not free' (-not (Test-LoopbackPortFree $busy))
    $probe.Stop()
    Check 'released, the same port is free again' (Test-LoopbackPortFree $busy)

    Write-Host 'Listener ports must be free (never moved: the cash-register software calls them)'
    $listenerRow = [pscustomobject]@{ webcheck = '4000000001'; gateway = '4000000101'; port = 18760 }
    $b = @(Get-BusyListenerPorts @($listenerRow) { param($p) $p -ne 18760 })
    Check 'a busy listener port is named with its register' ($b.Count -eq 1 -and $b[0].Contains('18760') -and $b[0].Contains('4000000101')) ($b -join ' / ')
    Check 'a free listener port passes' (@(Get-BusyListenerPorts @($listenerRow) { param($p) $true }).Count -eq 0)

    Write-Host 'Telemetry and update addresses: answers, defaults, refusals; the collector key is never shown'
    $siteAnswers = '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101" } ]'
    $s = (Get-SiteSettings $null)
    Check 'no answers: the default collector and update addresses, no key' ($s.telemetry_url -eq $defaultTelemetryUrl -and $s.manifest_url -eq $defaultManifestUrl -and $s.enrollment_key -eq '' -and @($s.problems).Count -eq 0)
    Write-Answers ($siteAnswers + ', "telemetry_url": "", "updates_manifest_url": "" }')
    $s = (Read-GatewayAnswers $answersFile).site
    Check 'empty-string answers: no address (the sections are not written)' ($s.telemetry_url -eq '' -and $s.manifest_url -eq '' -and @($s.problems).Count -eq 0)
    Write-Answers ($siteAnswers + ', "telemetry_enrollment_key": "bad key!x" }')
    $p = @((Read-GatewayAnswers $answersFile).problems)
    Check 'a key with other characters is a problem naming the answer, not the value' ($p.Count -eq 1 -and $p[0].Contains('telemetry_enrollment_key') -and -not $p[0].Contains('bad key!x')) ($p -join ' / ')
    Write-Answers ($siteAnswers + ', "telemetry_url": "http://telemetry.example.invalid", "updates_manifest_url": "ftp://updates.example.invalid/m.json" }')
    $p = @((Read-GatewayAnswers $answersFile).problems)
    Check 'addresses not https:// are problems naming each answer' ($p.Count -eq 2 -and $p[0].Contains('telemetry_url') -and $p[1].Contains('updates_manifest_url')) ($p -join ' / ')
    Write-Answers ($siteAnswers + ', "telemetry_enrollment_key": ' + $testKey + ' }')
    $p = @((Read-GatewayAnswers $answersFile).problems)
    Check 'an answers file that is not JSON and holds a key: the parse error does not repeat it' ($p.Count -eq 1 -and -not $p[0].Contains($testKey)) ($p -join ' / ')
    Write-Answers ($siteAnswers + ', "telemetry_consent": 1 }')
    $a = Read-GatewayAnswers $answersFile
    Check 'telemetry_consent 1 is read; no answer = 0' ($a.site.consent -eq 1 -and @($a.problems).Count -eq 0 -and (Get-SiteSettings $null).consent -eq 0)
    Write-Answers ($siteAnswers + ', "telemetry_consent": 3 }')
    Check 'telemetry_consent other than 0, 1, 2 is a problem' (@((Read-GatewayAnswers $answersFile).problems).Count -eq 1)
    Write-Answers ($siteAnswers + ', "telemetry_url": "", "telemetry_consent": 1 }')
    Check 'telemetry_consent 1 without a collector address is a problem' (@((Read-GatewayAnswers $answersFile).problems).Count -eq 1)
    $example = Read-GatewayAnswers (Join-Path $source 'gateway-answers.example.json')
    Check 'the example answers file reads without problems; its key placeholder is not taken as a key' (@($example.problems).Count -eq 0 -and $example.site.enrollment_key -eq '') (@($example.problems) -join ' / ')
    Remove-Answers
    $setup = [pscustomobject]@{ source = 'test'; registers = @($plan); cashier_mode = 'import'; cashier_reason = ''; writes = @('X:\prro.toml'); site = [pscustomobject]@{ telemetry_url = $defaultTelemetryUrl; enrollment_key = $testKey; manifest_url = $defaultManifestUrl } }
    $text = (@(Get-GatewaySetupSummary $wc $setup) -join "`n")
    Check 'summary: both addresses, updates OFF, a key is set - and never the key' ($text.Contains($defaultTelemetryUrl) -and $text.Contains($defaultManifestUrl) -and $text.Contains('enabled = false') -and $text.Contains('enrollment_key') -and -not $text.Contains($testKey))

    # ---- GatewaySetup end to end (child processes) -------------------------------------------
    $previewDirsBefore = Get-PreviewDirs

    Write-Host 'Answers file, one of three registers chosen, -DryRun'
    Write-Answers $oneChosen
    $run = Invoke-Setup '-DryRun'
    Check 'exits 0' ($run.code -eq 0) "exit=$($run.code)"
    Check '-DryRun writes nothing' (-not (Test-Path -LiteralPath $run.data))
    $imports = @(Get-ImportCalls $run)
    Check 'the import is called exactly once (the dry run), for the chosen register' ($imports.Count -eq 1 -and $imports[0] -match '--dry-run' -and $imports[0] -match '--webcheck-fn 4000000001\b' -and $imports[0] -match '--fn 4000000101\b') ($imports -join ' | ')
    Check 'no call ever names a register that was not chosen' (@($run.calls | Where-Object { $_ -match '4000000002|4000000003' }).Count -eq 0)
    Check 'nothing asks for a cashier or a password' (@(Get-AddOperatorCalls $run).Count -eq 0)
    Check 'the probe asked the gateway for add-operator --outcome-codes, once' (@(Get-Calls $run 'add-operator --help').Count -eq 1)
    Check 'the import program is told where the gateway program is' ($imports.Count -eq 1 -and $imports[0].Contains('--gateway ') -and $imports[0].Contains($stub))
    Check 'the summary masks the tax number' ($run.out.Contains('****7890') -and -not $run.out.Contains('1234567890') -and -not $run.out.Contains('1122334455'))
    Check 'the summary separates the not-chosen registers' ($run.out.Contains($notChosenText))
    Check 'the summary says where the cashiers come from' ($run.out.Contains($cashiersText) -and $run.out.Contains($noPasswordsText))
    Check 'the summary shows the gateway''s preview of the cashiers' ($run.out.Contains('Test Cashier One'))
    Check 'the summary shows the register-numbers check passed' ($run.out.Contains((Cyr '041d 043e 043c 0435 0440 0438 0020 043a 0430 0441')) -and $run.out.Contains('- ok.'))
    if ($run.code -ne 0) { Show-Output $run }

    Write-Host 'Answers file, -Yes: the real setup'
    # Is 127.0.0.1:8443 free on this PC? (Another program - a gateway already running here - may hold it.)
    $probeHeld = Start-Holding @(8443)
    $free8443 = (@($probeHeld).Count -eq 1)
    Stop-Holding $probeHeld
    $run = Invoke-Setup '-Yes'
    Check 'exits 0' ($run.code -eq 0) "exit=$($run.code)"
    $toml = Join-Path $run.data 'gateway\prro.toml'
    Check 'prro.toml written' (Test-Path -LiteralPath $toml)
    if (Test-Path -LiteralPath $toml) {
        $tomlText = [IO.File]::ReadAllText($toml)
        Check 'prro.toml: the test register on its port, the demo DPS, [supervisor] where add-register finds it' ($tomlText.Contains('fn = "4000000101"') -and $tomlText.Contains('port = 18080') -and $tomlText.Contains('endpoint = "https://cabinet.tax.gov.ua:9443"') -and $tomlText.Contains("`n[supervisor]`n"))
        Check 'prro.toml: no WebCheck register in it' (-not ($tomlText -match '400000000[123]'))
        Check 'prro.toml: [offline] asks for offline codes by itself (auto_replenish_codes = true, min_free 50, batch 500), nowhere else' (Test-AutoCodes $tomlText)
        Check 'prro.toml: command_url (the command API) under [supervisor.dps] and nowhere else; [supervisor] still where add-register finds it' ((Test-CommandUrl $tomlText) -and $tomlText.Contains("`n[supervisor]`n"))
        if ($free8443) { Check 'prro.toml: [admin_ui] enabled = true on 127.0.0.1:8443 (8443 is free here)' (Test-AdminUi $tomlText 8443) (Get-TomlSection $tomlText 'admin_ui') }
        else { Check 'prro.toml: [admin_ui] enabled = true on the next free port, not 8443 (another program holds 8443 here)' (@(8444..8452 | Where-Object { Test-AdminUi $tomlText $_ }).Count -eq 1) (Get-TomlSection $tomlText 'admin_ui') }
        Check 'prro.toml: by default [telemetry] url = the collector, no enrollment_key; [updates] enabled = false, manifest_url = the update site' (Test-SiteSections $tomlText $defaultTelemetryUrl '' $defaultManifestUrl) ((Get-TomlSection $tomlText 'telemetry') + (Get-TomlSection $tomlText 'updates'))
        $adminWritten = if ($tomlText -match '(?m)^listen = "127\.0\.0\.1:(\d+)"$') { $Matches[1] } else { 'none' }
        Check "the summary names the admin page as written (http://127.0.0.1:$adminWritten/) and the factory PIN 2101" ($run.out.Contains("http://127.0.0.1:$adminWritten/") -and $run.out.Contains('2101'))
    }
    $settingsFile = Join-Path $run.data 'rehearsal.settings.json'
    Check 'rehearsal.settings.json written' (Test-Path -LiteralPath $settingsFile)
    if (Test-Path -LiteralPath $settingsFile) {
        $mapping = Get-RigMapping ([IO.File]::ReadAllText($settingsFile) | ConvertFrom-Json)
        Check 'the mapping is pre-filled: WebCheck 4000000001 -> gateway 4000000101 on 18080' ((@($mapping.registers | ForEach-Object { "$($_.webcheck)=$($_.gateway)@$($_.port)" }) -join ',') -eq '4000000001=4000000101@18080')
        Check 'no cashier rows needed (the imported cashiers keep their numbers)' (@($mapping.cashiers).Count -eq 0)
        Check 'the mirror arguments follow' ((@(Get-MirrorMapArguments $mapping) -join ' ') -eq '--gateway http://127.0.0.1:18080 --fn-map 4000000001=4000000101')
    }
    $addFn = @(Get-Calls $run '\badd-fn\b')
    Check 'add-fn: test mode, tax number from WebCheck, offline codes from WebCheck' ($addFn.Count -ge 1 -and $addFn[-1] -match '--fn 4000000101 --tax-number 1234567890 --fiscal-mode test --min-offline-codes 50 --max-offline-codes 500')
    Check 'add-fn: every call names the header (the gateway adds no register without one)' (@($addFn | Where-Object { $_ -match '--org-name "[^"]+" --point-name \S+ --org-address "[^"]+"' }).Count -eq $addFn.Count) ($addFn -join ' | ')
    $imports = @(Get-ImportCalls $run)
    $real =@($imports | Where-Object { $_ -notmatch '--dry-run' })
    Check 'the real import: exactly once, the chosen register only' ($real.Count -eq 1 -and $real[0] -match '--config prro.toml --fn 4000000101 ' -and $real[0] -match '--webcheck-fn 4000000001\b') ($imports -join ' | ')
    Check 'the dry run before it: exactly once' (@($imports | Where-Object { $_ -match '--dry-run' }).Count -eq 1)
    Check 'no call names a register that was not chosen' (@($run.calls | Where-Object { $_ -match '4000000002|4000000003' }).Count -eq 0)
    Check 'no add-operator (no password asked)' (@(Get-AddOperatorCalls $run).Count -eq 0)
    $order = @($run.calls | ForEach-Object { if ($_ -match '^migrate') { 'migrate' } elseif ($_ -match 'add-fn') { 'add-fn' } elseif ($_ -match '^prro-webcheck-import .*--dry-run') { 'dry' } elseif ($_ -match '^prro-webcheck-import ') { 'import' } })
    Check 'order: probe, preview (migrate, add-fn, dry run), then migrate, add-fn, import' (($order -join ',') -eq 'migrate,add-fn,dry,migrate,add-fn,import') ($order -join ',')
    if ($run.code -ne 0) { Show-Output $run }

    Write-Host 'Confirmation'
    $run = Invoke-Setup '' @('n')
    Check 'answer n: cancelled, exit 1' ($run.code -eq 1) "exit=$($run.code)"
    Check 'answer n: nothing written' (-not (Test-Path -LiteralPath $run.data))
    Check 'answer n: no real import' (@(Get-ImportCalls $run | Where-Object { $_ -notmatch '--dry-run' }).Count -eq 0)
    $run = Invoke-Setup '' @('Y')
    Check 'answer Y: set up' ($run.code -eq 0 -and (Test-Path -LiteralPath (Join-Path $run.data 'gateway\prro.toml'))) "exit=$($run.code)"

    Write-Host 'Refusals: the gateway register named in the answers file is a WebCheck register'
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000003" } ] }'
    $run = Invoke-Setup '-Yes'
    Check 'a PRODUCTION WebCheck register as the gateway''s own: refused' ($run.code -ne 0 -and $run.out.Contains('4000000003') -and $run.out.Contains($productionText)) "exit=$($run.code)"
    Check 'refused: nothing written, the gateway never called' (-not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0)
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000002" } ] }'
    $run = Invoke-Setup '-Yes'
    Check 'a TEST WebCheck register as the gateway''s own: refused too' ($run.code -ne 0 -and -not (Test-Path -LiteralPath $run.data)) "exit=$($run.code)"

    Write-Host 'Nothing chosen'
    Write-Answers '{ "schema_version": 1, "registers": [] }'
    $run = Invoke-Setup '-Yes'
    Check 'answers file with no registers: exit 0, no writes, no calls' ($run.code -eq 0 -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0 -and $run.out.Contains($nothingChangesText)) "exit=$($run.code)"
    Remove-Answers
    $run = Invoke-Setup '-Yes' @('')
    Check 'no answers file, Enter at the choice: exit 0, no writes, no calls' ($run.code -eq 0 -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0 -and $run.out.Contains($nothingChangesText)) "exit=$($run.code)"

    Write-Host 'Each register once: the answers file, refused before any write or gateway call'
    $cases = @(
        @('rule 1: WebCheck register twice', '[ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101" }, { "webcheck_fn": "4000000001", "gateway_fn": "4000000102" } ]', "WebCheck 4000000001 $twiceText"),
        @('rule 2: two WebCheck registers on one gateway register', '[ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101" }, { "webcheck_fn": "4000000002", "gateway_fn": "4000000101" } ]', "$twoWebCheckText (4000000001, 4000000002)"),
        @('rule 3: the same gateway register twice', '[ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101" }, { "webcheck_fn": "4000000001", "gateway_fn": "4000000101" } ]', "4000000101 $twiceText"),
        @('rule 4: one port for two gateway registers', '[ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101", "port": 18740 }, { "webcheck_fn": "4000000002", "gateway_fn": "4000000102", "port": 18740 } ]', "$portText 18740")
    )
    foreach ($case in $cases) {
        Write-Answers ('{ "schema_version": 1, "registers": ' + $case[1] + ' }')
        $run = Invoke-Setup '-Yes'
        Check "$($case[0]): refused, naming the numbers; nothing written, no call" ($run.code -ne 0 -and $run.out.Contains($case[2]) -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
    }
    Remove-Answers

    Write-Host 'Each register once: the interactive choice'
    $run = Invoke-Setup '-Yes' @('1 1', '')
    Check 'rule 1: the same register picked twice is refused and asked again' ($run.code -eq 0 -and $run.out.Contains("WebCheck 4000000001 $twiceText") -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
    $run = Invoke-Setup '-Yes' @('1 2', '4000000101', '', '4000000101', '')
    Check 'rule 2: two chosen registers given one gateway register: refused, nothing written, no call' ($run.code -ne 0 -and $run.out.Contains("$twoWebCheckText (4000000001, 4000000002)") -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"

    Write-Host 'Each register once: against what this gateway already has'
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101", "port": 18741 } ] }'
    $run = Invoke-Setup '-Yes'
    $setUp = $run.data
    Check 'a gateway set up (4000000001 -> 4000000101 on 18741)' ($run.code -eq 0) "exit=$($run.code)"
    $settingsBefore = [IO.File]::ReadAllText((Join-Path $setUp 'rehearsal.settings.json'))
    $tomlBefore = [IO.File]::ReadAllText((Join-Path $setUp 'gateway\prro.toml'))
    $run = Invoke-Setup '-Yes' @() @{} 'GatewaySetup' $setUp
    Check 'an identical re-run is not a duplicate: exit 0, "nothing changes", no gateway call' ($run.code -eq 0 -and $run.out.Contains($unchangedText) -and $run.calls.Count -eq 0) "exit=$($run.code)"
    Check 'an identical re-run changes no file' ([IO.File]::ReadAllText((Join-Path $setUp 'rehearsal.settings.json')) -eq $settingsBefore -and [IO.File]::ReadAllText((Join-Path $setUp 'gateway\prro.toml')) -eq $tomlBefore)
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000002", "gateway_fn": "4000000101", "port": 18741 } ] }'
    $run = Invoke-Setup '-Yes' @() @{} 'GatewaySetup' $setUp
    Check 'rule 5: the gateway register already set up under another WebCheck register: refused, naming both' ($run.code -ne 0 -and $run.out.Contains($alreadyText) -and $run.out.Contains('4000000001') -and $run.out.Contains('4000000002') -and $run.calls.Count -eq 0) "exit=$($run.code)"
    Check 'rule 5: nothing changed' ([IO.File]::ReadAllText((Join-Path $setUp 'rehearsal.settings.json')) -eq $settingsBefore)
    Remove-Answers

    Write-Host 'Each register once: gateway-add-register against what is set up'
    $addCases = @(
        @('rule 5: the gateway register under another WebCheck register', '-GatewayFn 4000000101 -WebCheckFn 4000000002 -TaxNumber 12345678 -SkipOperator', $alreadyText),
        @('rule 1: a WebCheck register already mirrored', '-GatewayFn 4000000102 -WebCheckFn 4000000001 -TaxNumber 12345678 -SkipOperator', "WebCheck 4000000001 $twiceText"),
        @('rule 4: the port already taken', '-GatewayFn 4000000102 -WebCheckFn 4000000002 -TaxNumber 12345678 -Port 18741 -SkipOperator', "$portText 18741")
    )
    foreach ($case in $addCases) {
        $run = Invoke-Setup $case[1] @() @{} 'GatewayAddRegister' $setUp
        Check "add-register $($case[0]): refused, no call, nothing changed" ($run.code -ne 0 -and $run.out.Contains($case[2]) -and $run.calls.Count -eq 0 -and [IO.File]::ReadAllText((Join-Path $setUp 'rehearsal.settings.json')) -eq $settingsBefore) "exit=$($run.code)"
    }
    $run = Invoke-Setup '-GatewayFn 4000000101 -WebCheckFn 4000000001 -TaxNumber 12345678 -SkipOperator' @() @{} 'GatewayAddRegister' $setUp
    Check 'add-register the same pair again: exit 0, nothing changes, no call' ($run.code -eq 0 -and $run.out.Contains($unchangedText) -and $run.calls.Count -eq 0 -and [IO.File]::ReadAllText((Join-Path $setUp 'gateway\prro.toml')) -eq $tomlBefore) "exit=$($run.code)"
    $run = Invoke-Setup '-GatewayFn 4000000102 -WebCheckFn 4000000002 -TaxNumber 12345678 -SkipOperator' @() @{} 'GatewayAddRegister' $setUp
    Check 'add-register a really new pair: added (next port 18742)' ($run.code -eq 0 -and [IO.File]::ReadAllText((Join-Path $setUp 'gateway\prro.toml')).Contains('port = 18742')) "exit=$($run.code)"
    if ($run.code -ne 0) { Show-Output $run }

    Write-Host 'No answers file, WebCheck readable: choose, then the gateway register'
    $run = Invoke-Setup '-DryRun' @('1', '4000000101', '')
    Check 'exits 0, writes nothing' ($run.code -eq 0 -and -not (Test-Path -LiteralPath $run.data)) "exit=$($run.code)"
    $imports = @(Get-ImportCalls $run)
    Check 'the dry run only for the chosen register' ($imports.Count -eq 1 -and $imports[0] -match '--webcheck-fn 4000000001\b')
    Check 'the summary shows the choice and the WebCheck tax number masked' ($run.out.Contains('4000000101') -and $run.out.Contains('****7890') -and -not $run.out.Contains('1234567890'))
    if ($run.code -ne 0) { Show-Output $run }

    Write-Host 'No answers file, no WebCheck: the old questions'
    $run = Invoke-Setup '-DryRun' @('4000000101', '12345678', '4000000001', '3000000001', 'Test Cashier', 'test-cashier.key', '') @{ PRRO_WEBCHECK_DIR = $noWebCheck }
    Check 'exits 0, writes nothing' ($run.code -eq 0 -and -not (Test-Path -LiteralPath $run.data)) "exit=$($run.code)"
    Check 'says plainly that WebCheck was not found' ($run.out.Contains($noWebCheck) -or $run.out.Contains('WebCheck:'))
    Check 'every old answer is in the summary (register, tax, WebCheck register, cashier)' ($run.out.Contains('4000000101') -and $run.out.Contains('****5678') -and $run.out.Contains('4000000001') -and $run.out.Contains('****0001') -and $run.out.Contains('Test Cashier'))
    Check 'the gateway is not asked to import anything' (@(Get-ImportCalls $run).Count -eq 0)
    if ($run.code -ne 0) { Show-Output $run }
    $env:PRRO_WEBCHECK_DIR = $fakeWebCheck

    Write-Host 'Fallback: an older gateway without add-operator --outcome-codes'
    Write-Answers $oneChosen
    $run = Invoke-Setup '-Yes' @('3000000001', 'Test Cashier', 'test-cashier.key', '') @{ FAKE_PRRO_NO_IMPORT = '1' }
    Check 'exits 0' ($run.code -eq 0) "exit=$($run.code)"
    Check 'says so plainly (names the missing option)' ($run.out.Contains('add-operator --outcome-codes'))
    Check 'only the probe asked about the command, the import program never ran' (@(Get-ImportCalls $run).Count -eq 0 -and @(Get-Calls $run 'add-operator --help').Count -eq 1)
    $op = @(Get-AddOperatorCalls $run)
    Check 'the cashier is added the old way (the gateway asks the key password)' ($op.Count -eq 1 -and $op[0] -match '--fn 4000000101 --inn 3000000001 ' -and $op[0] -match 'test-cashier\.key') ($op -join ' | ')
    if (Test-Path -LiteralPath (Join-Path $run.data 'rehearsal.settings.json')) {
        $mapping = Get-RigMapping ([IO.File]::ReadAllText((Join-Path $run.data 'rehearsal.settings.json')) | ConvertFrom-Json)
        Check 'the typed cashier is in the mapping' ((@($mapping.cashiers | ForEach-Object { "$($_.webcheck)=$($_.gateway)" }) -join ',') -eq '3000000001=3000000001')
    }
    if ($run.code -ne 0) { Show-Output $run }

    Write-Host 'Fallback: the import program is not in the kit'
    $run = Invoke-Setup '-Yes' @('3000000001', 'Test Cashier', 'test-cashier.key', '') @{ PRRO_RIG_IMPORT_EXE = (Join-Path $kit 'no-such-import.exe') }
    $env:PRRO_RIG_IMPORT_EXE = $importStub
    Check 'exits 0' ($run.code -eq 0) "exit=$($run.code)"
    Check 'says so plainly (names the missing program)' ($run.out.Contains('no-such-import.exe'))
    Check 'the gateway is not even probed; the cashier is added the old way' (@(Get-Calls $run 'add-operator --help').Count -eq 0 -and @(Get-AddOperatorCalls $run).Count -eq 1)
    if ($run.code -ne 0) { Show-Output $run }

    Write-Host 'Fallback: the import fails after the confirmation'
    $run = Invoke-Setup '-Yes' @('3000000001', 'Test Cashier', 'test-cashier.key', '') @{ FAKE_PRRO_IMPORT_FAIL = '1' }
    Check 'exits 0' ($run.code -eq 0) "exit=$($run.code)"
    $real = @(Get-ImportCalls $run | Where-Object { $_ -notmatch '--dry-run' })
    $op = @(Get-AddOperatorCalls $run)
    Check 'the import was tried once, then the cashier added the old way' ($real.Count -eq 1 -and $op.Count -eq 1)
    $lastTwo = @($run.calls | Select-Object -Last 2)
    Check 'add-operator comes after the failed import' ($lastTwo.Count -eq 2 -and $lastTwo[0] -match '^prro-webcheck-import ' -and $lastTwo[1] -match 'add-operator')
    Check 'the gateway''s error is shown' ($run.out.Contains('could not be read'))
    if ($run.code -ne 0) { Show-Output $run }
    Remove-Answers

    Write-Host 'The service install closes the gateway folder: -DryRun shows the rights, changes nothing'
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101", "port": 18731 } ] }'
    $run = Invoke-Setup '-Yes'
    Check 'a gateway set up for it' ($run.code -eq 0) "exit=$($run.code)"
    $gatewayDir = Join-Path $run.data 'gateway'
    . (Join-Path $kit 'rig-trust.ps1')
    $before = Get-DirAccess $gatewayDir
    $run = Invoke-Setup '-DryRun' @() @{ PRRO_RIG_SERVICE_NAME = ('PrroKitTestNoSuchService' + (Get-Random -Maximum 1000000)) } 'GatewayServiceOn' $run.data
    Check 'GatewayServiceOn -DryRun exits 0 without an administrator' ($run.code -eq 0) "exit=$($run.code)"
    Check 'shows the owner command' ($run.out.Contains("/setowner *S-1-5-32-544 /T /C /Q"))
    Check 'shows the reset of everything inside' ($run.out.Contains('/reset /T /C /Q'))
    Check 'shows the folder rights: SYSTEM and Administrators by SID, inheritance removed' ($run.out.Contains('/inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F /C /Q'))
    Check 'names the gateway folder' ($run.out.Contains($gatewayDir))
    Check 'nothing applied: the folder still inherits as before' ((Get-DirAccess $gatewayDir).protected -eq $before.protected -and -not (Get-DirAccess $gatewayDir).protected)
    Check 'no service installed (the gateway was not called)' ($run.calls.Count -eq 0)
    if ($run.code -ne 0) { Show-Output $run }
    Remove-Answers

    # ---- the gateway with no registers, as a service (what the installer calls) ----------------
    Write-Host 'GatewayInstall: no registers, no questions; the settings page is what it waits for'
    $noService = @{ PRRO_RIG_SERVICE_NAME = ('PrroKitTestNoSuchService' + (Get-Random -Maximum 1000000)) }
    $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    $run = Invoke-Setup '-DryRun' @() $noService 'GatewayInstall'
    Check '-DryRun: exit 0, names the page and the test server, writes nothing, asks only the version' ($run.code -eq 0 -and $run.out -match 'http://127\.0\.0\.1:84\d\d/' -and $run.out.Contains('cabinet.tax.gov.ua:9443') -and -not (Test-Path -LiteralPath $run.data) -and ($run.calls -join '|') -eq 'version') "exit=$($run.code) $($run.calls -join ' | ')"
    if ($run.code -ne 0) { Show-Output $run }
    $shown = $run.out -replace "`r`n", "`n"
    Check '-DryRun shows the settings: reports to the collector without a key, updates ON from the stable channel of this build' (Test-SiteSections $shown $defaultTelemetryUrl '' $stableManifestUrl 'true')
    $run = Invoke-Setup '-DryRun' @() @{ PRRO_RIG_SERVICE_NAME = $noService.PRRO_RIG_SERVICE_NAME; PRRO_RIG_TELEMETRY_URL = 'https://127.0.0.1:9/t'; PRRO_RIG_UPDATES_URL = 'https://127.0.0.1:9/m.json' } 'GatewayInstall'
    Check 'the test addresses replace both (what the smoke uses)' (Test-SiteSections ($run.out -replace "`r`n", "`n") 'https://127.0.0.1:9/t' '' 'https://127.0.0.1:9/m.json' 'true')
    $run = Invoke-Setup '-DryRun -Reports 3' @() $noService 'GatewayInstall'
    # Not the exit code: the parameter is refused before the script runs, and -Command goes on to `exit`.
    Check 'a level of reports that does not exist: the action does not run' ($run.calls.Count -eq 0 -and -not $run.out.Contains('[telemetry]'))

    # ---- the production kit: by its TEXT only. No gateway set up for production is ever started by a
    # test: prro.exe is the stand-in here, and the action itself refuses to run under a test.
    Write-Host 'The production kit (kit-mode.txt): what it would write, and what it refuses'
    $marker = Join-Path $kit 'kit-mode.txt'
    $testToml = ($shown.Substring($shown.IndexOf('app_name = '))).Trim()
    # "Tut vstanovleno testovyi shliuz. Boiovyi stavytsia okremo, na chystu bazu." / "Tut vstanovleno boiovyi shliuz."
    $testIsHere = Cyr '0422 0443 0442 0020 0432 0441 0442 0430 043d 043e 0432 043b 0435 043d 043e 0020 0442 0435 0441 0442 043e 0432 0438 0439 0020 0448 043b 044e 0437 002e 0020 0411 043e 0439 043e 0432 0438 0439 0020 0441 0442 0430 0432 0438 0442 044c 0441 044f 0020 043e 043a 0440 0435 043c 043e 002c 0020 043d 0430 0020 0447 0438 0441 0442 0443 0020 0431 0430 0437 0443 002e'
    $productionIsHere = Cyr '0422 0443 0442 0020 0432 0441 0442 0430 043d 043e 0432 043b 0435 043d 043e 0020 0431 043e 0439 043e 0432 0438 0439 0020 0448 043b 044e 0437 002e'
    $hereToml = { param($folder, $address)
        New-Item -ItemType Directory -Force -Path (Join-Path $folder 'gateway') | Out-Null
        [IO.File]::WriteAllText((Join-Path $folder 'gateway\prro.toml'), "[supervisor.dps]`nendpoint = `"$address`"`n")
    }
    try {
        [IO.File]::WriteAllText($marker, "production`r`n")
        $run = Invoke-Setup '-DryRun' @() @{ PRRO_RIG_SERVICE_NAME = $noService.PRRO_RIG_SERVICE_NAME; PRRO_RIG_DPS_ENDPOINT = 'http://127.0.0.1:9' } 'GatewayInstall'
        $would = $run.out -replace "`r`n", "`n"
        Check 'settings: the production address, whatever PRRO_RIG_DPS_ENDPOINT says; nothing written' ($run.code -eq 0 -and (Get-TomlSection $would 'supervisor.dps') -match '(?m)^endpoint = "https://prro\.tax\.gov\.ua:443"$' -and -not $would.Contains('cabinet.tax.gov.ua') -and -not (Test-Path -LiteralPath $run.data)) "exit=$($run.code)"
        if ($run.code -ne 0) { Show-Output $run }
        $productionToml = if ($would.Contains('app_name = ')) { ($would.Substring($would.IndexOf('app_name = '))).Trim() } else { '' }
        $port = '(?m)^listen = "127\.0\.0\.1:84\d\d"$'
        Check 'and nothing else differs from the test settings' (($productionToml.Replace('https://prro.tax.gov.ua:443', 'https://cabinet.tax.gov.ua:9443') -replace $port, 'listen') -ceq ($testToml -replace $port, 'listen'))
        $run = Invoke-Setup '' @() $noService 'GatewayInstall'
        Check 'run for real under a test: refused by the test''s own variables, nothing written, no call' ($run.code -ne 0 -and $run.out.Contains('PRRO_RIG_DATA') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code) $($run.calls -join ' | ')"
        foreach ($action in @('GatewaySetup', 'GatewayAddRegister', 'MirrorStart', 'AutostartOn')) {
            $run = Invoke-Setup '' @() $noService $action
            Check "$action (the parallel run): not in a production kit" ($run.code -ne 0 -and $run.out.Contains($action) -and $run.out.Contains('production') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
        }
        $there = Join-Path $work 'a-test-gateway'
        & $hereToml $there 'https://cabinet.tax.gov.ua:9443'
        $run = Invoke-Setup '-DryRun' @() $noService 'GatewayInstall' $there
        Check 'over a test gateway: refused, in the words agreed' ($run.code -ne 0 -and $run.out.Contains($testIsHere) -and $run.calls.Count -eq 0) "exit=$($run.code)"

        [IO.File]::WriteAllText($marker, "test`r`n")
        $there = Join-Path $work 'a-production-gateway'
        & $hereToml $there 'https://prro.tax.gov.ua:443'
        $run = Invoke-Setup '-DryRun' @() $noService 'GatewayInstall' $there
        Check 'a test kit over a production gateway: refused' ($run.code -ne 0 -and $run.out.Contains($productionIsHere) -and $run.calls.Count -eq 0) "exit=$($run.code)"
        $run = Invoke-Setup '-DryRun' @() $noService 'GatewayInstall'
        Check 'a kit marked test is the kit without a marker' ($run.code -eq 0 -and $run.out.Contains('cabinet.tax.gov.ua:9443') -and -not $run.out.Contains('prro.tax.gov.ua'))
        [IO.File]::WriteAllText($marker, 'something')
        $run = Invoke-Setup '-DryRun' @() $noService 'GatewayInstall'
        Check 'a marker that says neither: refused' ($run.code -ne 0 -and $run.out.Contains('kit-mode.txt') -and $run.calls.Count -eq 0) "exit=$($run.code)"
    }
    finally { Remove-Item -LiteralPath $marker -ErrorAction SilentlyContinue }

    $held = Start-Holding @(8443..8452)
    try { $run = Invoke-Setup '-DryRun' @() $noService 'GatewayInstall' } finally { Stop-Holding $held }
    Check '8443-8452 all held: refused naming the ports, nothing written' ($run.code -ne 0 -and $run.out.Contains('8443-8452') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
    $env:PRRO_RIG_ANY_FOLDER = $null
    try {
        foreach ($action in @('GatewayInstall', 'GatewayServiceOn', 'PrintServiceOn', 'AnswerServiceOn', 'PrintSessionOn')) {
            $run = Invoke-Setup '' @() $noService $action
            Check "$action from a kit outside Program Files: refused naming setup.cmd, nothing written" ($run.code -ne 0 -and $run.out.Contains($kit) -and $run.out.Contains('setup.cmd') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
        }
    }
    finally { $env:PRRO_RIG_ANY_FOLDER = '1' }
    if (-not $isAdmin) {
        $run = Invoke-Setup '' @() $noService 'GatewayInstall'
        Check 'without an administrator: refused naming gateway-install.cmd, nothing written' ($run.code -ne 0 -and $run.out.Contains('gateway-install.cmd') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
        Write-Host '  skip  the writes need an administrator (CI runs them)'
    }
    else {
        # The stub "installs" no service, so the start fails: what is written before it is the check
        # here; the whole action against the real prro.exe is scripts/windows/installer-smoke.ps1.
        $run = Invoke-Setup '-Reports 1 -UpdatesByButton' @() $noService 'GatewayInstall'
        $empty = $run.data
        # "ne zastosovano": the person's choice did not get as far as the gateway - said, not lost silently.
        Check 'the choice of reports and updates that was not applied is named' ($run.out.Contains((Cyr '043d 0435 0020 0437 0430 0441 0442 043e 0441 043e 0432 0430 043d 043e')))
        $emptyToml = Join-Path $empty 'gateway\prro.toml'
        $written = if (Test-Path -LiteralPath $emptyToml) { [IO.File]::ReadAllText($emptyToml) } else { '' }
        Check 'the service that is not there is a failure (exit 1), after migrate and service install' ($run.code -eq 1 -and $run.calls.Count -eq 3 -and $run.calls[0] -eq 'version' -and $run.calls[1] -match '^migrate --config prro\.toml' -and $run.calls[2] -match '^service install --config ') "exit=$($run.code) $($run.calls -join ' | ')"
        Check 'prro.toml: no listener, the test server, the page on, offline codes, updates from stable, the limits stay' (($written -ne '') -and $written -notmatch '\[\[listeners\]\]' -and (Get-TomlSection $written 'supervisor.dps') -match '(?m)^endpoint = "https://cabinet\.tax\.gov\.ua:9443"$' -and (Get-TomlSection $written 'admin_ui') -match '(?m)^enabled = true$' -and (Test-AutoCodes $written) -and (Test-CommandUrl $written) -and (Test-SiteSections $written $defaultTelemetryUrl '' $stableManifestUrl 'true') -and $written.Contains('emergency_regime = false'))
        $mapping = Get-RigMapping ([IO.File]::ReadAllText((Join-Path $empty 'rehearsal.settings.json')) | ConvertFrom-Json)
        $record = Join-Path $empty 'gateway\installed-mode.txt'
        Check 'the mode of the first installation is recorded: test' ((Test-Path -LiteralPath $record) -and [IO.File]::ReadAllText($record).Trim() -ceq 'test')
        Check 'the mapping file is there and empty' (@($mapping.registers).Count -eq 0 -and @($mapping.cashiers).Count -eq 0 -and @($mapping.pay_forms).Count -eq 0)
        $status = Invoke-Setup '' @() $noService 'Status' $empty
        Check 'the status of a gateway with no registers runs' ($status.code -eq 0) "exit=$($status.code)"
        if ($status.code -ne 0) { Show-Output $status }

        # Over settings that are there already (an update, a service taken off): not a byte changed.
        $own = $written.Replace("`n[supervisor]`n", "`n# the person's own line`n[supervisor]`n").Replace("`n", "`r`n")
        [IO.File]::WriteAllText($emptyToml, $own)
        $run = Invoke-Setup '-Reports 2 -UpdatesByButton' @() $noService 'GatewayInstall' $empty
        Check 'settings already there: left as they are, no migrate, no level or switch set, the service installed' ([IO.File]::ReadAllText($emptyToml) -eq $own -and $run.calls.Count -eq 1 -and $run.calls[0] -match '^service install ') "exit=$($run.code) $($run.calls -join ' | ')"
        $run = Invoke-Setup '-DryRun' @() $noService 'GatewayInstall' $empty
        Check 'the page''s address is read from settings saved with CRLF' ($run.code -eq 0 -and $run.out -match 'http://127\.0\.0\.1:84\d\d/') "exit=$($run.code)"
        if ($run.code -ne 0) { Show-Output $run }

        # The same settings, now owned by the Users group: somebody who is no administrator made them.
        & icacls.exe $emptyToml /setowner '*S-1-5-32-545' /Q | Out-Null
        $run = Invoke-Setup '' @() $noService 'GatewayInstall' $empty
        Check 'settings that no administrator made: refused with the command, no service installed' ($run.code -ne 0 -and $run.out.Contains("icacls `"$emptyToml`" /setowner *S-1-5-32-544") -and $run.calls.Count -eq 0) "exit=$($run.code) $($run.calls -join ' | ')"
    }

    # ---- the emergency regime: lift the 36 h / 168 h offline limits (owner's ruling 2026-12-16)
    Write-Host 'Emergency regime: one answers-file key or one question, in the summary and in prro.toml'
    $regimeRegisters = '"registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101" } ]'
    Write-Answers ('{ "schema_version": 1, ' + $regimeRegisters + ', "emergency_regime": true }')
    $a = Read-GatewayAnswers $answersFile
    Check 'answers: "emergency_regime": true is read' ($a.emergency_regime -eq $true -and @($a.problems).Count -eq 0) (@($a.problems) -join '; ')
    Write-Answers ('{ "schema_version": 1, ' + $regimeRegisters + ', "emergency_regime": false }')
    $a = Read-GatewayAnswers $answersFile
    Check 'answers: "emergency_regime": false is read' ($a.emergency_regime -eq $false -and @($a.problems).Count -eq 0)
    Write-Answers $oneChosen
    Check 'answers: no emergency_regime key = false (the limits stay)' ((Read-GatewayAnswers $answersFile).emergency_regime -eq $false)
    Write-Answers ('{ "schema_version": 1, ' + $regimeRegisters + ', "emergency_regime": "yes" }')
    Check 'answers: emergency_regime that is not true/false is a problem' (@((Read-GatewayAnswers $answersFile).problems).Count -eq 1)
    foreach ($regime in @($true, $false)) {
        $setup = [pscustomobject]@{ source = 'test'; registers = @($plan); cashier_mode = 'import'; cashier_reason = ''; writes = @('X:\prro.toml'); emergency_regime = $regime }
        $expected = "emergency_regime = $(if ($regime) { 'true' } else { 'false' })"
        Check "summary: says $expected" ((@(Get-GatewaySetupSummary $wc $setup) -join "`n").Contains($expected))
    }
    foreach ($case in @(
            @('yes', ', "emergency_regime": true', 'emergency_regime = true'),
            @('no', ', "emergency_regime": false', 'emergency_regime = false'),
            @('absent', '', 'emergency_regime = false'))) {
        Write-Answers ('{ "schema_version": 1, ' + $regimeRegisters + $case[1] + ' }')
        $run = Invoke-Setup '-Yes'
        $tomlFile = Join-Path $run.data 'gateway\prro.toml'
        $written = if (Test-Path -LiteralPath $tomlFile) { [IO.File]::ReadAllText($tomlFile) } else { '' }
        Check "answers $($case[0]): set up, prro.toml has '$($case[2])' under [offline]" ($run.code -eq 0 -and $written -match ('(?s)\[offline\].*' + [regex]::Escape($case[2]))) "exit=$($run.code)"
        Check "answers $($case[0]): the summary before the writes says '$($case[2])'" ($run.out.Contains($case[2]) -and $run.out.IndexOf($case[2]) -lt $run.out.IndexOf($tomlFile))
        Check "answers $($case[0]): prro.toml asks for offline codes by itself and names the command API (always, whatever the answer)" ((Test-AutoCodes $written) -and (Test-CommandUrl $written))
        if ($run.code -ne 0) { Show-Output $run }
    }
    Remove-Answers
    $run = Invoke-Setup '-Yes' @('1', '4000000101', '', 'Y')
    $written = [IO.File]::ReadAllText((Join-Path $run.data 'gateway\prro.toml'))
    Check 'no answers file: Y at the question lifts the limits' ($run.code -eq 0 -and $written.Contains('emergency_regime = true') -and $run.out.Contains('emergency_regime = true')) "exit=$($run.code)"
    $run = Invoke-Setup '-Yes' @('1', '4000000101', '', '')
    $written = [IO.File]::ReadAllText((Join-Path $run.data 'gateway\prro.toml'))
    Check 'no answers file: Enter at the question keeps the limits' ($run.code -eq 0 -and $written.Contains('emergency_regime = false')) "exit=$($run.code)"

    # ---- the admin page's port: a port another program holds is not written --------------------
    Write-Host 'Admin page: 127.0.0.1:8443 held by another program -> 8444; 8443-8452 all held -> refused'
    Write-Answers $oneChosen
    $held = Start-Holding @(8443)
    try { $run = Invoke-Setup '-Yes' } finally { Stop-Holding $held }
    $tomlFile = Join-Path $run.data 'gateway\prro.toml'
    $written = if (Test-Path -LiteralPath $tomlFile) { [IO.File]::ReadAllText($tomlFile) } else { '' }
    Check '8443 held: set up on 127.0.0.1:8444, [admin_ui] enabled = true' ($run.code -eq 0 -and (Test-AdminUi $written 8444)) "exit=$($run.code) $(Get-TomlSection $written 'admin_ui')"
    Check '8443 held: the summary names http://127.0.0.1:8444/' ($run.out.Contains('http://127.0.0.1:8444/') -and -not $run.out.Contains('http://127.0.0.1:8443/'))
    if ($run.code -ne 0) { Show-Output $run }
    $held = Start-Holding @(8443..8452)
    try { $run = Invoke-Setup '-Yes' } finally { Stop-Holding $held }
    Check '8443-8452 all held: refused naming the ports; nothing written, the gateway never called' ($run.code -ne 0 -and $run.out.Contains('8443-8452') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
    Remove-Answers

    # ---- listener ports: held by another program = refused (never moved); our own re-run is not ------
    Write-Host 'Listener port held by another program: refused, nothing written; a re-run of our own installation is not'
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101", "port": 18751 } ] }'
    $held = Start-Holding @(18751)
    try { $run = Invoke-Setup '-Yes' } finally { Stop-Holding $held }
    Check 'listener port 18751 held: refused naming the port and the register; nothing written, the gateway never called' ($run.code -ne 0 -and $run.out.Contains('18751') -and $run.out.Contains('4000000101') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101", "port": 18752 } ] }'
    $run = Invoke-Setup '-Yes'
    $own = $run.data
    $ownToml = Join-Path $own 'gateway\prro.toml'
    $readOwnToml = { if (Test-Path -LiteralPath $ownToml) { [IO.File]::ReadAllText($ownToml) } else { '' } }
    $ownBefore = & $readOwnToml
    Check 'listener port 18752 free: set up on it' ($run.code -eq 0 -and $ownBefore.Contains('port = 18752')) "exit=$($run.code)"
    $held = Start-Holding @(18752)   # as this installation's own gateway holds it while it runs
    try {
        $run = Invoke-Setup '-Yes' @() @{} 'GatewaySetup' $own
        Check 're-run over our own installation, its port held by its own gateway: not refused, nothing changes' ($run.code -eq 0 -and $run.out.Contains($unchangedText) -and $run.calls.Count -eq 0 -and (& $readOwnToml) -eq $ownBefore) "exit=$($run.code)"
        $run = Invoke-Setup '-DryRun' @() @{ PRRO_RIG_SERVICE_NAME = ('PrroKitTestNoSuchService' + (Get-Random -Maximum 1000000)) } 'GatewayServiceOn' $own
        Check 'service install, the register port held by a program that is not our gateway: refused naming the port and the register' ($run.code -ne 0 -and $run.out.Contains('18752') -and $run.out.Contains('4000000101') -and $run.calls.Count -eq 0) "exit=$($run.code)"
    }
    finally { Stop-Holding $held }
    # Our own gateway on the port, running but not serving yet (starting, or installing an
    # update): it answers 503 with its code. The kit takes it for a RUNNING gateway — "stop it
    # first" — and not for a foreign program on the port.
    foreach ($code in @('GATEWAY_STARTING', 'GATEWAY_UPDATING')) {
        $notYet = Start-NotYetGateway 18752 $code
        try {
            $run = Invoke-Setup '-DryRun' @() @{ PRRO_RIG_SERVICE_NAME = ('PrroKitTestNoSuchService' + (Get-Random -Maximum 1000000)) } 'GatewayServiceOn' $own
            Check "service install, our gateway on the port answers 503 ${code}: refused as a running gateway (stop it first), the port not named as foreign" ($run.code -ne 0 -and $run.out.Contains('Ctrl+C') -and -not $run.out.Contains('18752') -and $run.calls.Count -eq 0) "exit=$($run.code)"
            if (-not ($run.code -ne 0 -and $run.out.Contains('Ctrl+C'))) { Show-Output $run }
            $run = Invoke-Setup '-GatewayFn 4000000102 -WebCheckFn 4000000002 -TaxNumber 12345678 -Port 18755 -SkipOperator' @() @{ PRRO_RIG_SERVICE_NAME = ('PrroKitTestNoSuchService' + (Get-Random -Maximum 1000000)) } 'GatewayAddRegister' $own
            Check "add-register, our gateway answers 503 ${code}: refused as a running gateway; nothing changed, no call" ($run.code -ne 0 -and $run.out.Contains('Ctrl+C') -and $run.out.Contains('18752') -and $run.calls.Count -eq 0 -and (& $readOwnToml) -eq $ownBefore) "exit=$($run.code)"
            $run = Invoke-Setup '' @() @{ PRRO_RIG_SERVICE_NAME = ('PrroKitTestNoSuchService' + (Get-Random -Maximum 1000000)) } 'Status' $own
            Check "status, our gateway answers 503 ${code}: says it runs and does not serve yet, exit 0" ($run.code -eq 0 -and $run.out.Contains('rehearsal-status.cmd')) "exit=$($run.code)"
        }
        finally { Stop-NotYetGateway $notYet }
    }
    $held = Start-Holding @(18753)
    try { $run = Invoke-Setup '-GatewayFn 4000000102 -WebCheckFn 4000000002 -TaxNumber 12345678 -Port 18753 -SkipOperator' @() @{} 'GatewayAddRegister' $own }
    finally { Stop-Holding $held }
    Check 'add-register, the new port 18753 held: refused naming the port and the register; nothing changed, no call' ($run.code -ne 0 -and $run.out.Contains('18753') -and $run.out.Contains('4000000102') -and $run.calls.Count -eq 0 -and (& $readOwnToml) -eq $ownBefore) "exit=$($run.code)"

    Write-Host 'PRRO_RIG_FREE_PORTS (tests only): a visible line says the port check was skipped, naming the ports'
    Write-Answers '{ "schema_version": 1, "registers": [ { "webcheck_fn": "4000000001", "gateway_fn": "4000000101", "port": 18754 } ] }'
    $run = Invoke-Setup '-DryRun'
    Check 'variable set: the skipped-check line is printed, naming the variable and its ports' ($run.code -eq 0 -and $run.out.Contains('PRRO_RIG_FREE_PORTS') -and $run.out.Contains('18080, 18081')) "exit=$($run.code)"
    $run = Invoke-Setup '-DryRun' @() @{ PRRO_RIG_FREE_PORTS = '' }
    $env:PRRO_RIG_FREE_PORTS = '18080,18081'
    Check 'variable not set: no such line' ($run.code -eq 0 -and -not $run.out.Contains('PRRO_RIG_FREE_PORTS')) "exit=$($run.code)"
    Remove-Answers

    # ---- telemetry and update addresses end to end; the collector key never in any output ----------
    Write-Host 'Telemetry and update addresses in prro.toml; the collector key written, never shown'
    Write-Answers ($siteAnswers + ', "telemetry_enrollment_key": "' + $testKey + '" }')
    $run = Invoke-Setup '-DryRun'
    Check 'key given, -DryRun: the summary says a key is set, never the key' ($run.code -eq 0 -and $run.out.Contains('enrollment_key') -and -not $run.out.Contains($testKey)) "exit=$($run.code)"
    $run = Invoke-Setup '-Yes'
    $tomlFile = Join-Path $run.data 'gateway\prro.toml'
    $written = if (Test-Path -LiteralPath $tomlFile) { [IO.File]::ReadAllText($tomlFile) } else { '' }
    Check 'key given: [telemetry] enrollment_key written; [updates] enabled = false' ($run.code -eq 0 -and (Test-SiteSections $written $defaultTelemetryUrl $testKey $defaultManifestUrl)) "exit=$($run.code)"
    Check 'key given: the key in no output of the set-up and in no gateway call' (-not $run.out.Contains($testKey) -and -not (($run.calls -join "`n").Contains($testKey)))
    Check 'no telemetry_consent: the kit gives no consent (no admin telemetry call)' ($run.code -eq 0 -and @(Get-Calls $run 'admin telemetry').Count -eq 0)
    Write-Answers ($siteAnswers + ', "telemetry_consent": 2 }')
    $run = Invoke-Setup '-Yes'
    $consentCalls = @(Get-Calls $run 'admin telemetry')
    Check 'telemetry_consent 2: the summary says so; admin telemetry --level 2 once, last, after the database and the registers' ($run.code -eq 0 -and $run.out.Contains('admin telemetry') -and $consentCalls.Count -eq 1 -and @($run.calls)[-1] -match '^admin telemetry --config prro\.toml --level 2\s*$' -and @(Get-Calls $run '^migrate').Count -ge 1) ($run.calls -join ' | ')
    Write-Answers ($siteAnswers + ', "telemetry_url": "" }')
    $run = Invoke-Setup '-Yes'
    $written = if (Test-Path -LiteralPath (Join-Path $run.data 'gateway\prro.toml')) { [IO.File]::ReadAllText((Join-Path $run.data 'gateway\prro.toml')) } else { '' }
    Check 'telemetry_url "": no [telemetry]; [updates] still written, enabled = false' ($run.code -eq 0 -and (Test-SiteSections $written '' '' $defaultManifestUrl)) "exit=$($run.code)"
    Write-Answers ($siteAnswers + ', "updates_manifest_url": "" }')
    $run = Invoke-Setup '-Yes'
    $written = if (Test-Path -LiteralPath (Join-Path $run.data 'gateway\prro.toml')) { [IO.File]::ReadAllText((Join-Path $run.data 'gateway\prro.toml')) } else { '' }
    Check 'updates_manifest_url "": no [updates]; [telemetry] still written' ($run.code -eq 0 -and (Test-SiteSections $written $defaultTelemetryUrl '' '')) "exit=$($run.code)"
    Write-Answers ($siteAnswers + ', "telemetry_enrollment_key": "bad key!x" }')
    $run = Invoke-Setup '-Yes'
    Check 'a key with other characters: refused naming the answer, the value never shown; nothing written, no call' ($run.code -ne 0 -and $run.out.Contains('telemetry_enrollment_key') -and -not $run.out.Contains('bad key!x') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
    Write-Answers ($siteAnswers + ', "updates_manifest_url": "http://updates.example.invalid/m.json" }')
    $run = Invoke-Setup '-Yes'
    Check 'an update address not https://: refused naming the answer; nothing written, no call' ($run.code -ne 0 -and $run.out.Contains('updates_manifest_url') -and -not (Test-Path -LiteralPath $run.data) -and $run.calls.Count -eq 0) "exit=$($run.code)"
    # A prro.toml written by the previous kit (no [telemetry] / [updates]): a re-run changes nothing.
    Write-Answers ($siteAnswers + ' }')
    $run = Invoke-Setup '-Yes'
    $oldToml = Join-Path $run.data 'gateway\prro.toml'
    $oldText = if (Test-Path -LiteralPath $oldToml) { [IO.File]::ReadAllText($oldToml) } else { '' }
    $cut = $oldText.IndexOf("`n`n[telemetry]")
    if ($cut -gt 0) { $oldText = $oldText.Substring(0, $cut + 1); [IO.File]::WriteAllText($oldToml, $oldText) }
    $run = Invoke-Setup '-Yes' @() @{} 'GatewaySetup' $run.data
    $after = if (Test-Path -LiteralPath $oldToml) { [IO.File]::ReadAllText($oldToml) } else { '' }
    Check 're-run over a prro.toml of the previous kit: nothing changes, the file is left as it was' ($cut -gt 0 -and $run.code -eq 0 -and $run.out.Contains($unchangedText) -and $run.calls.Count -eq 0 -and $after -eq $oldText) "exit=$($run.code) cut=$cut"
    Remove-Answers

    Check 'the preview''s temporary folders are all removed' ((@(Get-PreviewDirs) -join ',') -eq ($previewDirsBefore -join ','))
}
finally {
    foreach ($name in $savedEnv.Keys) { [Environment]::SetEnvironmentVariable($name, $savedEnv[$name]) }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "GATEWAY SETUP TESTS FAILED: $failures of $checks check(s)."
    exit 1
}
Write-Host "Gateway setup tests passed: $checks checks ($($PSVersionTable.PSEdition) $($PSVersionTable.PSVersion))."
