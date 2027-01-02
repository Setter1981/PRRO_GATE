<#
.SYNOPSIS
  The rehearsal kit puts its gateway under the Windows service manager and takes it off again.

.DESCRIPTION
  Drives windows/setup/rehearsal.ps1 the way the kit's .cmd files do, in Windows PowerShell 5.1
  (what a register PC has), on script copies re-encoded the way windows/setup/build.sh ships
  them (UTF-8 with a byte-order mark, CRLF):

    GatewaySetup (no operator) -> GatewayServiceOn -> the gateway answers over HTTP ->
    GatewayStart refused -> Status -> GatewayServiceOff -> the data is still there.

  Needs Administrator rights (CI's Windows runner has them); without them it only checks that
  GatewayServiceOn is refused. Works in a fresh temporary folder, talks to 127.0.0.1 only: the
  tax service's address is replaced by a closed local port. No key, no fiscal document.

.PARAMETER Exe
  Path to prro.exe.

.PARAMETER Port
  Loopback port for the gateway. Default 18082.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [int]$Port = 18082
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Exe = (Resolve-Path -LiteralPath $Exe).Path
$source = Join-Path (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)) 'windows\setup'
$FiscalNumber = '4000000001'

$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-kit-service-' + [Guid]::NewGuid().ToString('N'))
$kit = Join-Path $work 'kit'
$data = Join-Path $work 'data'
New-Item -ItemType Directory -Force -Path $kit, $data | Out-Null

# As build.sh ships them: a byte-order mark and CRLF, or PowerShell 5.1 reads the Russian
# text as ANSI.
$bom = New-Object System.Text.UTF8Encoding($true)
foreach ($name in @('rehearsal.ps1', 'rig-mapping.ps1', 'rig-webcheck.ps1', 'rig-trust.ps1', 'rig-mode.ps1')) {
    $text = [IO.File]::ReadAllText((Join-Path $source $name), [Text.Encoding]::UTF8)
    $text = ($text -replace "`r`n", "`n") -replace "`n", "`r`n"
    [IO.File]::WriteAllText((Join-Path $kit $name), $text, $bom)
}

$serviceName = 'PrroKitSmoke' + (Get-Random -Maximum 1000000)
$env:PRRO_RIG_DATA = $data
$env:PRRO_RIG_GATEWAY_EXE = $Exe
$env:PRRO_RIG_DPS_ENDPOINT = 'http://127.0.0.1:9'
$env:PRRO_RIG_SERVICE_NAME = $serviceName
# The kit under test lies in a temporary folder, not in Program Files.
$env:PRRO_RIG_ANY_FOLDER = '1'
# The setup reads WebCheck's settings.ini; never the runner's real %ProgramData%\WebCheck.
$env:PRRO_WEBCHECK_DIR = Join-Path $work 'no-webcheck'

$failures = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

# One action of the kit, in Windows PowerShell 5.1; returns its exit code.
function Invoke-Kit([string[]]$Arguments) {
    $out = Join-Path $work 'kit.out.txt'
    $all = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', ('"' + (Join-Path $kit 'rehearsal.ps1') + '"')) + $Arguments
    $p = Start-Process -FilePath 'powershell.exe' -ArgumentList $all -NoNewWindow -Wait -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError (Join-Path $work 'kit.err.txt')
    return $p.ExitCode
}

$url = "http://127.0.0.1:$Port/v1/status/$FiscalNumber"
function Get-Answer {
    try { return Invoke-RestMethod -Uri $url -TimeoutSec 5 } catch { return $null }
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$isAdmin = ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

try {
    $code = Invoke-Kit @('-Action', 'GatewaySetup', '-GatewayFn', $FiscalNumber, '-TaxNumber', '12345678',
        '-WebCheckFn', '4000000002', '-Port', "$Port", '-SkipOperator', '-Yes')
    Check 'the kit sets the gateway up' ($code -eq 0) "exit=$code"
    Check 'the config and the databases are there' ((Test-Path (Join-Path $data 'gateway\prro.toml')) -and (Test-Path (Join-Path $data 'gateway\var\prro.sqlite3')))
    # The setup ran this prro.exe's migrate and add-fn on that file: its config parser took it.
    $tomlText = if (Test-Path (Join-Path $data 'gateway\prro.toml')) { [IO.File]::ReadAllText((Join-Path $data 'gateway\prro.toml')) } else { '' }
    Check 'the config prro.exe accepted asks for offline codes by itself and names the command API' ($tomlText.Contains('auto_replenish_codes = true') -and $tomlText.Contains('command_url = "http://fs.tax.gov.ua:8609/fs/cmd"'))
    Check 'the config prro.exe accepted names the collector and the update site, updates off' (($tomlText -match '(?ms)^\[telemetry\]$.*?^url = "https://') -and ($tomlText -match '(?ms)^\[updates\]$.*?^enabled = false$'))

    if (-not $isAdmin) {
        $code = Invoke-Kit @('-Action', 'GatewayServiceOn')
        Check 'without an administrator the service is refused' ($code -ne 0) "exit=$code"
        Check 'and nothing was installed' ($null -eq (Get-Service -Name $serviceName -ErrorAction SilentlyContinue))
        Write-Host '  skip  the rest needs an administrator (CI runs it)'
    }
    else {
        $code = Invoke-Kit @('-Action', 'GatewayServiceOn')
        Check 'the kit installs and starts the service' ($code -eq 0) "exit=$code"
        $service = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
        Check 'the service is running' (($null -ne $service) -and ($service.Status -eq 'Running'))
        $answer = Get-Answer
        Check 'the gateway answers GET /v1/status' (($null -ne $answer) -and ($answer.fiscal_number -eq $FiscalNumber))
        # The admin page on the port the kit chose: one GET of its sign-in page, no PIN sent.
        $login = $null
        if ($tomlText -match 'listen = "127\.0\.0\.1:(\d+)"') {
            try { $login = Invoke-WebRequest -Uri "http://127.0.0.1:$($Matches[1])/login" -UseBasicParsing -TimeoutSec 5 } catch { $login = $null }
        }
        Check 'the admin page answers with its sign-in page' (($null -ne $login) -and ([string]$login.Content).Contains('action="/login"'))
        Check 'the service logs into the kit''s data folder' (@(Get-ChildItem -Path (Join-Path $data 'gateway\logs') -Filter 'prro-service-*.log' -ErrorAction SilentlyContinue).Count -ge 1)
        # The gateway folder (ledger, protected store, logs): SYSTEM and Administrators only.
        . (Join-Path $kit 'rig-trust.ps1')
        $access = Get-DirAccess (Join-Path $data 'gateway')
        Check 'the gateway folder is closed to all but SYSTEM and Administrators' (Test-DirAccessMatchesSpec $access (Get-GatewayDirAclSpec)) (($access.entries | ForEach-Object { "$($_.sid):$($_.rights):$($_.inherited)" }) -join ' ')
        Check 'its owner is Administrators' ($access.owner_sid -eq 'S-1-5-32-544') $access.owner_sid
        $db = Get-Acl -LiteralPath (Join-Path $data 'gateway\var\prro.sqlite3')
        Check 'the database inside inherits only that' (@($db.Access | Where-Object { -not $_.IsInherited }).Count -eq 0 -and @($db.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]) | Where-Object { $_.IdentityReference.Value -notin @('S-1-5-18', 'S-1-5-32-544') }).Count -eq 0)
        Check 'the mirror''s folder and the settings are not touched' (-not (Get-Acl -LiteralPath $data).AreAccessRulesProtected)

        $code = Invoke-Kit @('-Action', 'GatewayServiceOn')
        Check 'a second install is refused' ($code -ne 0) "exit=$code"
        $code = Invoke-Kit @('-Action', 'GatewayStart')
        Check 'starting the gateway in a window is refused while it is a service' ($code -ne 0) "exit=$code"
        Check 'the service is still answering' ($null -ne (Get-Answer))
        $code = Invoke-Kit @('-Action', 'Status')
        Check 'the status runs' ($code -eq 0) "exit=$code"
        Check 'the status names the service' ([IO.File]::ReadAllText((Join-Path $work 'kit.out.txt')) -match [regex]::Escape($serviceName))

        $code = Invoke-Kit @('-Action', 'GatewayServiceOff')
        Check 'the kit takes the service off' ($code -eq 0) "exit=$code"
        Check 'the service is gone' ($null -eq (Get-Service -Name $serviceName -ErrorAction SilentlyContinue))
        Check 'nothing answers any more' ($null -eq (Get-Answer))
        Check 'the databases and the log are still there' ((Test-Path (Join-Path $data 'gateway\var\prro.sqlite3')) -and (Test-Path (Join-Path $data 'gateway\logs')))
        $code = Invoke-Kit @('-Action', 'GatewayServiceOff')
        Check 'taking off a service that is not there is not an error' ($code -eq 0) "exit=$code"
    }
}
finally {
    if ($null -ne (Get-Service -Name $serviceName -ErrorAction SilentlyContinue)) {
        # Whatever happened above, do not leave the service behind.
        & sc.exe stop $serviceName | Out-Null
        Start-Sleep -Seconds 5
        & sc.exe delete $serviceName | Out-Null
    }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "KIT SERVICE SMOKE FAILED: $failures check(s)."
    exit 1
}
Write-Host 'Kit service smoke passed.'
