<#
.SYNOPSIS
  Rehearsal only: sends the tax service's name to this computer (where link-relay listens),
  or stops doing so.

.DESCRIPTION
  On   adds the line
         127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal
       to %SystemRoot%\System32\drivers\etc\hosts if it is not there yet.
  Off  removes exactly that line (every copy of it) and nothing else.

  Both clear the DNS cache, so the change applies to NEW connections at once. A connection
  the gateway already holds keeps going where it went: restart the gateway after On or Off.
  Start link-relay BEFORE On: it resolves the real address once, at start, and refuses to
  start while this line is in place. (windows/tls-bridge needs no such order: it asks DNS past
  the hosts file; as a service with --manage-hosts it writes and removes this same line itself.)

  Asks for Administrator rights itself and goes on in a window of its own that stays open.
  ASCII only, so Windows PowerShell 5.1 reads it right without a byte order mark.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('On', 'Off')]
    [string]$Action
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Fail([string]$text) { Write-Host ''; Write-Host "ERROR: $text" -ForegroundColor Red; exit 1 }

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    return ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# The hosts file is writable by administrators only. Without the rights: ask, and go on in a
# window of its own. The script's path goes in double quotes: it may hold an apostrophe.
if (-not (Test-Administrator)) {
    $arguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-NoExit', '-File', "`"$PSCommandPath`"", '-Action', $Action)
    try { Start-Process -FilePath powershell -Verb RunAs -ArgumentList $arguments }
    catch { Fail 'Administrator rights are needed to change the hosts file.' }
    exit 0
}

$HostsFile = Join-Path $env:SystemRoot 'System32\drivers\etc\hosts'
$Line = '127.0.0.1 cabinet.tax.gov.ua # link-relay rehearsal'
# Latin-1 maps every byte to one character and back: the file's other bytes (a BOM, comments
# in any code page) are written back exactly as they were.
$Latin1 = [Text.Encoding]::GetEncoding(28591)

$text = if (Test-Path -LiteralPath $HostsFile) { [IO.File]::ReadAllText($HostsFile, $Latin1) } else { '' }
$lines = @($text -split "`r?`n")
# Exactly that line: same letters, same case, nothing before or after it.
$present = @($lines | Where-Object { $_ -ceq $Line }).Count -gt 0

# A hosts file marked read-only refuses the write even to an administrator: take the mark off
# for the write and put it back after (also when the write fails).
$wasReadOnly = (Test-Path -LiteralPath $HostsFile) -and (Get-Item -LiteralPath $HostsFile -Force).IsReadOnly
if ($wasReadOnly) {
    Set-ItemProperty -LiteralPath $HostsFile -Name IsReadOnly -Value $false
    Write-Host 'The hosts file was marked read-only: the mark is taken off for this change and put back after.'
}
try {
if ($Action -eq 'On') {
    if ($present) {
        Write-Host "Already there: $Line"
    } else {
        $prefix = if ($text.Length -gt 0 -and -not $text.EndsWith("`n")) { "`r`n" } else { '' }
        [IO.File]::AppendAllText($HostsFile, "$prefix$Line`r`n", $Latin1)
        Write-Host "Added to ${HostsFile}: $Line"
    }
} else {
    if (-not $present) {
        Write-Host "Not there (nothing to remove): $Line"
    } else {
        # Keep every other line as it was, the file's own line ends included.
        $kept = [regex]::Replace($text, '(?m)^' + [regex]::Escape($Line) + '(\r?\n|\z)', '')
        [IO.File]::WriteAllText($HostsFile, $kept, $Latin1)
        Write-Host "Removed from ${HostsFile}: $Line"
    }
}
} finally {
    if ($wasReadOnly) { Set-ItemProperty -LiteralPath $HostsFile -Name IsReadOnly -Value $true }
}

ipconfig /flushdns | Out-Null
Write-Host 'DNS cache cleared. Restart the gateway so that it connects again.'
