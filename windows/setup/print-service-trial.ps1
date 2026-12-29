<#
.SYNOPSIS
  A trial of the print service as a Windows service on this computer, with no printer.

.DESCRIPTION
  Works in a folder of its own (%ProgramData%\PrroPrintServiceTrial) and under a service name of
  its own (PrroPrintServiceTrial): an installed print service (PrroPrintService), its settings and
  the gateway are not touched. Prints one line per step, "ok" or "FAIL":

    settings without a printer's name are refused at install ->
    install -> a start with the address taken fails at once, the log says why ->
    start -> GET /v1/printers -> GET /v1/system/printers (what the service sees) ->
    a test page to a "file" printer -> the same, the printer described in the request ->
    stop -> uninstall -> install and start with no settings file, GET /v2/about -> uninstall

  Nothing is printed on paper. At the end the service is removed, and the folder too unless a
  step failed (then its log is shown and the folder stays). Asks for Administrator rights itself.
  ASCII only: it runs the same copied by hand or from the kit.

.PARAMETER Exe
  print-service.exe; by default the one beside this script.

.PARAMETER Port
  The loopback port of the trial.
#>
[CmdletBinding()]
param(
    [string]$Exe = '',
    [int]$Port = 9129
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if (-not $Exe) { $Exe = Join-Path $PSScriptRoot 'print-service.exe' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $arguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-NoExit', '-File', "`"$PSCommandPath`"", '-Exe', "`"$Exe`"", '-Port', "$Port")
    Start-Process -FilePath powershell -Verb RunAs -ArgumentList $arguments
    exit 0
}

$name = 'PrroPrintServiceTrial'
$work = Join-Path $env:ProgramData $name
$config = Join-Path $work 'settings.toml'
$log = Join-Path $work 'logs\print-service.log'
$out = Join-Path $work 'out'
$url = "http://127.0.0.1:$Port"
$program = Join-Path $work 'print-service.exe'

$failures = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    if ($ok) { Write-Host "  ok    $what  $detail" -ForegroundColor Green }
    else { Write-Host "  FAIL  $what  $detail" -ForegroundColor Red; $script:failures++ }
}
function Get-Trial { return Get-Service -Name $name -ErrorAction SilentlyContinue }
function Get-LogText { if (Test-Path -LiteralPath $log) { return [IO.File]::ReadAllText($log) } else { return '' } }
# The log is open for writing in the service: read it shared.
function Get-SharedLogText {
    if (-not (Test-Path -LiteralPath $log)) { return '' }
    $stream = New-Object IO.FileStream($log, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
    try { return (New-Object IO.StreamReader($stream)).ReadToEnd() } finally { $stream.Dispose() }
}
function Write-Config([string]$printer) {
    $text = "listen = `"127.0.0.1:$Port`"`r`nallow_file_connection = true`r`n`r`n[[printer]]`r`nname = `"trial`"`r`nbase = `"80mm`"`r`n$printer`r`n"
    [IO.File]::WriteAllText($config, $text, (New-Object Text.UTF8Encoding($false)))
}

if (-not (Test-Path -LiteralPath $Exe)) { Write-Host "No $Exe" -ForegroundColor Red; exit 1 }
if (Get-Trial) { Write-Host "The service $name is already there (an earlier trial?). Remove it: `"$program`" service uninstall --name $name" -ForegroundColor Red; exit 1 }
if (Test-Path -LiteralPath $work) { Write-Host "The folder $work is already there (an earlier trial?). Look at it, delete it and run this again." -ForegroundColor Red; exit 1 }

Write-Host "Print service trial: $Exe, service $name, folder $work, port $Port"
New-Item -ItemType Directory -Path $work | Out-Null
# LocalSystem runs a copy on a local disk, wherever the original is.
Copy-Item -LiteralPath $Exe -Destination $program

$holder = $null
try {
    Write-Host '== 1. Settings without the Windows printer''s name'
    Write-Config 'method = "windows_raw"'
    & $program service install --config $config --name $name | Out-Host
    Check 'install refuses them' ($LASTEXITCODE -ne 0) "exit code $LASTEXITCODE (the error above is expected)"
    Check 'and registers nothing' ($null -eq (Get-Trial))

    Write-Host '== 2. Install'
    # A relative folder: it must be the settings' folder, not the system one. The service does
    # not create a "file" printer's folder (a missing one is "device_connect", as a printer that
    # cannot be reached), so the trial makes it.
    New-Item -ItemType Directory -Path $out | Out-Null
    Write-Config "method = `"file`"`r`ndir = `"out`"`r`ncode_page = `"cp1251`""
    & $program service install --config $config --name $name | Out-Host
    Check 'installed' ($LASTEXITCODE -eq 0 -and $null -ne (Get-Trial)) "exit code $LASTEXITCODE"
    if (-not (Get-Trial)) { throw 'the service is not installed: the rest cannot be tried' }
    Check 'and not started' ((Get-Trial).Status -eq 'Stopped')
    $registered = Get-WmiObject -Class Win32_Service -Filter "Name='$name'"
    Check 'starts with Windows, as LocalSystem' ($registered.StartMode -eq 'Auto' -and $registered.StartName -eq 'LocalSystem') "$($registered.StartMode), $($registered.StartName)"

    Write-Host '== 3. A start that fails: the address is taken'
    $holder = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Loopback, $Port)
    $holder.Start()
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $message = ''
    try { Start-Service -Name $name } catch { $message = $_.Exception.Message }
    Check 'Windows is told that the start failed' ($message -ne '') $message
    Check 'at once, not after the 30 s of a hung start' ($clock.Elapsed.TotalSeconds -lt 15) "$([math]::Round($clock.Elapsed.TotalSeconds, 1)) s"
    Check 'the service is stopped' ((Get-Trial).Status -eq 'Stopped') "$((Get-Trial).Status)"
    Check 'the log says why' ((Get-LogText).Contains('cannot listen on'))
    $holder.Stop(); $holder = $null

    Write-Host '== 4. Start'
    Start-Service -Name $name
    Check 'running' ((Get-Trial).Status -eq 'Running') "$((Get-Trial).Status)"

    Write-Host '== 5. GET /v1/printers'
    $list = Invoke-RestMethod -Uri "$url/v1/printers" -TimeoutSec 15
    Check 'answers with the printer of the settings' (@($list.printers).Count -eq 1 -and $list.printers[0].name -eq 'trial') "$(@($list.printers | ForEach-Object { "$($_.name): $($_.method), $($_.state)" }) -join '; ')"

    Write-Host '== 6. GET /v1/system/printers: the Windows printers the service sees'
    $system = Invoke-RestMethod -Uri "$url/v1/system/printers" -TimeoutSec 15
    Check 'answers' ($system.supported -eq $true) "$(@($system.printers).Count) printer(s)"
    foreach ($printer in @($system.printers)) { Write-Host "          $($printer.name) | $($printer.driver) | $($printer.port) | default: $($printer.default)" }

    Write-Host '== 7. A test page to the "file" printer'
    $answer = Invoke-RestMethod -Method Post -ContentType 'application/json' -Uri "$url/v1/printers/trial/test" -TimeoutSec 15
    Check 'printed' ($answer.outcome -eq 'printed') "$($answer.outcome)"
    $pages = @(Get-ChildItem -Path $out -Filter '*.prn' -ErrorAction SilentlyContinue)
    Check 'the page is a file beside the settings' ($pages.Count -eq 1 -and $pages[0].Length -gt 0) "$($pages.Count) file(s) in $out"

    Write-Host '== 8. A test page, the printer described in the request (version 2)'
    $body = @{ schema_version = 2; wait_ms = 5000; printer = @{ connection = @{ kind = 'file'; dir = $out }; profile = @{ base = '80mm'; code_page = 'cp1251' } } } | ConvertTo-Json -Depth 5
    $answer = Invoke-RestMethod -Method Post -ContentType 'application/json' -Uri "$url/v2/test" -Body $body -TimeoutSec 15
    Check 'printed' ($answer.outcome -eq 'printed') "$($answer.outcome)"
    Check 'the page is one file more' (@(Get-ChildItem -Path $out -Filter '*.prn').Count -eq 2)

    Write-Host '== 9. Stop'
    $clock = [Diagnostics.Stopwatch]::StartNew()
    Stop-Service -Name $name
    Check 'stopped' ((Get-Trial).Status -eq 'Stopped') "$((Get-Trial).Status), $([math]::Round($clock.Elapsed.TotalSeconds, 1)) s"
    Check 'with no error' ((Get-WmiObject -Class Win32_Service -Filter "Name='$name'").ExitCode -eq 0)
    Check 'gracefully: the log ends the usual way' ((Get-LogText).TrimEnd().EndsWith('stopped'))

    Write-Host '== 10. Uninstall (of the running service: it is stopped first)'
    Start-Service -Name $name
    & $program service uninstall --name $name | Out-Host
    Check 'uninstalled' ($LASTEXITCODE -eq 0) "exit code $LASTEXITCODE"
    Check 'not in the list of services' ($null -eq (Get-Trial))
    $answers = $true
    try { Invoke-RestMethod -Uri "$url/v1/printers" -TimeoutSec 5 | Out-Null } catch { $answers = $false }
    Check 'nothing answers any more' (-not $answers)
    Check 'the settings and the log are still there' ((Test-Path -LiteralPath $config) -and (Test-Path -LiteralPath $log))

    Write-Host '== 11. No settings file at all: the address on the command line'
    # Windows keeps a deleted service while anybody holds it open: let go of what Get-Service gave.
    [GC]::Collect(); [GC]::WaitForPendingFinalizers()
    & $program service install --listen "127.0.0.1:$Port" --name $name | Out-Host
    Check 'installed' ($LASTEXITCODE -eq 0 -and $null -ne (Get-Trial)) "exit code $LASTEXITCODE"
    if (-not (Get-Trial)) { throw 'the service is not installed: the rest cannot be tried' }
    Start-Service -Name $name
    $about = Invoke-RestMethod -Uri "$url/v2/about" -TimeoutSec 15
    Check 'answers, and says the address in force' ($about.listen -eq "127.0.0.1:$Port") "$($about.listen)"
    Check 'says which build it is' ("$($about.build)".Contains('+')) "$($about.build) ($($about.target))"
    & $program --version | Out-Host
    Check 'its log is beside the program' ((Get-SharedLogText).Contains('config=none')) $log
    & $program service uninstall --name $name | Out-Host
    Check 'uninstalled' ($LASTEXITCODE -eq 0 -and $null -eq (Get-Trial)) "exit code $LASTEXITCODE"
}
catch {
    # The service's own words, when the failure is an answer of its (a refused job says why).
    $said = ''
    if ($_.ErrorDetails -and $_.ErrorDetails.Message) { $said = " | the service: $($_.ErrorDetails.Message)" }
    Check 'the trial went to its end' $false "$($_.Exception.Message) (line $($_.InvocationInfo.ScriptLineNumber))$said"
}
finally {
    if ($holder) { $holder.Stop() }
    if (Get-Trial) {
        Write-Host 'Removing the trial''s service'
        & $program service uninstall --name $name | Out-Host
    }
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "The service's log ($log):"
    Write-Host (Get-SharedLogText)
    Write-Host "TRIAL FAILED: $failures step(s). The folder is kept: $work" -ForegroundColor Red
    exit 1
}
Remove-Item -LiteralPath $work -Recurse -Force
Write-Host 'TRIAL PASSED. The service and its folder are removed.' -ForegroundColor Green
