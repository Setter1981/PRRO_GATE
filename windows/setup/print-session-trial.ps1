<#
.SYNOPSIS
  A trial of the print service in this Windows session (print-service session).

.DESCRIPTION
  Works in a folder of its own (%LOCALAPPDATA%\PrroPrintSessionTrial) and on a port of its own
  (-BasePort plus this session's number): an installed print service, its settings, the start at
  logon (print-session-on.cmd) and the gateway are not touched. Nothing is installed and no
  Administrator rights are needed. Prints one line per step, "ok" or "FAIL":

    start -> its log -> a second start on the same port ends and the log says why ->
    GET /v1/printers -> the status of an "@default" printer (it must name this session's default
    printer) -> a test page to a "file" printer -> only with -RealPrinter: a test page to
    "@default" -> stop

  Without -RealPrinter nothing is printed on paper. At the end the folder is removed unless a
  step failed (then the log is shown and the folder stays). On a terminal server run it inside
  the cashier's session. ASCII only: it runs the same copied by hand or from the kit.

.PARAMETER Exe
  print-service.exe; by default the one beside this script.

.PARAMETER BasePort
  The base port of the trial; the program listens on it plus this session's number.

.PARAMETER RealPrinter
  Also print a test page on this session's default printer (paper comes out).

.PARAMETER Method
  How the default printer is printed on: windows_driver (its Windows driver draws the page) or
  windows_raw (ESC/POS commands; only for a printer that understands them).

.PARAMETER Base
  The paper of the default printer: 80mm or 58mm.
#>
[CmdletBinding()]
param(
    [string]$Exe = '',
    [ValidateRange(1, 65000)]
    [int]$BasePort = 9300,
    [switch]$RealPrinter,
    [ValidateSet('windows_driver', 'windows_raw')]
    [string]$Method = 'windows_driver',
    [ValidateSet('80mm', '58mm')]
    [string]$Base = '80mm'
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if (-not $Exe) { $Exe = Join-Path $PSScriptRoot 'print-service.exe' }
$session = [Diagnostics.Process]::GetCurrentProcess().SessionId
$port = $BasePort + $session
$url = "http://127.0.0.1:$port"
$work = Join-Path $env:LOCALAPPDATA 'PrroPrintSessionTrial'
$config = Join-Path $work 'settings.toml'
$log = Join-Path $work "logs\print-service.$session.log"
$out = Join-Path $work 'out'

$failures = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    if ($ok) { Write-Host "  ok    $what  $detail" -ForegroundColor Green }
    else { Write-Host "  FAIL  $what  $detail" -ForegroundColor Red; $script:failures++ }
}
# The log is open for writing in the program: read it shared.
function Get-LogText {
    if (-not (Test-Path -LiteralPath $log)) { return '' }
    $stream = New-Object IO.FileStream($log, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
    try { return (New-Object IO.StreamReader($stream)).ReadToEnd() } finally { $stream.Dispose() }
}
# The answer's JSON, also of a refusal (HTTP 4xx, 5xx). Read as UTF-8: Invoke-RestMethod of
# PowerShell 5.1 would spoil a printer's name that is not in Latin letters.
function Invoke-Print([string]$verb, [string]$path) {
    $request = [Net.WebRequest]::Create("$url$path")
    $request.Method = $verb
    $request.Timeout = 20000
    $request.Proxy = $null
    if ($verb -eq 'POST') { $request.ContentLength = 0 }
    $response = $null
    try { $response = $request.GetResponse() }
    catch {
        # PowerShell wraps the exception of a .NET call in one of its own.
        $web = $_.Exception
        while ($web -and $web -isnot [Net.WebException]) { $web = $web.InnerException }
        if (-not $web -or -not $web.Response) { throw }
        $response = $web.Response
    }
    try {
        $reader = New-Object IO.StreamReader($response.GetResponseStream(), [Text.Encoding]::UTF8)
        return ($reader.ReadToEnd() | ConvertFrom-Json)
    }
    finally { $response.Close() }
}
# A key that the answer may leave out.
function Get-Field($answer, [string]$name) {
    if ($answer.PSObject.Properties.Name -contains $name) { return $answer.$name }
    return $null
}
function Start-Trial {
    return Start-Process -FilePath $Exe -ArgumentList @('session', '--config', "`"$config`"", '--base-port', "$BasePort") -PassThru
}

if (-not (Test-Path -LiteralPath $Exe)) { Write-Host "No $Exe" -ForegroundColor Red; exit 1 }
if (Test-Path -LiteralPath $work) { Write-Host "The folder $work is already there (an earlier trial?). Look at it, delete it and run this again." -ForegroundColor Red; exit 1 }

Write-Host "Print service in a session, trial: $Exe, session $session, port $port, folder $work"
New-Item -ItemType Directory -Path $work | Out-Null
# The program does not create a "file" printer's folder (a missing one is "device_connect", as a
# printer that cannot be reached), so the trial makes it. The twin trial of the Windows service
# failed at its test page for exactly this (2026-12-23).
New-Item -ItemType Directory -Path $out | Out-Null
$codePage = if ($Method -eq 'windows_raw') { 'code_page = "cp1251"' } else { '' }
$text = @(
    'listen = "127.0.0.1:9120"'
    'log_file = "logs/print-service.log"'
    ''
    '[[printer]]'
    'name = "folder"'
    'method = "file"'
    'dir = "out"'
    'base = "80mm"'
    'code_page = "cp1251"'
    ''
    '[[printer]]'
    'name = "session"'
    "method = `"$Method`""
    'printer = "@default"'
    "base = `"$Base`""
    $codePage
) -join "`r`n"
[IO.File]::WriteAllText($config, "$text`r`n", (New-Object Text.UTF8Encoding($false)))

$program = $null
$second = $null
try {
    Write-Host '== 1. Start in this session'
    $program = Start-Trial
    $list = $null
    for ($i = 0; $i -lt 40 -and -not $list -and -not $program.HasExited; $i++) {
        Start-Sleep -Milliseconds 250
        try { $list = Invoke-Print 'GET' '/v1/printers' } catch { $list = $null }
    }
    Check "answers on the base port plus the session's number" ($null -ne $list) $url
    if (-not $list) { throw 'the program does not answer: the rest cannot be tried' }
    Check 'its log has the session''s number in its name' (Test-Path -LiteralPath $log) $log
    Check 'the log says that the settings'' listen is not used' ((Get-LogText).Contains('listen is not used'))
    Write-Host '        Look at the screen: the program must have left no window (a short flash is right).'

    Write-Host '== 2. A second start in the same session: the port is taken'
    $second = Start-Trial
    Check 'it ends by itself' ($second.WaitForExit(15000))
    Check 'the log says why' ((Get-LogText).Contains('cannot listen on'))

    Write-Host '== 3. GET /v1/printers'
    $names = @($list.printers | ForEach-Object { $_.name })
    Check 'answers with both printers of the settings' (($names -join ',') -eq 'folder,session') "$(@($list.printers | ForEach-Object { "$($_.name): $($_.method), $($_.state)" }) -join '; ')"

    Write-Host '== 4. The status of the "@default" printer'
    $default = @(Get-WmiObject -Class Win32_Printer -Filter 'Default = TRUE' | ForEach-Object { $_.Name })
    $status = Invoke-Print 'GET' '/v1/printers/session/status?wait_ms=10000'
    $named = Get-Field $status 'system_printer'
    $why = Get-Field $status 'last_error'
    if ($default.Count -gt 0) {
        Check 'names this session''s default printer' ($named -eq $default[0]) "Windows: $($default[0]); the program: $named; state: $($status.state) $why"
    }
    else {
        Check 'says that this session has no default printer' ($status.state -eq 'unreachable' -and "$why".Contains('no default printer')) "$($status.state) $why"
    }

    Write-Host '== 5. A test page to the "file" printer'
    $answer = Invoke-Print 'POST' '/v1/printers/folder/test?wait_ms=10000'
    Check 'printed' ($answer.outcome -eq 'printed') "$($answer.outcome) $(Get-Field $answer 'reason_text')"
    $pages = @(Get-ChildItem -Path $out -Filter '*.prn' -ErrorAction SilentlyContinue)
    Check 'the page is a file beside the settings' ($pages.Count -eq 1 -and $pages[0].Length -gt 0) "$($pages.Count) file(s) in $out"

    Write-Host '== 6. A test page to the default printer'
    if ($RealPrinter) {
        $answer = Invoke-Print 'POST' '/v1/printers/session/test?wait_ms=10000'
        # "accepted_not_finished": Windows has the page, the printer had not taken it in 10 s.
        Check 'handed to Windows' (@('printed', 'accepted_not_finished') -contains $answer.outcome) "$($answer.outcome) on `"$(Get-Field $answer 'system_printer')`" $(Get-Field $answer 'reason_text')"
        Write-Host '        Look at the paper: the ruler whole, the Ukrainian letters right.'
    }
    else { Write-Host '        not tried (-RealPrinter prints it on paper)' }

    Write-Host '== 7. Stop'
    Check 'still running' (-not $program.HasExited)
    # Without a window there is nothing to press Ctrl-C in; a logoff ends it the same way.
    if (-not $program.HasExited) { $program.Kill() }
    Check 'stopped' ($program.WaitForExit(10000))
    $answers = $true
    try { Invoke-Print 'GET' '/v1/printers' | Out-Null } catch { $answers = $false }
    Check 'nothing answers any more' (-not $answers)
}
catch {
    # The program's own words, when the failure is an answer of its (a refused job says why).
    $said = ''
    if ($_.ErrorDetails -and $_.ErrorDetails.Message) { $said = " | the program: $($_.ErrorDetails.Message)" }
    Check 'the trial went to its end' $false "$($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))$said"
}
finally {
    foreach ($started in @($program, $second)) {
        if ($started -and -not $started.HasExited) { $started.Kill(); $started.WaitForExit(10000) | Out-Null }
    }
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "The program's log ($log):"
    Write-Host (Get-LogText)
    Write-Host "TRIAL FAILED: $failures step(s). The folder is kept: $work" -ForegroundColor Red
    exit 1
}
Remove-Item -LiteralPath $work -Recurse -Force
Write-Host 'TRIAL PASSED. The program is stopped and its folder removed.' -ForegroundColor Green
