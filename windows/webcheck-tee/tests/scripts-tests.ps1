<#
.SYNOPSIS
  Tests of install.ps1, uninstall.ps1, mode.ps1 and status.ps1 on a stand-in registry.

.DESCRIPTION
  Self-contained; runs in Windows PowerShell 5.1 and in pwsh, needs no Administrator rights:

      powershell -NoProfile -ExecutionPolicy Bypass -File windows\webcheck-tee\tests\scripts-tests.ps1

  Each of the four scripts keeps everything that reads or changes the PC in ONE block, marked
  "#region Machine" ... "#endregion". The tests run a copy of the script in which that block is
  replaced by a registry that lives in memory; the rest is the script as it ships. A copy whose
  remaining text still names the real registry, regasm or reg.exe is refused before it is run, and
  %ProgramData% points at a temporary folder. Nothing on this PC is changed.

  The class identifiers of "WebCheck" below are invented.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$failures = 0
$checks = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    $script:checks++
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;

// HKLM in memory. SOFTWARE\Classes is one key seen from both views, as on 64-bit Windows; every
// other key is a view's own.
public static class PrroFakeRegistry
{
    public static SortedDictionary<string, SortedDictionary<string, string>> Keys = Empty();
    public static List<string> Writes = new List<string>();
    public static bool Administrator = true;
    public static bool RegasmFails = false;

    private static SortedDictionary<string, SortedDictionary<string, string>> Empty()
    {
        return new SortedDictionary<string, SortedDictionary<string, string>>(StringComparer.OrdinalIgnoreCase);
    }

    public static void Reset()
    {
        Keys = Empty();
        Writes.Clear();
        Administrator = true;
        RegasmFails = false;
    }

    public static PrroFakeKey Open(string view) { return new PrroFakeKey(view, "", true); }

    public static string Path(string view, string path)
    {
        return path.StartsWith("SOFTWARE\\Classes", StringComparison.OrdinalIgnoreCase) ? path : view + ":" + path;
    }

    public static void Create(string full)
    {
        string at = full;
        while (true)
        {
            if (!Keys.ContainsKey(at))
            {
                Keys[at] = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
                Writes.Add("create " + at);
            }
            int cut = at.LastIndexOf('\\');
            if (cut < 0) { return; }
            at = at.Substring(0, cut);
        }
    }

    public static string Dump()
    {
        List<string> lines = new List<string>();
        foreach (KeyValuePair<string, SortedDictionary<string, string>> key in Keys)
        {
            foreach (KeyValuePair<string, string> value in key.Value) { lines.Add(key.Key + " " + value.Key + "=" + value.Value); }
        }
        return string.Join("\n", lines.ToArray());
    }
}

public class PrroFakeKey
{
    private readonly string _view;
    private readonly string _path;
    private readonly bool _writable;
    public PrroFakeKey(string view, string path, bool writable) { _view = view; _path = path; _writable = writable; }
    private string Sub(string name) { return _path.Length == 0 ? name : _path + "\\" + name; }
    private SortedDictionary<string, string> Values { get { return PrroFakeRegistry.Keys[PrroFakeRegistry.Path(_view, _path)]; } }
    private void Writing() { if (!_writable) { throw new UnauthorizedAccessException("the key was opened for reading: " + _path); } }

    public PrroFakeKey OpenSubKey(string name) { return OpenSubKey(name, false); }
    public PrroFakeKey OpenSubKey(string name, bool writable)
    {
        return PrroFakeRegistry.Keys.ContainsKey(PrroFakeRegistry.Path(_view, Sub(name))) ? new PrroFakeKey(_view, Sub(name), writable) : null;
    }
    public PrroFakeKey CreateSubKey(string name)
    {
        Writing();
        PrroFakeRegistry.Create(PrroFakeRegistry.Path(_view, Sub(name)));
        return new PrroFakeKey(_view, Sub(name), true);
    }
    public object GetValue(string name)
    {
        string value;
        return Values.TryGetValue(name, out value) ? value : null;
    }
    public void SetValue(string name, object value, object kind)
    {
        Writing();
        Values[name] = Convert.ToString(value);
        PrroFakeRegistry.Writes.Add("set " + PrroFakeRegistry.Path(_view, _path) + " " + name + "=" + value);
    }
    public void DeleteValue(string name, bool throwOnMissing)
    {
        Writing();
        if (Values.Remove(name)) { PrroFakeRegistry.Writes.Add("delete value " + PrroFakeRegistry.Path(_view, _path) + " " + name); }
        else if (throwOnMissing) { throw new ArgumentException(name); }
    }
    public void DeleteSubKeyTree(string name)
    {
        Writing();
        string full = PrroFakeRegistry.Path(_view, Sub(name));
        if (!PrroFakeRegistry.Keys.ContainsKey(full)) { throw new ArgumentException("no such key: " + full); }
        foreach (string key in new List<string>(PrroFakeRegistry.Keys.Keys))
        {
            if (string.Equals(key, full, StringComparison.OrdinalIgnoreCase) || key.StartsWith(full + "\\", StringComparison.OrdinalIgnoreCase)) { PrroFakeRegistry.Keys.Remove(key); }
        }
        PrroFakeRegistry.Writes.Add("delete " + full);
    }
    public void Close() { }
}
'@

$standIn = @'
$views = @(
    @{ Name = '64-bit'; View = 'Registry64'; RegFlag = ''; Regasm = 'stand-in-64' },
    @{ Name = '32-bit'; View = 'Registry32'; RegFlag = ''; Regasm = 'stand-in-32' }
)
function Test-Administrator { [PrroFakeRegistry]::Administrator }
function Find-PerUserRegistration([string]$progId) { '' }
function Open-Hklm($view) { [PrroFakeRegistry]::Open($view) }
function Test-Regasm($v) { $true }
function Register-Classes($v, [string]$dll) { [PrroFakeRegistry]::Writes.Add("register $($v.Name)"); -not [PrroFakeRegistry]::RegasmFails }
function Unregister-Classes($v, [string]$dll) { [PrroFakeRegistry]::Writes.Add("unregister $($v.Name)"); $true }
function Export-ProgId($v, [string]$progId, [string]$file) { [PrroFakeRegistry]::Writes.Add("backup $progId $($v.Name)"); $true }
'@

$source = Split-Path -Parent $PSScriptRoot
$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-tee-scripts-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $work | Out-Null
$savedProgramData = $env:ProgramData
$savedCompanions = $env:PRRO_WEBCHECK_TEE_COMPANIONS

# Runs one of the scripts; what it said, and what it refused with ('' = it did not refuse).
function Invoke-Script([string]$name, [hashtable]$arguments = @{}) {
    [PrroFakeRegistry]::Writes.Clear()
    $refused = ''
    $said = @()
    try { $said = @(& (Join-Path $work $name) @arguments 3>&1 6>&1) } catch { $refused = $_.Exception.Message }
    [pscustomobject]@{ refused = $refused; said = (@($said | ForEach-Object { [string]$_ }) -join "`n"); writes = @([PrroFakeRegistry]::Writes) }
}
function Get-ProgId([string]$progId) {
    $key = "SOFTWARE\Classes\$progId\CLSID"
    if (-not [PrroFakeRegistry]::Keys.ContainsKey($key)) { return '' }
    return [string][PrroFakeRegistry]::Keys[$key]['']
}
function Get-Setting([string]$name) {
    $found = @()
    foreach ($view in 'Registry64', 'Registry32') {
        $key = "$($view):SOFTWARE\PrroWebCheckTee"
        $value = ''
        if ([PrroFakeRegistry]::Keys.ContainsKey($key) -and [PrroFakeRegistry]::Keys[$key].ContainsKey($name)) { $value = [PrroFakeRegistry]::Keys[$key][$name] }
        $found += $value
    }
    return ($found -join '|')
}
function Set-WebCheck([string[]]$progIds) {
    [PrroFakeRegistry]::Reset()
    foreach ($progId in $progIds) {
        $key = [PrroFakeRegistry]::Open('Registry64').CreateSubKey("SOFTWARE\Classes\$progId\CLSID")
        $key.SetValue('', $webCheck[$progId], 'String')
    }
}
function Test-NoWrites($run) { @($run.writes).Count -eq 0 }

$webCheck = @{
    'WebCheck.ClassFiscal'       = '{0F2E8C47-1D3B-4A5E-9C6F-7B8A9D0E1F01}'
    'AddIn.vk_WebCheck'          = '{0F2E8C47-1D3B-4A5E-9C6F-7B8A9D0E1F02}'
    'WebCheckServer.ClassFiscal' = '{0F2E8C47-1D3B-4A5E-9C6F-7B8A9D0E1F03}'
}
$ourAddIn = '{C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14}'
$ourClassFiscal = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'
$client = @('WebCheck.ClassFiscal', 'AddIn.vk_WebCheck')

try {
    $env:ProgramData = Join-Path $work 'ProgramData'
    $env:PRRO_WEBCHECK_TEE_COMPANIONS = Join-Path $work 'companions'
    [IO.File]::WriteAllText((Join-Path $work 'PrroWebCheckTee.dll'), 'stand-in')

    Write-Host 'The block that touches the PC'
    foreach ($name in 'install.ps1', 'uninstall.ps1', 'mode.ps1', 'status.ps1') {
        $text = [IO.File]::ReadAllText((Join-Path $source $name), [Text.Encoding]::UTF8) -replace "`r`n", "`n"
        $region = [regex]'(?s)#region Machine\n.*?\n#endregion\n'
        $found = $region.Matches($text).Count
        $rest = $region.Replace($text, { param($m) ($standIn -replace "`r`n", "`n") + "`n" })
        $code = (($rest -replace '(?s)<#.*?#>', '') -split "`n" | Where-Object { $_ -notmatch '^\s*#' }) -join "`n"
        $real = $code -match 'Microsoft\.Win32\.Registry(Key|Hive|\])|reg\.exe|HKCU:|HKLM:|&\s+\$v\.|WindowsPrincipal'
        Check "$name keeps it in one place" ($found -eq 1 -and -not $real) "regions=$found"
        if ($found -ne 1 -or $real) { throw "$name would reach the real registry; not run." }
        [IO.File]::WriteAllText((Join-Path $work $name), $rest, (New-Object Text.UTF8Encoding($true)))
    }

    Write-Host 'The tee, as before'
    Set-WebCheck $client
    $before = [PrroFakeRegistry]::Dump()
    $run = Invoke-Script 'install.ps1' @{ DryRun = $true }
    Check 'a dry run writes nothing' ($run.refused -eq '' -and (Test-NoWrites $run)) $run.refused
    $run = Invoke-Script 'install.ps1'
    Check 'both ProgIDs go to the tee, the real classes are recorded in both views' ($run.refused -eq '' -and
        (Get-ProgId 'AddIn.vk_WebCheck') -eq $ourAddIn -and (Get-ProgId 'WebCheck.ClassFiscal') -eq $ourClassFiscal -and
        (Get-Setting 'RealAddInClsid') -eq "$($webCheck['AddIn.vk_WebCheck'])|$($webCheck['AddIn.vk_WebCheck'])") $run.refused
    Check 'no mode and no mark is written' ((Get-Setting 'AddInMode') -eq '|' -and (Get-Setting 'InstalledFor') -eq '|' -and (Get-Setting 'AddInNothingBehind') -eq '|')
    $run = Invoke-Script 'uninstall.ps1'
    Check 'uninstall: the registry is what it was' ($run.refused -eq '' -and [PrroFakeRegistry]::Dump() -eq $before) ([PrroFakeRegistry]::Dump())
    [PrroFakeRegistry]::Reset()
    $run = Invoke-Script 'install.ps1'
    Check 'without WebCheck the tee is refused' ($run.refused -like '*Is WebCheck installed? Nothing changed.' -and (Test-NoWrites $run)) $run.refused

    Write-Host 'install.ps1 -Mode answer on a PC with WebCheck alone'
    Set-WebCheck $client
    $before = [PrroFakeRegistry]::Dump()
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer'; DryRun = $true }
    Check 'a dry run writes nothing' ($run.refused -eq '' -and (Test-NoWrites $run) -and $run.said.Contains('would set AddInMode = answer')) $run.refused
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer'; Url = 'http://127.0.0.1:18099' }
    Check 'only the add-in is taken over' ($run.refused -eq '' -and (Get-ProgId 'AddIn.vk_WebCheck') -eq $ourAddIn -and (Get-ProgId 'WebCheck.ClassFiscal') -eq $webCheck['WebCheck.ClassFiscal']) $run.refused
    Check 'the mode and the address stand in both views' ((Get-Setting 'AddInMode') -eq 'answer|answer' -and (Get-Setting 'AnswerUrl') -eq 'http://127.0.0.1:18099|http://127.0.0.1:18099')
    Check 'marked as here for the answer alone' ((Get-Setting 'InstalledFor') -eq 'answer|answer')
    $writes = @($run.writes)
    $lastMode = [array]::LastIndexOf($writes, 'set Registry32:SOFTWARE\PrroWebCheckTee AddInMode=answer')
    $firstSwitch = [array]::IndexOf($writes, "set SOFTWARE\Classes\AddIn.vk_WebCheck\CLSID =$ourAddIn")
    Check 'the mode is written before the ProgID is switched' ($lastMode -ge 0 -and $firstSwitch -gt $lastMode) "$lastMode / $firstSwitch"
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer' }
    Check 'again (a newer DLL): still for the answer alone, the real class kept' ($run.refused -eq '' -and (Get-Setting 'InstalledFor') -eq 'answer|answer' -and (Get-Setting 'RealAddInClsid') -eq "$($webCheck['AddIn.vk_WebCheck'])|$($webCheck['AddIn.vk_WebCheck'])") $run.refused
    $said = (Invoke-Script 'status.ps1').said
    Check 'status says the gateway answers' ($said.Contains('AddIn.vk_WebCheck mode: ANSWER')) $said
    $run = Invoke-Script 'uninstall.ps1'
    Check 'uninstall: the registry is what it was' ($run.refused -eq '' -and [PrroFakeRegistry]::Dump() -eq $before) ([PrroFakeRegistry]::Dump())
    $said = (Invoke-Script 'status.ps1').said
    Check 'status then: the add-in is not ours' ($said.Contains('mode: none - the add-in is not ours')) $said

    Write-Host 'install.ps1 -Mode answer where the tee is in use'
    Set-WebCheck $client
    [void](Invoke-Script 'install.ps1')
    $before = [PrroFakeRegistry]::Dump()
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer' }
    Check 'no mark: the tee was here before' ($run.refused -eq '' -and (Get-Setting 'InstalledFor') -eq '|' -and (Get-Setting 'AddInMode') -eq 'answer|answer') $run.refused
    $run = Invoke-Script 'mode.ps1' @{ Mode = 'tee' }
    Check 'mode.ps1 -Mode tee gives the tee back' ($run.refused -eq '' -and (Get-Setting 'AddInMode') -eq 'tee|tee' -and (Get-ProgId 'WebCheck.ClassFiscal') -eq $ourClassFiscal) $run.refused

    Write-Host 'A tee installed over an answer'
    Set-WebCheck $client
    [void](Invoke-Script 'install.ps1' @{ Mode = 'answer' })
    $run = Invoke-Script 'install.ps1'
    Check 'the mark goes, the mode stays, the other ProgID joins' ($run.refused -eq '' -and (Get-Setting 'InstalledFor') -eq '|' -and (Get-Setting 'AddInMode') -eq 'answer|answer' -and (Get-ProgId 'WebCheck.ClassFiscal') -eq $ourClassFiscal) $run.refused

    Write-Host 'A PC without WebCheck'
    [PrroFakeRegistry]::Reset()
    foreach ($arguments in @(@{ WithoutWebCheck = $true }, @{ WithoutWebCheck = $true; Mode = 'tee' })) {
        $run = Invoke-Script 'install.ps1' $arguments
        Check "the tee is refused with -WithoutWebCheck ($(@($arguments.Keys | Sort-Object) -join ' '))" ($run.refused -like '-WithoutWebCheck goes with -Mode answer only*' -and (Test-NoWrites $run)) $run.refused
    }
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer' }
    Check '-Mode answer alone is refused and names the switch' ($run.refused -like '*-WithoutWebCheck. Nothing changed.' -and (Test-NoWrites $run)) $run.refused
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer'; WithoutWebCheck = $true; DryRun = $true }
    Check 'a dry run writes nothing' ($run.refused -eq '' -and (Test-NoWrites $run) -and $run.said.Contains('nothing behind it')) $run.refused
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer'; WithoutWebCheck = $true }
    Check 'the add-in is our class with nothing behind it' ($run.refused -eq '' -and (Get-ProgId 'AddIn.vk_WebCheck') -eq $ourAddIn -and (Get-Setting 'AddInNothingBehind') -eq '1|1' -and (Get-Setting 'RealAddInClsid') -eq '|' -and (Get-Setting 'AddInMode') -eq 'answer|answer') $run.refused
    Check 'the other three are not made' (@([PrroFakeRegistry]::Keys.Keys | Where-Object { $_ -like 'SOFTWARE\Classes\*\CLSID' }).Count -eq 1)
    $said = (Invoke-Script 'status.ps1').said
    Check 'status says nothing is behind it' ($said.Contains('no WebCheck behind it')) $said
    $run = Invoke-Script 'mode.ps1' @{ Mode = 'tee' }
    Check 'mode.ps1 -Mode tee is refused there' ($run.refused -like 'There is no WebCheck behind our class*' -and (Test-NoWrites $run) -and (Get-Setting 'AddInMode') -eq 'answer|answer') $run.refused
    $run = Invoke-Script 'install.ps1'
    Check 'and so is the tee' ($run.refused -like '*nothing behind it: this PC was installed as one without WebCheck*' -and (Test-NoWrites $run)) $run.refused
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer'; WithoutWebCheck = $true }
    Check 'again (a newer DLL): accepted' ($run.refused -eq '' -and @($run.writes | Where-Object { $_ -like 'register *' }).Count -eq 2) $run.refused
    $run = Invoke-Script 'uninstall.ps1'
    Check 'uninstall takes our class away: nothing is left' ($run.refused -eq '' -and [PrroFakeRegistry]::Dump() -eq '' -and (Get-ProgId 'AddIn.vk_WebCheck') -eq '') ([PrroFakeRegistry]::Dump())

    Write-Host '-WithoutWebCheck where WebCheck is'
    foreach ($progId in 'WebCheck.ClassFiscal', 'AddIn.vk_WebCheck', 'WebCheckServer.ClassFiscal') {
        Set-WebCheck @($progId)
        $run = Invoke-Script 'install.ps1' @{ Mode = 'answer'; WithoutWebCheck = $true }
        Check "$progId is a WebCheck's: refused" ($run.refused -like "$progId belongs to a WebCheck on this PC*" -and (Test-NoWrites $run)) $run.refused
    }

    Write-Host 'WebCheck installed later over our class'
    [PrroFakeRegistry]::Reset()
    [void](Invoke-Script 'install.ps1' @{ Mode = 'answer'; WithoutWebCheck = $true })
    $theirs = [PrroFakeRegistry]::Open('Registry64').OpenSubKey('SOFTWARE\Classes\AddIn.vk_WebCheck\CLSID', $true)
    $theirs.SetValue('', $webCheck['AddIn.vk_WebCheck'], 'String')
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer' }
    Check 'its class is recorded and the mark goes' ($run.refused -eq '' -and (Get-Setting 'AddInNothingBehind') -eq '|' -and (Get-ProgId 'AddIn.vk_WebCheck') -eq $ourAddIn) $run.refused
    [void](Invoke-Script 'uninstall.ps1')
    Check 'uninstall gives it back' ((Get-ProgId 'AddIn.vk_WebCheck') -eq $webCheck['AddIn.vk_WebCheck'] -and (Get-Setting 'AddInMode') -eq '|')

    Write-Host 'Refusals'
    Set-WebCheck $client
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer'; Url = 'http://192.0.2.5:18090' }
    Check 'an address of another PC' ($run.refused -like '-Url *must be http on this PC*' -and (Test-NoWrites $run)) $run.refused
    $run = Invoke-Script 'install.ps1' @{ Url = 'http://127.0.0.1:18090' }
    Check '-Url without -Mode answer' ($run.refused -like '-Url goes with -Mode answer only*' -and (Test-NoWrites $run)) $run.refused
    $run = Invoke-Script 'install.ps1' @{ Mode = 'both' }
    Check 'a mode that is not one' ($run.refused -like '-Mode is tee or answer*' -and (Test-NoWrites $run)) $run.refused
    [PrroFakeRegistry]::Administrator = $false
    foreach ($name in 'install.ps1', 'uninstall.ps1') {
        $run = Invoke-Script $name
        Check "$name without Administrator rights" ($run.refused -eq 'Run this script as Administrator.' -and (Test-NoWrites $run)) $run.refused
    }
    $run = Invoke-Script 'mode.ps1' @{ Mode = 'answer' }
    Check 'mode.ps1 without Administrator rights' ($run.refused -eq 'Run this script as Administrator.') $run.refused
    [PrroFakeRegistry]::Administrator = $true
    $run = Invoke-Script 'mode.ps1' @{ Mode = 'answer' }
    Check 'mode.ps1 where the tee is not installed' ($run.refused -like 'The tee is not installed on this PC*' -and (Test-NoWrites $run)) $run.refused
    [PrroFakeRegistry]::RegasmFails = $true
    $run = Invoke-Script 'install.ps1' @{ Mode = 'answer' }
    Check 'regasm failed: no ProgID was changed' ($run.refused -like '*regasm failed. No ProgID was changed.' -and (Get-ProgId 'AddIn.vk_WebCheck') -eq $webCheck['AddIn.vk_WebCheck'])
}
finally {
    $env:ProgramData = $savedProgramData
    $env:PRRO_WEBCHECK_TEE_COMPANIONS = $savedCompanions
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "TEE SCRIPT TESTS FAILED: $failures of $checks check(s)."
    exit 1
}
Write-Host "Tee script tests passed: $checks checks ($($PSVersionTable.PSVersion))."
