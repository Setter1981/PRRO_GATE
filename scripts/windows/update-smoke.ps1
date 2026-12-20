<#
.SYNOPSIS
  Self-update smoke on Windows: a RUNNING gateway (version N) takes a signed package
  (version N+1), pre-flights it, replaces its own prro.exe and comes back as N+1; a package
  that fails the pre-flight changes nothing. With -Service the same happens under the Windows
  service manager (needs an administrator).

.DESCRIPTION
  Why this exists: the Windows half of the self-update is the part Linux cannot test - a
  running prro.exe replaced by two renames, the pre-flight run from prro.new.exe, the
  hand-over to the new program, and (as a service) the detached helper that starts the service
  again. Until this script nothing had ever executed that code.

  Works in a fresh temporary folder; talks to nothing but 127.0.0.1 (the release files are
  served by a tiny HTTP server inside this script). No tax service, no cashier key, no fiscal
  document. The release is signed with two keys generated here (the first signs, the second
  countersigns into manifest.json.sig2); the gateway trusts them only because both builds are
  TEST builds (feature test-support: PRRO_TEST_RELEASE_PUBLIC_KEY for the first key,
  PRRO_TEST_RELEASE_ROOT for the two-key trust root). A shipped build has no such switch.

  The second signature is REQUIRED: before the second file is published the running gateway
  must answer that the release waits (nothing downloaded), and take it at the next check once
  the file is there - with no restart in between.

  The release is staged by a check of the running service (its own automatic install switched
  off meanwhile) and installed at the NEXT START of the service, before it serves: the service
  is stopped, the switch put back on with the service stopped, and the service started.

  The bad cases, as a console process and under the service manager:
  * the ROLLBACK - a new program that passes the pre-flight but does not come up (the test
    builds' seam: while the file PRRO_TEST_START_FAILS_FLAG names exists, a start that awaits
    confirmation fails as a start that cannot boot does). Each failed start is one attempt and
    hands over to itself again; the start past the third puts the databases and the old
    program back (two renames on Windows) and the old version serves again - as a service,
    started by the start-again helper. The package is then remembered as failed and the next
    check does not take it; `check --retry-failed` takes it once more and, the flag file gone,
    it comes up;
  * a pre-flight that HANGS (update_sleeper.exe signed as a release; the gateway installed
    before it read a short preflight_timeout_secs at its start) - killed, nothing changed; the
    port answers 503 GATEWAY_UPDATING while it hangs and the real answer after;
  * a package that fails the pre-flight - nothing changed.

  NOT covered (known gap): the 300-second deadline of the start-again helper (`prro service
  start-again` giving up when the service never reaches "stopped"), and a start that cannot
  start the helper at all.

.PARAMETER OldExe
  The gateway build that runs first (version N), built with --features test-support.

.PARAMETER NewExe
  The gateway build the update installs (version N+1), same features, same target.

.PARAMETER SignExe
  The release tool (examples/update_sign), built for Windows.

.PARAMETER SleeperExe
  A program that only sleeps (examples/update_sleeper), built for Windows: the package whose
  pre-flight hangs.

.PARAMETER ExampleConfig
  Path to rust/prro/etc/prro.example.toml.

.PARAMETER NewVersion
  The version NewExe reports. Default 0.2.2 (the patch number of rust/prro/Cargo.toml
  raised by one; CI passes it explicitly).

.PARAMETER Target
  The target triple both builds were made for. Default x86_64-pc-windows-gnu.

.PARAMETER Service
  Run the update under a temporary Windows service instead of a console process.

.PARAMETER Keep
  Leave the working folder in place and print where it is.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$OldExe,
    [Parameter(Mandatory = $true)][string]$NewExe,
    [Parameter(Mandatory = $true)][string]$SignExe,
    [Parameter(Mandatory = $true)][string]$SleeperExe,
    [Parameter(Mandatory = $true)][string]$ExampleConfig,
    [string]$NewVersion = '0.2.2',
    [string]$Target = 'x86_64-pc-windows-gnu',
    [int]$Port = 18090,
    [int]$HttpPort = 18091,
    [switch]$Service,
    [switch]$Keep
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$OldExe = (Resolve-Path -LiteralPath $OldExe).Path
$NewExe = (Resolve-Path -LiteralPath $NewExe).Path
$SignExe = (Resolve-Path -LiteralPath $SignExe).Path
$SleeperExe = (Resolve-Path -LiteralPath $SleeperExe).Path
$ExampleConfig = (Resolve-Path -LiteralPath $ExampleConfig).Path
$FiscalNumber = '4000000001'   # the example config's listener
$HangTimeoutSecs = 20          # the pre-flight timeout of the program that meets the hanging package

$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-update-smoke-' + [Guid]::NewGuid().ToString('N'))
$bin = Join-Path $work 'bin'
$rel = Join-Path $work 'www\rel'
New-Item -ItemType Directory -Force -Path (Join-Path $work 'var'), $bin, $rel | Out-Null
$exe = Join-Path $bin 'prro.exe'
Copy-Item -LiteralPath $OldExe -Destination $exe
$config = Join-Path $work 'prro.toml'
$stateFile = "$exe.update-state.json"
$startFailsFlag = Join-Path $work 'start-fails.flag'
$url = "http://127.0.0.1:$Port/v1/status/$FiscalNumber"

$text = [IO.File]::ReadAllText($ExampleConfig)
if ($text -notmatch 'port = 8080') { throw "the example config no longer has 'port = 8080' - update this script" }
if ($text -notmatch [regex]::Escape('endpoint = "https://dps.example.invalid:9443"')) { throw "the example config no longer has the placeholder DPS endpoint - update this script" }
if ($text -notmatch [regex]::Escape('db_path = "var/prro.sqlite3"')) { throw "the example config no longer has db_path = var/prro.sqlite3 - update this script (the staging folder is looked for beside it)" }
if ($text -match '(?m)^\[updates\]') { throw "the example config now has an [updates] section - update this script" }
$text = $text.Replace('endpoint = "https://dps.example.invalid:9443"', 'endpoint = "http://127.0.0.1:9"').Replace('port = 8080', "port = $Port")
$restart = 'respawn'
$text += "`n[updates]`nenabled = true`nmanifest_url = `"http://127.0.0.1:$HttpPort/rel/manifest.json`"`ncheck_interval_secs = 3600`nrestart = `"$restart`"`n"
[IO.File]::WriteAllText($config, $text)
$configText = $text   # rewritten later with a short pre-flight timeout (each start reads it)

$failures = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

function Invoke-Tool([string]$File, [string[]]$Arguments) {
    $out = Join-Path $work 'out.txt'
    $err = Join-Path $work 'err.txt'
    $p = Start-Process -FilePath $File -ArgumentList $Arguments -WorkingDirectory $work -NoNewWindow -Wait -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError $err
    return @{ Code = $p.ExitCode; Text = ([IO.File]::ReadAllText($out) + [IO.File]::ReadAllText($err)) }
}
function Invoke-Prro([string[]]$Arguments) { return Invoke-Tool $exe $Arguments }

function Get-Status {
    try { return Invoke-RestMethod -Uri $url -TimeoutSec 5 } catch { return $null }
}
# The status route's answer in one line: '200', or '<code> <error_code> <Retry-After>' for a
# refusal (e.g. '503 GATEWAY_UPDATING 30'), or '' when nothing answered. A raw HTTP/1.1 GET
# over a socket: the same on Windows PowerShell 5.1 and PowerShell 7 (whose web cmdlets throw
# different exceptions for a 503).
function Get-StatusAnswer {
    $client = $null
    $text = ''
    try {
        $client = New-Object System.Net.Sockets.TcpClient
        $client.ReceiveTimeout = 5000
        $client.SendTimeout = 5000
        $client.Connect('127.0.0.1', $Port)
        $stream = $client.GetStream()
        $request = [System.Text.Encoding]::ASCII.GetBytes("GET /v1/status/$FiscalNumber HTTP/1.1`r`nHost: 127.0.0.1`r`nConnection: close`r`n`r`n")
        $stream.Write($request, 0, $request.Length)
        $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::UTF8)
        $text = $reader.ReadToEnd()
    } catch {
        return ''
    } finally {
        if ($null -ne $client) { $client.Close() }
    }
    if ($text -notmatch '^HTTP/1\.\d (\d{3})') { return '' }
    $code = $Matches[1]
    if ($code -eq '200') { return '200' }
    $machine = ''
    if ($text -match '"error_code"\s*:\s*"([A-Z_]+)"') { $machine = $Matches[1] }
    $after = ''
    if ($text -match '(?im)^Retry-After:\s*(\d+)') { $after = $Matches[1] }
    return ("$code $machine $after").Trim()
}
function Wait-Serving([int]$Seconds) {
    for ($i = 0; $i -lt ($Seconds * 2); $i++) {
        $s = Get-Status
        if ($null -ne $s) { return $s }
        Start-Sleep -Milliseconds 500
    }
    return $null
}
function Get-RunningVersion {
    $r = Invoke-Prro @('version')
    if ($r.Text -match 'prro\s+(\d+\.\d+\.\d+)') { return $Matches[1] }
    return "?($($r.Text.Trim()))"
}
function Get-Phase {
    if (-not (Test-Path -LiteralPath $stateFile)) { return '(no state file)' }
    try { return ([IO.File]::ReadAllText($stateFile) | ConvertFrom-Json).phase } catch { return "(unreadable: $($_.Exception.Message))" }
}
function Get-StateText {
    if (Test-Path -LiteralPath $stateFile) { return [IO.File]::ReadAllText($stateFile) }
    return '(no state file)'
}
function Get-State {
    if (-not (Test-Path -LiteralPath $stateFile)) { return $null }
    try { return ([IO.File]::ReadAllText($stateFile) | ConvertFrom-Json) } catch { return $null }
}
function Get-Sha256([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return "(no $Path)" }
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
}
# Waits (up to 3 min) until the state file says $Phase for the release $Version and the
# register answers again.
function Wait-Settled([string]$Phase, [string]$Version) {
    for ($i = 0; $i -lt 360; $i++) {
        Start-Sleep -Milliseconds 500
        $s = Get-State
        if (($null -ne $s) -and ($s.phase -eq $Phase) -and ($s.to_version -eq $Version) -and ($null -ne (Get-Status))) { return $true }
    }
    return $false
}
function Get-GatewayProcesses {
    return @(Get-CimInstance Win32_Process -Filter "Name='prro.exe'" | Where-Object { $_.ExecutablePath -eq $exe })
}
# A log the serving process still holds open: read it without asking for exclusive access.
function Read-Shared([string]$Path) {
    try {
        $fs = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
        try { return (New-Object IO.StreamReader($fs)).ReadToEnd() } finally { $fs.Close() }
    } catch { return "(cannot read ${Path}: $($_.Exception.Message))" }
}
function Get-Logs {
    $parts = @()
    foreach ($f in @('serve.out.txt', 'serve.err.txt')) {
        $p = Join-Path $work $f
        if (Test-Path -LiteralPath $p) { $parts += (Read-Shared $p) }
    }
    $logDir = Join-Path $work 'logs'
    if (Test-Path -LiteralPath $logDir) {
        Get-ChildItem -Path $logDir -Filter '*.log' | ForEach-Object { $parts += (Read-Shared $_.FullName) }
    }
    $all = ($parts -join "`n")
    if ($all.Length -gt 6000) { return $all.Substring($all.Length - 6000) }
    return $all
}

# A release: sign $Package as $Version and put manifest + signature + package where the HTTP
# server serves them. The second signature file of an earlier release is removed (it is over
# another manifest); with $SecondKeyFile the new manifest is countersigned at once, without it
# the release is left waiting for Add-SecondSignature.
function Publish-Release([string]$Package, [string]$Version, [string]$KeyFile, [string]$SecondKeyFile = '') {
    Copy-Item -LiteralPath $Package -Destination (Join-Path $rel 'pkg.exe') -Force
    Remove-Item -LiteralPath (Join-Path $rel 'manifest.json.sig2') -Force -ErrorAction SilentlyContinue
    $signed = Invoke-Tool $SignExe @('sign', '--key', $KeyFile, '--package', (Join-Path $rel 'pkg.exe'), '--version', $Version,
        '--urgency', 'urgent', '--target', $Target, '--out-dir', $rel, '--url', 'pkg.exe')
    if (($signed.Code -ne 0) -or ($SecondKeyFile -eq '')) { return $signed }
    return Add-SecondSignature $SecondKeyFile
}

# The second signature of the release being served: one more line, by another key, over the
# same manifest, in manifest.json.sig2.
function Add-SecondSignature([string]$SecondKeyFile) {
    return Invoke-Tool $SignExe @('countersign', '--key', $SecondKeyFile, '--manifest', (Join-Path $rel 'manifest.json'),
        '--append', (Join-Path $rel 'manifest.json.sig2'))
}

$httpJob = $null
$server = $null
$serviceName = 'PrroUpdateSmoke' + (Get-Random -Maximum 1000000)
$serviceInstalled = $false
try {
    # --- the release files over loopback HTTP ---------------------------------------------
    $httpJob = Start-Job -ArgumentList (Join-Path $work 'www'), $HttpPort -ScriptBlock {
        param($root, $port)
        $listener = New-Object System.Net.Sockets.TcpListener ([System.Net.IPAddress]::Loopback, $port)
        $listener.Start()
        while ($true) {
            # Polled, not a blocking accept: a job stuck inside AcceptTcpClient cannot be
            # stopped, and the script then never ends (seen under the service run).
            if (-not $listener.Pending()) { Start-Sleep -Milliseconds 50; continue }
            $client = $listener.AcceptTcpClient()
            try {
                $stream = $client.GetStream()
                $reader = New-Object System.IO.StreamReader($stream, [System.Text.Encoding]::ASCII, $false, 8192, $true)
                $requestLine = $reader.ReadLine()
                while ($true) { $h = $reader.ReadLine(); if ([string]::IsNullOrEmpty($h)) { break } }
                $path = ''
                if ($requestLine -match '^GET\s+(\S+)') { $path = $Matches[1].Split('?')[0] }
                $file = Join-Path $root ($path.TrimStart('/').Replace('/', '\'))
                if (($path -notmatch '\.\.') -and (Test-Path -LiteralPath $file -PathType Leaf)) {
                    $body = [System.IO.File]::ReadAllBytes($file)
                    $head = [System.Text.Encoding]::ASCII.GetBytes("HTTP/1.1 200 OK`r`nContent-Type: application/octet-stream`r`nContent-Length: $($body.Length)`r`nConnection: close`r`n`r`n")
                    $stream.Write($head, 0, $head.Length)
                    $stream.Write($body, 0, $body.Length)
                } else {
                    $head = [System.Text.Encoding]::ASCII.GetBytes("HTTP/1.1 404 Not Found`r`nContent-Length: 0`r`nConnection: close`r`n`r`n")
                    $stream.Write($head, 0, $head.Length)
                }
                $stream.Flush()
            } catch { } finally { $client.Close() }
        }
    }

    # --- a test release key; both builds trust it through the test-only switch -------------
    $keyFile = Join-Path $work 'release-key.pk8'
    $r = Invoke-Tool $SignExe @('keygen', '--out', $keyFile)
    $publicKey = ''
    if ($r.Text -match 'public key:\s*([0-9a-fA-F]{64})') { $publicKey = $Matches[1] }
    Check 'the release tool makes a key pair' (($r.Code -eq 0) -and ($publicKey.Length -eq 64)) "exit=$($r.Code) $($r.Text)"
    $env:PRRO_TEST_RELEASE_PUBLIC_KEY = $publicKey
    # The second key, and the two-key trust root the second signature is judged against.
    $secondKeyFile = Join-Path $work 'release-key-2.pk8'
    $r = Invoke-Tool $SignExe @('keygen', '--out', $secondKeyFile)
    $secondPublicKey = ''
    if ($r.Text -match 'public key:\s*([0-9a-fA-F]{64})') { $secondPublicKey = $Matches[1] }
    Check 'the release tool makes a second, different key pair' (($r.Code -eq 0) -and ($secondPublicKey.Length -eq 64) -and ($secondPublicKey -ne $publicKey)) "exit=$($r.Code) $($r.Text)"
    $trustRoot = "$publicKey,$secondPublicKey"
    $env:PRRO_TEST_RELEASE_ROOT = $trustRoot
    # The test builds' seam for a start that does not come up: inert until the file exists.
    $env:PRRO_TEST_START_FAILS_FLAG = $startFailsFlag

    $oldVersion = Get-RunningVersion
    Check "the old build runs (version $oldVersion)" ($oldVersion -match '^\d+\.\d+\.\d+$')
    Check 'the new build is a later version' ($oldVersion -ne $NewVersion) "old=$oldVersion new=$NewVersion"

    $r = Publish-Release $NewExe $NewVersion $keyFile
    Check "the release tool signs version $NewVersion" (($r.Code -eq 0) -and (Test-Path (Join-Path $rel 'manifest.json')) -and (Test-Path (Join-Path $rel 'manifest.json.sig'))) "exit=$($r.Code) $($r.Text)"

    $r = Invoke-Prro @('migrate', '--config', 'prro.toml')
    Check 'migrate exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'add-fn', '--config', 'prro.toml', '--fn', $FiscalNumber, '--tax-number', '12345678', '--fiscal-mode', 'test')
    Check 'admin add-fn exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"

    # --- start the old version --------------------------------------------------------------
    if ($Service) {
        $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
        $isAdmin = ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
        if (-not $isAdmin) { throw '-Service needs an administrator (the service manager)' }
        $r = Invoke-Prro @('service', 'install', '--config', 'prro.toml', '--name', $serviceName)
        Check 'service install exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
        $serviceInstalled = ($r.Code -eq 0)
        # The service's own environment: the test release key (removed with the service).
        New-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\$serviceName" -Name 'Environment' -PropertyType MultiString `
            -Value @("PRRO_TEST_RELEASE_PUBLIC_KEY=$publicKey", "PRRO_TEST_RELEASE_ROOT=$trustRoot", "PRRO_TEST_START_FAILS_FLAG=$startFailsFlag") -Force | Out-Null
        Start-Service -Name $serviceName
    } else {
        $server = Start-Process -FilePath $exe -ArgumentList @('serve', '--config', 'prro.toml') -WorkingDirectory $work `
            -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $work 'serve.out.txt') -RedirectStandardError (Join-Path $work 'serve.err.txt')
    }
    $status = Wait-Serving 60
    Check 'the old version serves' ($null -ne $status) (Get-Logs)
    $pidsBefore = @(Get-GatewayProcesses | ForEach-Object { $_.ProcessId })

    # --- one signature is not enough: the release waits, nothing is taken ---------------------
    $staging = Join-Path $work 'var\updates'   # the default: beside the database (db_path = var/…)
    $r = Invoke-Prro @('admin', 'update', 'check', '--config', 'prro.toml')
    Check 'with one signature the check answers that the release waits' (($r.Code -ne 0) -and ($r.Text -match 'waits for the second signature \(missing\)')) "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'status', '--config', 'prro.toml')
    Check 'update status says the install waits for the second signature' ($r.Text -match "install=$([regex]::Escape($NewVersion)) waits for the second signature") "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'install', '--config', 'prro.toml')
    Check 'update install is refused while the release waits (exit 77)' ($r.Code -eq 77) "exit=$($r.Code) $($r.Text)"
    $taken = @(Get-ChildItem -LiteralPath $staging -File -Recurse -ErrorAction SilentlyContinue)
    Check 'nothing of the waiting release was downloaded' ($taken.Count -eq 0) ($taken | ForEach-Object { $_.FullName } | Out-String)
    Check "prro.exe is still version $oldVersion while the release waits" ((Get-RunningVersion) -eq $oldVersion)
    Check 'the service serves while the release waits' ($null -ne (Get-Status))

    # --- the second signature is published; the SAME running gateway takes the release --------
    # Automatic install off first: the running service's own loop must not take the release
    # before the restart below (the release is to be installed at the NEXT START).
    $r = Invoke-Prro @('admin', 'update', 'auto', 'off', '--config', 'prro.toml')
    Check 'update auto off exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    $r = Add-SecondSignature $secondKeyFile
    Check 'the release tool adds the second signature' (($r.Code -eq 0) -and (Test-Path (Join-Path $rel 'manifest.json.sig2'))) "exit=$($r.Code) $($r.Text)"

    # --- check, then RESTART: the staged release is installed at the next start, before the --
    # service serves - a new program that passes the pre-flight, does NOT come up.
    # The flag file switches the test builds' seam on: every start of the new program fails as
    # a start that cannot boot does, after its attempt is counted.
    New-Item -ItemType File -Force -Path $startFailsFlag | Out-Null
    $r = Invoke-Prro @('admin', 'update', 'check', '--config', 'prro.toml')
    Check 'update check exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'status', '--config', 'prro.toml')
    Check "update status names the staged version $NewVersion" (($r.Code -eq 0) -and ($r.Text -match [regex]::Escape($NewVersion))) "exit=$($r.Code) $($r.Text)"
    # Also what makes "nothing was downloaded" above a real check: this IS the folder.
    $taken = @(Get-ChildItem -LiteralPath $staging -File -Recurse -ErrorAction SilentlyContinue)
    Check 'with two signatures the package is downloaded into the staging folder' ($taken.Count -ge 1) "folder=$staging"
    Check 'the staged release keeps its signed files on disk' (Test-Path -LiteralPath (Join-Path $staging 'staged\manifest.json')) "folder=$staging"
    Check 'the service still serves after the check' ($null -ne (Get-Status))
    Check 'nothing was installed while the service ran' ((Get-Phase) -eq '(no state file)') (Get-StateText)

    # Stop the service, switch automatic install on again (in its database), start it.
    if ($Service) {
        Stop-Service -Name $serviceName
        (Get-Service -Name $serviceName).WaitForStatus('Stopped', [TimeSpan]::FromSeconds(120))
    } else {
        foreach ($p in (Get-GatewayProcesses)) { Stop-Process -Id $p.ProcessId -Force }
        for ($i = 0; ($i -lt 60) -and (@(Get-GatewayProcesses).Count -gt 0); $i++) { Start-Sleep -Milliseconds 500 }
    }
    Check 'the service is stopped' (@(Get-GatewayProcesses).Count -eq 0)
    $r = Invoke-Prro @('admin', 'update', 'auto', 'on', '--config', 'prro.toml')
    Check 'update auto on with the service stopped exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    if ($Service) {
        Start-Service -Name $serviceName
    } else {
        $server = Start-Process -FilePath $exe -ArgumentList @('serve', '--config', 'prro.toml') -WorkingDirectory $work `
            -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $work 'serve.out.txt') -RedirectStandardError (Join-Path $work 'serve.err.txt')
    }
    # The start installs it before it serves: the state file names the release at once.
    $began = $false
    for ($i = 0; ($i -lt 120) -and (-not $began); $i++) {
        $s = Get-State
        if (($null -ne $s) -and ($s.to_version -eq $NewVersion)) { $began = $true } else { Start-Sleep -Milliseconds 500 }
    }
    Check "the start installs the staged release $NewVersion" $began ("phase=$(Get-Phase)`n$(Get-StateText)`n$(Get-Logs)")
    # Three failed starts, each handing over to itself; the fourth rolls back and the old
    # version starts again.
    $rolledBack = Wait-Settled 'rolled_back' $NewVersion
    Check 'the new program that did not come up is rolled back and the old version serves again' $rolledBack ("phase=$(Get-Phase)`n$(Get-StateText)`n$(Get-Logs)")
    Check 'prro.exe is the old program again, byte for byte' ((Get-Sha256 $exe) -eq (Get-Sha256 $OldExe)) "prro.exe=$(Get-Sha256 $exe) old=$(Get-Sha256 $OldExe)"
    Check 'the program that failed is kept beside it as prro.exe.failed' ((Get-Sha256 "$exe.failed") -eq (Get-Sha256 $NewExe)) "failed=$(Get-Sha256 "$exe.failed") new=$(Get-Sha256 $NewExe)"
    Check 'no prro.exe.previous is left (it was renamed back)' (-not (Test-Path -LiteralPath "$exe.previous"))
    Check 'no half-installed file is left after the rollback' (-not (Test-Path -LiteralPath (Join-Path $bin 'prro.new.exe')))
    Check "prro.exe reports version $oldVersion again" ((Get-RunningVersion) -eq $oldVersion)
    $setAside = @(Get-ChildItem -LiteralPath (Join-Path $work 'var') -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -like '*.before-restore-*' })
    Check 'the live databases the rollback replaced are set aside, not deleted' ($setAside.Count -ge 2) (($setAside | ForEach-Object { $_.Name }) -join ', ')
    $status = Get-Status
    Check 'the old version answers for the same register after the rollback' (($null -ne $status) -and ($status.fiscal_number -eq $FiscalNumber))
    if ($Service) {
        Check 'the service is reported as running after the rollback' ((Get-Service -Name $serviceName).Status -eq 'Running')
    }
    $s = Get-State
    $failed = $null
    if (($null -ne $s) -and ($null -ne $s.PSObject.Properties['failed_package'])) { $failed = $s.failed_package }
    Check 'the package is remembered as rolled back' (($null -ne $failed) -and ($failed.why -eq 'rolled_back') -and ($failed.version -eq $NewVersion)) (Get-StateText)
    $r = Invoke-Prro @('admin', 'update', 'status', '--config', 'prro.toml')
    Check 'update status names the failed package' ($r.Text -match "failed_package=$([regex]::Escape($NewVersion)) ") "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'check', '--config', 'prro.toml')
    Check 'the next check does not take the rolled-back release (exit 69)' (($r.Code -eq 69) -and ($r.Text -match 'not tried again')) "exit=$($r.Code) $($r.Text)"
    Check "prro.exe is still version $oldVersion after that check" ((Get-RunningVersion) -eq $oldVersion)

    # --- the operator asks for one more attempt; the new program now comes up ----------------
    Remove-Item -LiteralPath $startFailsFlag -Force
    # The program installed now reads a short pre-flight timeout at its start (the running one
    # keeps its own) - for the package whose pre-flight hangs, below.
    [IO.File]::WriteAllText($config, $configText + "preflight_timeout_secs = $HangTimeoutSecs`n")
    $r = Invoke-Prro @('admin', 'update', 'check', '--retry-failed', '--config', 'prro.toml')
    Check 'update check --retry-failed takes the release once more' (($r.Code -eq 0) -and ($r.Text -match 'once more')) "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'install', '--config', 'prro.toml')
    Check 'update install is accepted' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"

    # The service stops, backs up, pre-flights prro.new.exe, swaps, and comes back as the new
    # version; `confirmed` is written before it serves.
    $confirmed = $false
    for ($i = 0; $i -lt 360 -and -not $confirmed; $i++) {
        Start-Sleep -Milliseconds 500
        if (((Get-Phase) -eq 'confirmed') -and ($null -ne (Get-Status))) { $confirmed = $true }
    }
    Check 'the update is confirmed and the service serves again' $confirmed ("phase=$(Get-Phase)`n$(Get-StateText)`n$(Get-Logs)")
    $nowVersion = Get-RunningVersion
    Check "prro.exe is now version $NewVersion" ($nowVersion -eq $NewVersion) "version=$nowVersion"
    Check 'the previous program is kept beside it' (Test-Path -LiteralPath "$exe.previous")
    Check 'no half-installed file is left' (-not (Test-Path -LiteralPath (Join-Path $bin 'prro.new.exe')))
    $pidsAfter = @(Get-GatewayProcesses | ForEach-Object { $_.ProcessId })
    Check 'the serving process is a new one' (($pidsAfter.Count -ge 1) -and (@($pidsAfter | Where-Object { $pidsBefore -contains $_ }).Count -eq 0)) "before=$($pidsBefore -join ',') after=$($pidsAfter -join ',')"
    if ($Service) {
        Check 'the service is reported as running' ((Get-Service -Name $serviceName).Status -eq 'Running')
    }
    $status = Get-Status
    Check 'the new version answers for the same register' (($null -ne $status) -and ($status.fiscal_number -eq $FiscalNumber))
    $r = Invoke-Prro @('admin', 'update', 'status', '--config', 'prro.toml')
    Check 'update status answers on the new version' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"

    # --- a package whose pre-flight HANGS: killed at its timeout, nothing changed --------------
    # update_sleeper.exe only sleeps. The program now serving read preflight_timeout_secs =
    # $HangTimeoutSecs at its start: it must kill the pre-flight then and serve again.
    Start-Sleep -Seconds 2   # a later issued_at than the release just installed
    $hangVersion = '9.9.8'
    $r = Publish-Release $SleeperExe $hangVersion $keyFile $secondKeyFile
    Check "the release tool signs a sleeping package as $hangVersion" ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'check', '--config', 'prro.toml')
    Check 'update check takes the sleeping release (it is signed and newer)' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'install', '--config', 'prro.toml')
    Check 'update install is accepted for the sleeping release' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    # While the install runs (its pre-flight hangs for $HangTimeoutSecs s) the port stays bound
    # and refuses with GATEWAY_UPDATING; the real answer comes back after (Wait-Settled).
    $seen = ''
    for ($i = 0; ($i -lt 60) -and ($seen -notmatch '^503 GATEWAY_UPDATING'); $i++) {
        $seen = Get-StatusAnswer
        if ($seen -notmatch '^503 GATEWAY_UPDATING') { Start-Sleep -Milliseconds 250 }
    }
    Check 'while the pre-flight hangs the port answers 503 GATEWAY_UPDATING, Retry-After 30' ($seen -eq '503 GATEWAY_UPDATING 30') "seen=$seen"
    $settled = Wait-Settled 'not_installed' $hangVersion
    Check 'after a pre-flight that hangs the service serves again' $settled ("phase=$(Get-Phase)`n$(Get-StateText)`n$(Get-Logs)")
    $s = Get-State
    Check "the hanging pre-flight is killed at its timeout ($HangTimeoutSecs s) and recorded" (($null -ne $s) -and ([string]$s.last_result -match 'did not finish within')) (Get-StateText)
    Check "prro.exe is still version $NewVersion after the hang" ((Get-RunningVersion) -eq $NewVersion)
    Check 'no half-installed file is left after the hang' (-not (Test-Path -LiteralPath (Join-Path $bin 'prro.new.exe')))
    $sleeping = @(Get-CimInstance Win32_Process -Filter "Name='prro.new.exe'" -ErrorAction SilentlyContinue)
    Check 'the hanging pre-flight is not left running' ($sleeping.Count -eq 0) (($sleeping | ForEach-Object { "$($_.ProcessId) $($_.ExecutablePath)" }) -join ', ')
    if ($Service) {
        Check 'the service is still reported as running after the hang' ((Get-Service -Name $serviceName).Status -eq 'Running')
    }

    # --- a package that fails the pre-flight changes nothing ----------------------------------
    # The release tool itself is a valid program that knows no `update-preflight`: it exits
    # non-zero, and the install must leave the running version in place and serve again.
    Start-Sleep -Seconds 2   # a later issued_at than the release just tried
    $badVersion = '9.9.9'
    $r = Publish-Release $SignExe $badVersion $keyFile $secondKeyFile
    Check "the release tool signs a bad package as $badVersion" ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'check', '--config', 'prro.toml')
    Check 'update check takes the bad release (it is signed and newer)' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    $r = Invoke-Prro @('admin', 'update', 'install', '--config', 'prro.toml')
    Check 'update install is accepted for the bad release' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
    # The state file must name THIS release (the hang above left `not_installed` already).
    $settled = Wait-Settled 'not_installed' $badVersion
    Check 'after a failed pre-flight the service serves again' $settled ("phase=$(Get-Phase)`n$(Get-StateText)`n$(Get-Logs)")
    Check 'the failed pre-flight is recorded as not installed' ((Get-Phase) -eq 'not_installed') (Get-StateText)
    $nowVersion = Get-RunningVersion
    Check "prro.exe is still version $NewVersion" ($nowVersion -eq $NewVersion) "version=$nowVersion"
    Check 'no half-installed file is left after the failure' (-not (Test-Path -LiteralPath (Join-Path $bin 'prro.new.exe')))
    if ($Service) {
        Check 'the service is still reported as running' ((Get-Service -Name $serviceName).Status -eq 'Running')
    }
}
catch {
    Write-Host "  FAIL  the script stopped: $($_.Exception.Message)"
    Write-Host (Get-Logs)
    $failures++
}
finally {
    if ($serviceInstalled) {
        try { Stop-Service -Name $serviceName -ErrorAction SilentlyContinue } catch { }
        try { (Get-Service -Name $serviceName).WaitForStatus('Stopped', [TimeSpan]::FromSeconds(120)) } catch { }
        $r = Invoke-Prro @('service', 'uninstall', '--name', $serviceName)
        Check 'service uninstall exits 0' ($r.Code -eq 0) "exit=$($r.Code) $($r.Text)"
        Check 'the service is gone' ($null -eq (Get-Service -Name $serviceName -ErrorAction SilentlyContinue))
    }
    foreach ($p in (Get-GatewayProcesses)) {
        try { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue } catch { }
    }
    if ($null -ne $httpJob) { Stop-Job -Job $httpJob -ErrorAction SilentlyContinue; Remove-Job -Job $httpJob -Force -ErrorAction SilentlyContinue }
    Remove-Item Env:\PRRO_TEST_RELEASE_PUBLIC_KEY -ErrorAction SilentlyContinue
    Remove-Item Env:\PRRO_TEST_RELEASE_ROOT -ErrorAction SilentlyContinue
    Remove-Item Env:\PRRO_TEST_START_FAILS_FLAG -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 1
    if ($Keep) { Write-Host "working folder kept: $work" }
    else { try { Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue } catch { } }
}

if ($failures -gt 0) {
    Write-Host ""
    Write-Host "UPDATE SMOKE FAILED: $failures check(s)."
    exit 1
}
Write-Host ""
Write-Host "UPDATE SMOKE OK."
exit 0
