<#
.SYNOPSIS
  reconcile.cmd and rehearsal.ps1 -Action Reconcile in Windows PowerShell 5.1, against a stub
  mirror.

.DESCRIPTION
  Checks, in a fresh temporary folder:
    - rehearsal.ps1 and rig-mapping.ps1 parse, as build.sh ships them (UTF-8 with a byte-order
      mark, CRLF);
    - -Action Reconcile gives the mirror: reconcile, the first register's address, the other
      registers' addresses (--gateway-map), the comparison journal, the operator's options,
      the pair, the spool folder; without a pair, one run per register of the mapping;
    - reconcile.cmd passes its arguments through unchanged ("=" included);
    - the mirror's UTF-8 report reaches the window as UTF-8;
    - -Action MirrorStart still gives the mirror its arguments one by one (a parameter named
      like the actions' own $arguments arrays would join them into one string).

  Everything is invented: a stub prro-webcheck-mirror.exe compiled here records its arguments
  and prints one Ukrainian line; the settings name test registers 4000000001..4; the journal
  and the spool folder are made up. Nothing real is read, nothing is sent anywhere.
  Exit code: the number of failed checks.

  Run: powershell -NoProfile -ExecutionPolicy Bypass -File windows\setup\tests\reconcile-tests.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$source = Split-Path -Parent $PSScriptRoot
$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-reconcile-tests-' + [Guid]::NewGuid().ToString('N'))
$kit = Join-Path $work 'kit'
$data = Join-Path $work 'data'
$spool = Join-Path $work 'spool'
New-Item -ItemType Directory -Force -Path $kit, $data, $spool, (Join-Path $data 'mirror') | Out-Null
Set-Location -LiteralPath $work

$failures = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

# As build.sh ships them: .ps1 with a byte-order mark and CRLF (PowerShell 5.1 reads UTF-8
# without the mark as ANSI), .cmd with CRLF and no mark (cmd.exe would run the mark).
$utf8 = New-Object System.Text.UTF8Encoding($false)
$bom = New-Object System.Text.UTF8Encoding($true)
# rehearsal.ps1 dot-sources rig-mapping.ps1, rig-webcheck.ps1, rig-trust.ps1 and rig-mode.ps1; copy them too.
foreach ($name in @('rehearsal.ps1', 'rig-mapping.ps1', 'rig-webcheck.ps1', 'rig-trust.ps1', 'rig-mode.ps1', 'reconcile.cmd')) {
    $text = [IO.File]::ReadAllText((Join-Path $source $name), [Text.Encoding]::UTF8)
    $text = ($text -replace "`r`n", "`n") -replace "`n", "`r`n"
    $encoding = if ($name -like '*.ps1') { $bom } else { $utf8 }
    [IO.File]::WriteAllText((Join-Path $kit $name), $text, $encoding)
}

Write-Host 'Parsing'
foreach ($name in @('rehearsal.ps1', 'rig-mapping.ps1')) {
    $tokens = $null
    $errors = $null
    [void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path $kit $name), [ref]$tokens, [ref]$errors)
    Check "$name parses" (@($errors).Count -eq 0) (@($errors) -join '; ')
}

# The stub mirror: its arguments, one per line, a "--" line after each run, appended to
# PRRO_STUB_LOG; on stdout, UTF-8 bytes of a Ukrainian line, as the real mirror writes them.
$stub = @'
using System;
using System.IO;
using System.Text;
public static class StubMirror {
    public static int Main(string[] args) {
        string log = Environment.GetEnvironmentVariable("PRRO_STUB_LOG");
        File.AppendAllText(log, string.Join("\n", args) + "\n--\n", new UTF8Encoding(false));
        // Whether its output is the window itself or a pipe someone reads (and may re-encode).
        File.AppendAllText(log + ".console", Console.IsOutputRedirected ? "pipe\n" : "console\n");
        // "Zvirka" in Cyrillic, from char codes: this file stays ASCII.
        string word = new string(new char[] { (char)0x417, (char)0x432, (char)0x456, (char)0x440, (char)0x43a, (char)0x430 });
        byte[] text = Encoding.UTF8.GetBytes(word + " Z: EQUAL\n");
        Stream stdout = Console.OpenStandardOutput();
        stdout.Write(text, 0, text.Length);
        stdout.Flush();
        return 0;
    }
}
'@
Add-Type -TypeDefinition $stub -OutputAssembly (Join-Path $kit 'prro-webcheck-mirror.exe') -OutputType ConsoleApplication

# Two test registers on two ports; an invented journal line; an empty spool folder.
$settings = [ordered]@{
    fn_webcheck = '4000000001'; fn_gateway = '4000000002'; port = 18080
    registers = @(
        [ordered]@{ webcheck = '4000000001'; gateway = '4000000002'; port = 18080 },
        [ordered]@{ webcheck = '4000000003'; gateway = '4000000004'; port = 18081 }
    )
}
[IO.File]::WriteAllText((Join-Path $data 'rehearsal.settings.json'), ($settings | ConvertTo-Json -Depth 5), $utf8)
$journal = Join-Path $data 'mirror\journal.jsonl'
[IO.File]::WriteAllText($journal, '{"ts":"2026-12-07T21:05:13+02:00","pid":1,"n":7,"verb":"ReportZ","result":"match","steps":[]}' + "`n", $utf8)

$log = Join-Path $work 'stub.log'
$env:PRRO_RIG_DATA = $data
$env:PRRO_WEBCHECK_TEE_SPOOL = $spool
$env:PRRO_STUB_LOG = $log

# Run a program as the window would: the console left in its own code page (as on a register
# PC — never switched to UTF-8 here, or a re-encoding would go unseen), standard output taken
# as bytes, never decoded by PowerShell; `input` on standard input (for `pause`). Returns the
# output read as UTF-8.
function Invoke-Raw([string]$file, [string]$arguments, [string]$in = '') {
    $info = New-Object System.Diagnostics.ProcessStartInfo
    $info.FileName = $file
    $info.Arguments = $arguments
    $info.UseShellExecute = $false
    $info.WorkingDirectory = $work
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardInput = $true
    $p = [System.Diagnostics.Process]::Start($info)
    $p.StandardInput.Write($in)
    $p.StandardInput.Close()
    $buffer = New-Object System.IO.MemoryStream
    $p.StandardOutput.BaseStream.CopyTo($buffer)
    $p.WaitForExit()
    return $utf8.GetString($buffer.ToArray())
}

function Invoke-Kit([string]$action, [string]$reconcileArgs = '') {
    $arguments = '-NoProfile -ExecutionPolicy Bypass -File "' + $rehearsal + '" -Action ' + $action
    if ($reconcileArgs) { $arguments += ' -ReconcileArgs "' + $reconcileArgs + '"' }
    return Invoke-Raw 'powershell.exe' $arguments
}

# The runs the stub recorded since the last call, each as its list of arguments.
function Get-Runs {
    if (-not (Test-Path -LiteralPath $log)) { return , @() }
    $text = [IO.File]::ReadAllText($log, $utf8)
    Remove-Item -LiteralPath $log
    $runs = @()
    foreach ($block in ($text -split "`n--`n")) {
        if ($block.Trim()) { $runs += , @($block -split "`n") }
    }
    return , $runs
}

function Expected([string[]]$options, [string]$pair) {
    return @('reconcile', '--gateway', 'http://127.0.0.1:18080', '--gateway-map', '4000000004=http://127.0.0.1:18081',
        '--journal', $journal) + $options + @($pair, $spool)
}

function Same([string[]]$got, [string[]]$want) {
    return ($got -join '|') -ceq ($want -join '|')
}

$rehearsal = Join-Path $kit 'rehearsal.ps1'
$word = -join [char[]](0x417, 0x432, 0x456, 0x440, 0x43a, 0x430)

Write-Host 'rehearsal.ps1 -Action Reconcile, one pair'
$out = Invoke-Kit 'Reconcile' '--date 2026-12-07 4000000003=4000000004'
$runs = Get-Runs
Check 'the mirror ran once' ($runs.Count -eq 1) "($($runs.Count) runs)"
if ($runs.Count -ge 1) {
    $want = Expected @('--date', '2026-12-07') '4000000003=4000000004'
    Check 'with the addresses, the journal, the options, the pair, the spool' (Same $runs[0] $want) ("got: " + ($runs[0] -join ' '))
}
Check 'the Ukrainian report arrives as UTF-8' ($out.Contains("$word Z: EQUAL")) "got: $out"

Write-Host 'rehearsal.ps1 -Action Reconcile, no pair'
Invoke-Kit 'Reconcile' '--last' | Out-Null
$runs = Get-Runs
Check 'one run per register of the mapping' ($runs.Count -eq 2) "($($runs.Count) runs)"
if ($runs.Count -eq 2) {
    Check 'the first register' (Same $runs[0] (Expected @('--last') '4000000001=4000000002')) ("got: " + ($runs[0] -join ' '))
    Check 'the second register' (Same $runs[1] (Expected @('--last') '4000000003=4000000004')) ("got: " + ($runs[1] -join ' '))
}

Write-Host 'reconcile.cmd'
$out = Invoke-Raw 'cmd.exe' ('/c ""' + (Join-Path $kit 'reconcile.cmd') + '" --date 2026-12-07 4000000001=4000000002"') "x`r`n"
$runs = Get-Runs
Check 'the mirror ran once' ($runs.Count -eq 1) "($($runs.Count) runs) $out"
if ($runs.Count -ge 1) {
    $want = Expected @('--date', '2026-12-07') '4000000001=4000000002'
    Check 'the arguments arrive unchanged, "=" included' (Same $runs[0] $want) ("got: " + ($runs[0] -join ' '))
}
Check 'the Ukrainian report arrives as UTF-8 through cmd.exe too' ($out.Contains("$word Z: EQUAL")) "got: $out"

Write-Host 'In a console window of its own (as the operator runs it)'
# The mirror must write to the window itself: Rust then writes Unicode to the console, whatever
# its code page. Were its output read by PowerShell instead, PowerShell would decode it in the
# console's code page (cp866 / cp1251) and print the report garbled.
$consoleLog = $log + '.console'
foreach ($run in @(
        @{ name = 'rehearsal.ps1 -Action Reconcile'; file = 'powershell.exe'
            arguments = '-NoProfile -ExecutionPolicy Bypass -File "' + $rehearsal + '" -Action Reconcile -ReconcileArgs "--last 4000000001=4000000002"' },
        @{ name = 'reconcile.cmd'; file = 'cmd.exe'
            arguments = '/c ""' + (Join-Path $kit 'reconcile.cmd') + '" --last 4000000001=4000000002 < nul"' })) {
    if (Test-Path -LiteralPath $consoleLog) { Remove-Item -LiteralPath $consoleLog }
    Start-Process -FilePath $run.file -ArgumentList $run.arguments -WorkingDirectory $work -WindowStyle Hidden -Wait
    $runs = Get-Runs
    $where = if (Test-Path -LiteralPath $consoleLog) { ([IO.File]::ReadAllText($consoleLog)).Trim() } else { 'no run' }
    Check "$($run.name): the mirror writes to the window itself" ($runs.Count -eq 1 -and $where -eq 'console') "(runs: $($runs.Count), output: $where)"
}

Write-Host 'rehearsal.ps1 -Action MirrorStart'
Invoke-Kit 'MirrorStart' | Out-Null
$runs = Get-Runs
Check 'the mirror ran once' ($runs.Count -eq 1) "($($runs.Count) runs)"
if ($runs.Count -ge 1) {
    $got = $runs[0]
    Check 'its arguments one by one' ($got.Count -gt 3 -and $got[0] -ceq 'run' -and $got[1] -ceq '--follow') ("got: " + ($got -join ' | '))
}

Set-Location -LiteralPath ([IO.Path]::GetTempPath())
Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
Write-Host ''
if ($failures) { Write-Host "$failures check(s) failed" } else { Write-Host 'All checks passed' }
exit $failures
