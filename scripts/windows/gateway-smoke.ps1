<#
.SYNOPSIS
  First-run smoke of the gateway binary on Windows: does prro.exe start, migrate, pass its
  own preflight, register a fiscal number, serve, and answer over HTTP?

.DESCRIPTION
  Works in a fresh temporary folder with the example config; talks to nothing but
  127.0.0.1. No DPS, no key, no fiscal document. The folder is removed at the end unless
  -Keep is given.

  Exists because the first Windows build (2026-12-06) died on `prro.exe --help` with a main-
  thread stack overflow — nothing had ever run the binary on Windows. CI runs this script on a
  Windows runner (.github/workflows/windows-smoke.yml).

.PARAMETER Exe
  Path to prro.exe.

.PARAMETER ExampleConfig
  Path to rust/prro/etc/prro.example.toml.

.PARAMETER Port
  Loopback port for the ingress listener. Default 18080.

.PARAMETER Keep
  Leave the working folder in place and print where it is.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [Parameter(Mandatory = $true)][string]$ExampleConfig,
    [int]$Port = 18080,
    [switch]$Keep
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Exe = (Resolve-Path -LiteralPath $Exe).Path
$ExampleConfig = (Resolve-Path -LiteralPath $ExampleConfig).Path
$FiscalNumber = '4000000001'   # the example config's listener

$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-gateway-smoke-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path (Join-Path $work 'var') | Out-Null
$config = Join-Path $work 'prro.toml'
$text = [IO.File]::ReadAllText($ExampleConfig)
if ($text -notmatch 'port = 8080') { throw "the example config no longer has 'port = 8080' - update this script" }
# The example's placeholder endpoint is an unknown remote host, and the smoke adds a TEST register:
# the gateway refuses that pair at start (test registers work with the demo server or a local
# address only). Point this run at a closed local port - unreachable, but of the right kind.
if ($text -notmatch [regex]::Escape('endpoint = "https://dps.example.invalid:9443"')) { throw "the example config no longer has the placeholder DPS endpoint - update this script" }
$text = $text.Replace('endpoint = "https://dps.example.invalid:9443"', 'endpoint = "http://127.0.0.1:9"')
[IO.File]::WriteAllText($config, $text.Replace('port = 8080', "port = $Port"))

$failures = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

# Run prro.exe with arguments in the working folder; returns exit code and combined output.
function Invoke-Prro([string[]]$Arguments) {
    $out = Join-Path $work 'out.txt'
    $err = Join-Path $work 'err.txt'
    $p = Start-Process -FilePath $Exe -ArgumentList $Arguments -WorkingDirectory $work -NoNewWindow -Wait -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError $err
    $text = ([IO.File]::ReadAllText($out) + [IO.File]::ReadAllText($err))
    return @{ Code = $p.ExitCode; Text = $text }
}

$server = $null
$serviceName = 'PrroSmoke' + (Get-Random -Maximum 1000000)
$serviceInstalled = $false
try {
    $r = Invoke-Prro @('--help')
    Check 'prro.exe --help exits 0 (no stack overflow at start)' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    Check '--help lists the serve command' ($r.Text -match '(?m)^\s+serve\s')

    $r = Invoke-Prro @('version')
    Check 'version exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"

    $r = Invoke-Prro @('migrate', '--config', 'prro.toml')
    Check 'migrate exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    Check 'both databases were created' ((Test-Path (Join-Path $work 'var\prro.sqlite3')) -and (Test-Path (Join-Path $work 'var\prro_secure.sqlite3')))

    $r = Invoke-Prro @('doctor', '--config', 'prro.toml')
    Check 'doctor: all local checks passed' (($r.Code -eq 0) -and ($r.Text -match 'ALL LOCAL CHECKS PASSED')) "exit=$($r.Code) $($r.Text)"

    $r = Invoke-Prro @('admin', 'add-fn', '--config', 'prro.toml', '--fn', $FiscalNumber, '--tax-number', '12345678', '--fiscal-mode', 'test', '--org-name', 'Smoke', '--point-name', 'Till-1', '--org-address', 'Nowhere')
    Check 'admin add-fn exits 0' (($r.Code -eq 0) -and ($r.Text -match 'add-fn: OK')) "exit=$($r.Code) $($r.Text)"

    $r = Invoke-Prro @('admin', 'add-fn', '--config', 'prro.toml', '--fn', $FiscalNumber, '--tax-number', '12345678', '--fiscal-mode', 'test', '--org-name', 'Smoke', '--point-name', 'Till-1', '--org-address', 'Nowhere')
    Check 'adding the same fiscal number twice is refused' ($r.Code -ne 0) "exit=$($r.Code)"

    # serve: start, wait for the listener, ask for the status, stop.
    $serveOut = Join-Path $work 'serve.out.txt'
    $serveErr = Join-Path $work 'serve.err.txt'
    $server = Start-Process -FilePath $Exe -ArgumentList @('serve', '--config', 'prro.toml') -WorkingDirectory $work `
        -NoNewWindow -PassThru -RedirectStandardOutput $serveOut -RedirectStandardError $serveErr
    $status = $null
    $url = "http://127.0.0.1:$Port/v1/status/$FiscalNumber"
    for ($i = 0; $i -lt 60 -and $null -eq $status -and -not $server.HasExited; $i++) {
        Start-Sleep -Milliseconds 500
        try { $status = Invoke-RestMethod -Uri $url -TimeoutSec 5 } catch { $status = $null }
    }
    Check 'serve stays up' (-not $server.HasExited) ("exited: " + $(if ($server.HasExited) { [IO.File]::ReadAllText($serveOut) + [IO.File]::ReadAllText($serveErr) } else { '' }))
    Check 'GET /v1/status answers' ($null -ne $status)
    if ($null -ne $status) {
        Check 'status names the fiscal number' ($status.fiscal_number -eq $FiscalNumber)
        Check 'a fresh register is ONLINE with a CLOSED shift' (($status.node_mode -eq 'ONLINE') -and ($status.shift_state -eq 'CLOSED')) "node_mode=$($status.node_mode) shift_state=$($status.shift_state)"
    }

    # An unknown ingress source must be refused by the router, not crash it.
    $code = 0
    try {
        Invoke-WebRequest -Uri "http://127.0.0.1:$Port/v1/ingress/no-such-source" -Method Post -Body '{}' -ContentType 'application/json' -TimeoutSec 5 -UseBasicParsing | Out-Null
    } catch {
        if ($null -ne $_.Exception.Response) { $code = [int]$_.Exception.Response.StatusCode }
    }
    Check 'an unknown ingress source is answered 404' ($code -eq 404) "http=$code"
    Check 'serve is still up after the requests' (-not $server.HasExited)

    # ── the gateway as a Windows service ─────────────────────────────────────────────
    # The console copy holds the database; end it first (a hard stop, see below).
    Stop-Process -Id $server.Id -Force
    $server.WaitForExit(10000) | Out-Null
    $server = $null

    $r = Invoke-Prro @('service', 'run', '--config', 'prro.toml')
    Check 'service run from a console is refused with an explanation' (($r.Code -ne 0) -and ($r.Text -match 'service manager')) "exit=$($r.Code) $($r.Text)"

    $r = Invoke-Prro @('service', 'install', '--config', 'no-such.toml', '--name', $serviceName)
    Check 'service install without a config is refused' (($r.Code -ne 0) -and ($r.Text -match 'does not exist')) "exit=$($r.Code) $($r.Text)"

    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $isAdmin = ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    if (-not $isAdmin) {
        Write-Host '  skip  the service checks need an administrator (CI runs them)'
    } else {
        $r = Invoke-Prro @('service', 'install', '--config', 'prro.toml', '--name', $serviceName)
        Check 'service install exits 0' (($r.Code -eq 0) -and ($r.Text -match 'SERVICE_INSTALLED OK')) "exit=$($r.Code) $($r.Text)"
        $serviceInstalled = ($r.Code -eq 0)

        $r = Invoke-Prro @('service', 'install', '--config', 'prro.toml', '--name', $serviceName)
        Check 'installing the same service twice is refused' (($r.Code -ne 0) -and ($r.Text -match 'already installed')) "exit=$($r.Code) $($r.Text)"

        $registered = Get-CimInstance Win32_Service -Filter "Name='$serviceName'"
        Check 'the service starts with Windows' (($null -ne $registered) -and ($registered.StartMode -eq 'Auto')) "StartMode=$($registered.StartMode)"
        Check 'the service runs the gateway from this config' (($null -ne $registered) -and ($registered.PathName -match 'service run --config') -and ($registered.PathName -match [regex]::Escape($config))) "PathName=$($registered.PathName)"

        Start-Service -Name $serviceName
        $status = $null
        for ($i = 0; $i -lt 60 -and $null -eq $status; $i++) {
            Start-Sleep -Milliseconds 500
            try { $status = Invoke-RestMethod -Uri $url -TimeoutSec 5 } catch { $status = $null }
        }
        Check 'the service answers GET /v1/status' (($null -ne $status) -and ($status.fiscal_number -eq $FiscalNumber))
        Check 'the service is reported as running' ((Get-Service -Name $serviceName).Status -eq 'Running')

        # The stop a console run of this script cannot deliver: graceful, through the service manager.
        Stop-Service -Name $serviceName
        (Get-Service -Name $serviceName).WaitForStatus('Stopped', [TimeSpan]::FromSeconds(120))
        $stopped = Get-CimInstance Win32_Service -Filter "Name='$serviceName'"
        Check 'the service stops when asked' ($stopped.State -eq 'Stopped') "State=$($stopped.State)"
        Check 'the stop is graceful (exit code 0)' ($stopped.ExitCode -eq 0) "ExitCode=$($stopped.ExitCode) ServiceSpecificExitCode=$($stopped.ServiceSpecificExitCode)"

        $logFiles = @(Get-ChildItem -Path (Join-Path $work 'logs') -Filter 'prro-service-*.log' -ErrorAction SilentlyContinue)
        $logText = ($logFiles | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
        Check 'the service writes its log beside the config' ($logFiles.Count -ge 1)
        Check 'the log has the start and the graceful stop' (($logText -match 'service starting') -and ($logText -match 'service stopped') -and ($logText -match 'exit_code=0')) $logText

        # After a graceful stop nothing holds the database.
        $r = Invoke-Prro @('migrate', '--config', 'prro.toml')
        Check 'the stopped service released the database' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"

        # A service that cannot boot stops by itself with an error, and says why in its log.
        $good = [IO.File]::ReadAllText($config)
        [IO.File]::WriteAllText($config, "this is not a config`n")
        Start-Service -Name $serviceName -ErrorAction SilentlyContinue
        $refused = $null
        for ($i = 0; $i -lt 60; $i++) {
            Start-Sleep -Milliseconds 500
            $refused = Get-CimInstance Win32_Service -Filter "Name='$serviceName'"
            if ($refused.State -eq 'Stopped') { break }
        }
        [IO.File]::WriteAllText($config, $good)
        Check 'a service with a broken config stops by itself with an error' (($refused.State -eq 'Stopped') -and (($refused.ExitCode -ne 0) -or ($refused.ServiceSpecificExitCode -ne 0))) "State=$($refused.State) ExitCode=$($refused.ExitCode) Specific=$($refused.ServiceSpecificExitCode)"
        $logText = (Get-ChildItem -Path (Join-Path $work 'logs') -Filter 'prro-service-*.log' | ForEach-Object { [IO.File]::ReadAllText($_.FullName) }) -join "`n"
        Check 'the log says the boot failed' ($logText -match 'boot failed') $logText

        # Uninstall stops a running service and takes it off the list; the data stays.
        Start-Service -Name $serviceName
        (Get-Service -Name $serviceName).WaitForStatus('Running', [TimeSpan]::FromSeconds(60))
        $r = Invoke-Prro @('service', 'uninstall', '--name', $serviceName)
        Check 'service uninstall exits 0' (($r.Code -eq 0) -and ($r.Text -match 'SERVICE_UNINSTALLED OK')) "exit=$($r.Code) $($r.Text)"
        Check 'the service is gone' ($null -eq (Get-Service -Name $serviceName -ErrorAction SilentlyContinue))
        if ($r.Code -eq 0) { $serviceInstalled = $false }
        Check 'the databases are still there' ((Test-Path (Join-Path $work 'var\prro.sqlite3')) -and (Test-Path (Join-Path $work 'var\prro_secure.sqlite3')))

        $r = Invoke-Prro @('service', 'uninstall', '--name', $serviceName)
        Check 'uninstalling a service that is not there is refused' (($r.Code -ne 0) -and ($r.Text -match 'not installed')) "exit=$($r.Code) $($r.Text)"
    }
}
finally {
    if ($serviceInstalled) {
        # Whatever happened above, do not leave the service behind.
        & sc.exe stop $serviceName | Out-Null
        Start-Sleep -Seconds 5
        & sc.exe delete $serviceName | Out-Null
    }
    if ($null -ne $server -and -not $server.HasExited) {
        # A hard stop: this script cannot deliver Ctrl+C to the child. Graceful shutdown on
        # Windows is NOT covered here.
        Stop-Process -Id $server.Id -Force
        $server.WaitForExit(10000) | Out-Null
    }
    if ($Keep) {
        Write-Host "Working folder kept: $work"
    } else {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "GATEWAY SMOKE FAILED: $failures check(s)."
    exit 1
}
Write-Host 'Gateway smoke passed.'
