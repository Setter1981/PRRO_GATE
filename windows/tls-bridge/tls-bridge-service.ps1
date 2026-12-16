<#
.SYNOPSIS
  The TLS bridge (tls-bridge.exe) as a Windows service: install it or take it off.

.DESCRIPTION
  Install    copies tls-bridge.exe from this folder to %ProgramFiles%\PrroTlsBridge (where the
             service's own account can read it) and runs
               tls-bridge.exe service install --dir <Dir> --manage-hosts [--trust-file <TrustFile>]
             which registers the service PrroTlsBridge (its own account NT SERVICE\PrroTlsBridge,
             starts with Windows, started again after a failure), makes the keys if <Dir> has
             none, closes <Dir> to ordinary users except its journal (<Dir>\log, readable by any
             user of this PC), and starts it.

             While the service runs it keeps two files that are NOT its own:
               - the hosts file has the line
                   127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal
                 (the one relay-hosts.ps1 writes); without -NoHosts;
               - with -TrustFile, the bridge's CA certificate is in that PEM file of trusted roots
                 (another program's file; an untouched copy <file>.orig-<date> is kept beside it).
             It puts both in when it starts and takes both out when it stops. This script does
             not change either file itself.

  Uninstall  runs tls-bridge.exe service uninstall (stops the service - it takes both back out
             as it stops - takes them out once more, removes the service), then deletes the
             program copy in %ProgramFiles%\PrroTlsBridge. The keys and the journal stay in <Dir>.

  -DryRun    says what would be done; changes nothing and needs no Administrator rights.

  Without -DryRun it asks for Administrator rights itself and goes on in a window of its own
  that stays open. ASCII only, so Windows PowerShell 5.1 reads it right without a byte order mark.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('Install', 'Uninstall')]
    [string]$Action,
    # The bridge's folder (keys and journal). Default: %ProgramData%\PrroTlsBridge.
    [string]$Dir = '',
    # The PEM file of trusted roots the cash-register program reads. Not given: the bridge
    # touches no such file (then add bridge-ca.pem to it by hand: tls-bridge trust-file add).
    [string]$TrustFile = '',
    # Do not let the service keep the hosts line.
    [switch]$NoHosts,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Fail([string]$text) { Write-Host ''; Write-Host "ERROR: $text" -ForegroundColor Red; exit 1 }
function Step([string]$text) { Write-Host ''; Write-Host "== $text" -ForegroundColor Cyan }

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    return ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

$ServiceName = 'PrroTlsBridge'
$KitExe = Join-Path $PSScriptRoot 'tls-bridge.exe'
# In a 32-bit process %ProgramFiles% is "Program Files (x86)"; the real one is wanted.
$ProgramFilesDir = if ($env:ProgramW6432) { $env:ProgramW6432 } else { $env:ProgramFiles }
$InstallDir = Join-Path $ProgramFilesDir 'PrroTlsBridge'
$Exe = Join-Path $InstallDir 'tls-bridge.exe'
if (-not $Dir) { $Dir = Join-Path $env:ProgramData 'PrroTlsBridge' }
$Journal = Join-Path $Dir 'log\tls-bridge.log'

$InstallArguments = @('service', 'install', '--dir', $Dir)
if (-not $NoHosts) { $InstallArguments += '--manage-hosts' }
if ($TrustFile) { $InstallArguments += @('--trust-file', $TrustFile) }

# Can ordinary users (Users, Authenticated Users, Everyone - by SID, so on any language of
# Windows) create or change files in this folder itself? Then anything else in it may have been
# put there by anyone: say so in plain words (a warning, not a refusal - a vendor's folder under
# ProgramData commonly allows it).
function Get-OpenFolderWarning([string]$folder) {
    if (-not $folder -or -not (Test-Path -LiteralPath $folder)) { return $null }
    $open = @('S-1-5-32-545', 'S-1-5-11', 'S-1-1-0')
    # WriteData/CreateFiles, AppendData/CreateDirectories, GENERIC_WRITE, GENERIC_ALL.
    $write = 0x2 -bor 0x4 -bor 0x40000000 -bor 0x10000000
    $acl = Get-Acl -LiteralPath $folder
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -ne [Security.AccessControl.AccessControlType]::Allow) { continue }
        if ($open -notcontains $rule.IdentityReference.Value) { continue }
        if (($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) -ne 0) { continue }
        if (([int64]$rule.FileSystemRights -band $write) -ne 0) {
            return ("WARNING: ordinary users of this PC can create or change files in $folder, where the trusted-roots file lies. " +
                'The bridge compares only with the untouched copy it makes now and records (its SHA-256) in its own closed folder; ' +
                'anything else in that folder may have been put there by anyone - never put back a file from there that the bridge did not name.')
        }
    }
    return $null
}

function Format-Command([string]$program, [string[]]$arguments) {
    $quoted = @($arguments | ForEach-Object { if ($_ -match '\s') { "`"$_`"" } else { $_ } })
    return "`"$program`" " + ($quoted -join ' ')
}

$OpenFolderWarning = if ($Action -eq 'Install' -and $TrustFile) { Get-OpenFolderWarning (Split-Path -Parent $TrustFile) } else { $null }

if ($DryRun) {
    Write-Host "DRY RUN - nothing is changed."
    if ($OpenFolderWarning) { Write-Host $OpenFolderWarning }
    if ($Action -eq 'Install') {
        if (-not (Test-Path -LiteralPath $KitExe)) { Write-Host "(missing: $KitExe)" }
        Write-Host "Would copy: $KitExe -> $Exe"
        Write-Host ("Would run:  " + (Format-Command $Exe $InstallArguments))
        Write-Host "Journal:    $Journal"
        Write-Host "Rights:     the journal readable by any user of this PC; the keys only by Administrators and the service"
    } else {
        Write-Host ("Would run:  " + (Format-Command $Exe @('service', 'uninstall')))
        Write-Host "Would delete: $Exe"
        Write-Host "Kept:       $Dir (keys, journal)"
    }
    exit 0
}

# Without the rights: ask, and go on in a window of its own. Paths go in double quotes: they
# may hold a space or an apostrophe.
if (-not (Test-Administrator)) {
    $arguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-NoExit', '-File', "`"$PSCommandPath`"", '-Action', $Action)
    if ($PSBoundParameters.ContainsKey('Dir')) { $arguments += @('-Dir', "`"$Dir`"") }
    if ($TrustFile) { $arguments += @('-TrustFile', "`"$TrustFile`"") }
    if ($NoHosts) { $arguments += '-NoHosts' }
    try { Start-Process -FilePath powershell -Verb RunAs -ArgumentList $arguments }
    catch { Fail 'Administrator rights are needed to install or remove a service.' }
    exit 0
}

if ($Action -eq 'Install') {
    if (-not (Test-Path -LiteralPath $KitExe)) { Fail "No $KitExe - put tls-bridge.exe beside this script." }
    if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
        Fail "The service $ServiceName is already installed. Take it off first (tls-bridge-service-uninstall.cmd); the keys stay."
    }
    if ($TrustFile -and -not (Test-Path -LiteralPath $TrustFile)) { Fail "-TrustFile: $TrustFile is not there." }
    if ($OpenFolderWarning) { Write-Host ''; Write-Host $OpenFolderWarning -ForegroundColor Yellow }

    Step "The program - to $InstallDir"
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Copy-Item -LiteralPath $KitExe -Destination $Exe -Force

    Step 'The service'
    & $Exe @InstallArguments
    if ($LASTEXITCODE -ne 0) { Fail "tls-bridge.exe service install failed (exit $LASTEXITCODE): see above." }

    Step 'Done'
    Write-Host "The service $ServiceName runs now and after every restart of this computer."
    Write-Host "Journal (any user of this PC can read it; the keys only Administrators): Get-Content -Tail 30 -Wait `"$Journal`""
    if (-not $NoHosts) {
        Write-Host 'While it runs, the hosts file sends cabinet.tax.gov.ua to this computer; when it stops, it does not.'
    }
    if (-not $TrustFile) {
        Write-Host ''
        Write-Host 'No -TrustFile: the program that speaks TLS 1.2 must trust the bridge''s CA by other means:'
        Write-Host "    `"$Exe`" trust-file add --dir `"$Dir`" --file <its PEM file of trusted roots>"
        Write-Host '(or install again with -TrustFile <that file>, so that the service adds and removes it).'
    }
} else {
    $tool = if (Test-Path -LiteralPath $Exe) { $Exe } elseif (Test-Path -LiteralPath $KitExe) { $KitExe } else { $null }
    if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
        if (-not $tool) { Fail "Neither $Exe nor $KitExe is there - nothing to take the service off with." }
        Step 'The service: stop, take the two files back out, remove'
        & $tool service uninstall
        if ($LASTEXITCODE -ne 0) { Fail "tls-bridge.exe service uninstall failed (exit $LASTEXITCODE); the service was left as it is." }
    } else {
        Write-Host "The service $ServiceName is not installed."
    }
    if (Test-Path -LiteralPath $Exe) {
        Step "The program copy in $InstallDir"
        Remove-Item -LiteralPath $Exe -Force
        if (@(Get-ChildItem -LiteralPath $InstallDir -Force).Count -eq 0) { Remove-Item -LiteralPath $InstallDir -Force }
    }
    Write-Host ''
    Write-Host "Done. Kept: $Dir (the keys and the journal)."
}
