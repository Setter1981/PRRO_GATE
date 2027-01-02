<#
.SYNOPSIS
  Tests of the kit's Windows checks and Defender exclusions (windows/setup/rig-trust.ps1 and
  setup.ps1 -DryRun / -Status), with fakes only.

.DESCRIPTION
  Self-contained; runs in Windows PowerShell 5.1 and in pwsh:

      powershell -NoProfile -ExecutionPolicy Bypass -File windows\setup\tests\kit-trust-tests.ps1
      pwsh -NoProfile -File windows\setup\tests\kit-trust-tests.ps1

  No real registry read and no real Defender call: the Smart App Control and Defender readings are
  injected (function arguments; for setup.ps1, PRRO_KIT_FAKE_READINGS), and every Defender
  operation (add / list / remove an exclusion) is a fake that works on an in-memory list. The Mark
  of the Web is real: temporary files with a Zone.Identifier stream (NTFS %TEMP%). setup.ps1 runs
  only with -DryRun and -Status, on a fake kit folder whose smoke/install/status scripts just exit 0.

  This file is ASCII on purpose (Windows PowerShell 5.1 reads a script without a byte-order mark
  as ANSI); the Ukrainian texts it expects are spelled by code points (Cyr).
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Cyr([string]$codes) { -join @($codes -split ' ' | ForEach-Object { [char][Convert]::ToInt32($_, 16) }) }

$source = Split-Path -Parent $PSScriptRoot
$engine = [System.Diagnostics.Process]::GetCurrentProcess().MainModule.FileName
$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-kit-trust-tests-' + [Guid]::NewGuid().ToString('N'))
$kit = Join-Path $work 'kit'
New-Item -ItemType Directory -Force -Path $kit | Out-Null

$stopped = Cyr '0412 0441 0442 0430 043d 043e 0432 043b 0435 043d 043d 044f 0020 0437 0443 043f 0438 043d 0435 043d 043e'   # Vstanovlennia zupyneno
$nothingChanged = Cyr '043d 0456 0447 043e 0433 043e 0020 043d 0435 0020 0437 043c 0456 043d 0435 043d 043e'   # nichoho ne zmineno
$otherAv = Cyr '0456 043d 0448 0438 0439 0020 0430 043d 0442 0438 0432 0456 0440 0443 0441'   # inshyi antyvirus
$noExclusions = Cyr '0432 0438 043a 043b 044e 0447 0435 043d 043d 044f 0020 043d 0435 0020 0434 043e 0434 0430 0454 043c 043e'   # vykliuchennia ne dodaiemo
$evaluation = Cyr '0440 0435 0436 0438 043c 0020 043e 0446 0456 043d 043a 0438'   # rezhym otsinky
$inDefender = Cyr '0454 0020 0432 0020 0044 0065 0066 0065 006e 0064 0065 0072'   # ye v Defender
$notInDefender = Cyr '041d 0415 041c 0410 0404'   # NEMAIE

$failures = 0
$checks = 0
function Check([string]$what, [bool]$ok, [string]$detail = '') {
    $script:checks++
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what $detail"; $script:failures++ }
}

# The kit's scripts as build.sh ships them: a byte-order mark and CRLF.
$bom = New-Object System.Text.UTF8Encoding($true)
foreach ($name in @('setup.ps1', 'rig-trust.ps1')) {
    $text = [IO.File]::ReadAllText((Join-Path $source $name), [Text.Encoding]::UTF8)
    $text = ($text -replace "`r`n", "`n") -replace "`n", "`r`n"
    [IO.File]::WriteAllText((Join-Path $kit $name), $text, $bom)
}

# Fake Defender: an in-memory exclusion list; every call is logged.
function New-FakeDefender([string[]]$existing = @(), [string[]]$refuseAdd = @(), [string[]]$refuseRemove = @(), [switch]$HideNew) {
    $state = [pscustomobject]@{ exclusions = [System.Collections.ArrayList]@($existing); calls = [System.Collections.ArrayList]@() }
    $ops = [pscustomobject]@{
        Unblock         = { param($path) [void]$state.calls.Add("unblock $path"); Remove-Item -LiteralPath $path -Stream 'Zone.Identifier' }.GetNewClosure()
        GetExclusions   = { [void]$state.calls.Add('list'); @($state.exclusions) }.GetNewClosure()
        AddExclusion    = {
            param($path)
            [void]$state.calls.Add("add $path")
            if ($refuseAdd -contains $path) { throw 'policy: exclusions are managed by your organisation' }
            if (-not $HideNew) { [void]$state.exclusions.Add($path) }
        }.GetNewClosure()
        RemoveExclusion = {
            param($path)
            [void]$state.calls.Add("remove $path")
            if ($refuseRemove -contains $path) { throw 'policy: cannot remove' }
            $state.exclusions.Remove($path)
        }.GetNewClosure()
    }
    return [pscustomobject]@{ state = $state; ops = $ops }
}

$activeDefender = [pscustomobject]@{ AMRunningMode = 'Normal'; AntivirusEnabled = $true; RealTimeProtectionEnabled = $true }
$installDir = Join-Path $work 'Program Files\PrroWebCheckRig'
$rigData = Join-Path $work 'ProgramData\PrroWebCheckRig'
$teeData = Join-Path $work 'ProgramData\PrroWebCheckTee'

function Invoke-Kit([string]$arguments, [string]$readingsJson) {
    $env:PRRO_KIT_FAKE_READINGS = $readingsJson
    try {
        $script = (Join-Path $kit 'setup.ps1') -replace "'", "''"
        $command = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; & '$script' $arguments; exit `$LASTEXITCODE"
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
        $p.StandardInput.Close()
        $out = $p.StandardOutput.ReadToEndAsync()
        $err = $p.StandardError.ReadToEndAsync()
        if (-not $p.WaitForExit(180000)) { $p.Kill(); throw 'setup.ps1 did not finish in 3 minutes' }
        $p.WaitForExit()
        return [pscustomobject]@{ code = $p.ExitCode; out = ($out.Result + $err.Result) }
    }
    finally { $env:PRRO_KIT_FAKE_READINGS = $null }
}

$savedRigData = $env:PRRO_RIG_DATA
$savedFake = $env:PRRO_KIT_FAKE_READINGS
try {
    . (Join-Path $kit 'rig-trust.ps1')

    Write-Host 'Smart App Control'
    $v = Get-SacVerdict 1
    Check 'on (1): stop, saying installation stopped and nothing changed' ($v.level -eq 'stop' -and $v.line.StartsWith('Smart App Control') -and $v.line.Contains($stopped) -and $v.line.Contains($nothingChanged)) $v.line
    $v = Get-SacVerdict 2
    Check 'evaluation (2): a warning' ($v.level -eq 'warn' -and $v.line.Contains($evaluation)) $v.line
    Check 'off (0): ok' ((Get-SacVerdict 0).level -eq 'ok')
    Check 'absent (Windows 10): ok' ((Get-SacVerdict $null).level -eq 'ok')
    Check 'an unknown value: a warning, not a stop' ((Get-SacVerdict 7).level -eq 'warn')

    Write-Host 'SAC on: nothing is changed'
    $fake = New-FakeDefender
    $preflight = Get-KitPreflight 1 $activeDefender 0 0
    Check 'the pre-flight says stop' ($preflight.stop)
    $motwFile = Join-Path $work 'downloaded.exe'
    [IO.File]::WriteAllText($motwFile, 'x')
    Set-Content -LiteralPath $motwFile -Stream 'Zone.Identifier' -Value "[ZoneTransfer]`r`nZoneId=3"
    $record = Join-Path $rigData 'defender-exclusions.json'
    $r1 = Invoke-KitExclusionsInstall $preflight @($installDir, $rigData, $teeData) $record $fake.ops
    $r2 = Invoke-KitUnblock $preflight @($motwFile) $fake.ops
    Check 'no Defender call, no unblock, no record' ($fake.state.calls.Count -eq 0 -and -not $r1.done -and $r2.unblocked -eq 0 -and -not (Test-Path -LiteralPath $record)) (@($fake.state.calls) -join ', ')
    Check 'the downloaded file still carries its mark' (Test-ZoneIdentifier $motwFile)

    Write-Host 'Defender'
    $d = Get-DefenderVerdict $null
    Check 'absent: "another antivirus or Defender unavailable - no exclusions"' (-not $d.active -and $d.line.Contains($otherAv) -and $d.line.Contains($noExclusions)) $d.line
    Check 'passive mode (another antivirus): not active' (-not (Get-DefenderVerdict ([pscustomobject]@{ AMRunningMode = 'Passive Mode'; AntivirusEnabled = $true })).active)
    Check 'antivirus disabled: not active' (-not (Get-DefenderVerdict ([pscustomobject]@{ AMRunningMode = 'Normal'; AntivirusEnabled = $false })).active)
    Check 'normal and enabled: active' ((Get-DefenderVerdict $activeDefender).active)
    $fake = New-FakeDefender
    $preflight = Get-KitPreflight 0 $null 0 0
    $r = Invoke-KitExclusionsInstall $preflight @($installDir, $rigData, $teeData) $record $fake.ops
    Check 'Defender absent: no exclusion attempted, not even listed' ($fake.state.calls.Count -eq 0 -and -not (Test-Path -LiteralPath $record)) (@($fake.state.calls) -join ', ')

    Write-Host 'Only the kit''s three folders, never WebCheck, never broad folders'
    $folders = @(Get-KitExclusionFolders $installDir $rigData $teeData)
    Check 'exactly three folders' ($folders.Count -eq 3)
    foreach ($bad in @('C:\', 'C:', $env:ProgramData, $env:ProgramFiles, $env:windir, $env:USERPROFILE, $env:TEMP,
            (Join-Path $env:ProgramData 'WebCheck'), (Join-Path $env:ProgramData 'WebCheck\DB'), (Join-Path $env:ProgramFiles 'WebCheck'),
            'C:\Kit\*', '\\server\share', '')) {
        Check "refuses to exclude '$bad'" (-not (Test-SafeExclusionFolder $bad))
    }
    foreach ($good in @((Join-Path $env:ProgramData 'PrroWebCheckRig'), (Join-Path $env:ProgramData 'PrroWebCheckTee'), (Join-Path $env:ProgramFiles 'PrroWebCheckRig'), $installDir)) {
        Check "allows '$good'" (Test-SafeExclusionFolder $good)
    }
    $fake = New-FakeDefender
    $r = Invoke-KitExclusionsInstall (Get-KitPreflight 0 $activeDefender 0 0) @($installDir, (Join-Path $env:ProgramData 'WebCheck'), 'C:\') $record $fake.ops
    Check 'an unsafe folder in the list is skipped with a warning, the safe one added' ((@($fake.state.calls | Where-Object { $_ -like 'add *' }) -join '|') -eq "add $(Get-NormalPath $installDir)" -and $r.warnings.Count -eq 2) (@($fake.state.calls) -join ', ')
    Remove-Item -LiteralPath $record -ErrorAction SilentlyContinue

    Write-Host 'Exclusions: recorded at install, removed by uninstall'
    $foreign = 'D:\SomeoneElse'
    $fake = New-FakeDefender @($foreign, (Get-NormalPath $teeData))
    $preflight = Get-KitPreflight 0 $activeDefender 0 0
    $r = Invoke-KitExclusionsInstall $preflight $folders $record $fake.ops
    Check 'adds the two that were not there' (($r.added -join '|') -eq ((Get-NormalPath $installDir), (Get-NormalPath $rigData) -join '|')) ($r.added -join '|')
    Check 'only ExclusionPath adds, nothing else' (@($fake.state.calls | Where-Object { $_ -notmatch '^(list|add .+)$' }).Count -eq 0)
    $recorded = @(Read-ExclusionRecord $record)
    Check 'the record lists exactly what was added (not the one that was already there)' (($recorded -join '|') -eq ($r.added -join '|')) ($recorded -join '|')
    $r = Invoke-KitExclusionsInstall $preflight $folders $record $fake.ops
    Check 'a second install adds nothing, keeps its own two recorded' ($r.added.Count -eq 0 -and $r.kept.Count -eq 2 -and @(Read-ExclusionRecord $record).Count -eq 2)
    $lines = @(Get-KitTrustStatusLines $preflight $record @($fake.state.exclusions))
    Check 'status lists the recorded exclusions as present in Defender' (@($lines | Where-Object { $_.Contains($inDefender) }).Count -eq 2) ($lines -join ' / ')
    $u = Invoke-KitTrustRemove $record $fake.ops
    Check 'uninstall removes exactly the recorded two' (($u.removed -join '|') -eq ($recorded -join '|') -and @($fake.state.calls | Where-Object { $_ -like 'remove *' }).Count -eq 2)
    Check 'the foreign exclusion and the one already there are untouched' ((@($fake.state.exclusions) -join '|') -eq ($foreign, (Get-NormalPath $teeData) -join '|')) (@($fake.state.exclusions) -join '|')
    Check 'the record is gone' (-not (Test-Path -LiteralPath $record))
    $u = Invoke-KitTrustRemove $record $fake.ops
    Check 'uninstall with no record removes nothing' ($u.removed.Count -eq 0 -and @($fake.state.calls | Where-Object { $_ -like 'remove *' }).Count -eq 2)

    Write-Host 'A policy-managed Defender'
    $fake = New-FakeDefender @() @((Get-NormalPath $rigData))
    $r = Invoke-KitExclusionsInstall $preflight $folders $record $fake.ops
    Check 'a refused add is a warning; the others still added and recorded' ($r.added.Count -eq 2 -and $r.warnings.Count -eq 1 -and @(Read-ExclusionRecord $record).Count -eq 2) ($r.warnings -join ' / ')
    $fake2 = New-FakeDefender @(@(Read-ExclusionRecord $record)) @() @((Get-NormalPath $installDir))
    $u = Invoke-KitTrustRemove $record $fake2.ops
    Check 'a refused remove stays in the record' ($u.failed.Count -eq 1 -and (@(Read-ExclusionRecord $record) -join '|') -eq (Get-NormalPath $installDir))
    Remove-Item -LiteralPath $record -ErrorAction SilentlyContinue
    $fake = New-FakeDefender -HideNew
    $r = Invoke-KitExclusionsInstall $preflight $folders $record $fake.ops
    Check 'accepted but not shown by Defender: a warning per folder' ($r.added.Count -eq 3 -and $r.warnings.Count -eq 3)
    Remove-Item -LiteralPath $record -ErrorAction SilentlyContinue
    $lines = @(Get-KitTrustStatusLines $preflight $record $null)
    Check 'status with no record says none' ($lines.Count -eq 4)

    Write-Host 'The gateway''s firewall rules'
    # Lines as netsh prints them; the labels are in the language of Windows, the names are not.
    $label = Cyr '0418 043c 044f 0020 043f 0440 0430 0432 0438 043b 0430'   # Imya pravila
    $listing = @('', "Rule Name:                            PRRO Gateway 18080", '----------', 'Enabled:                              Yes',
        "$($label):                          PRRO Gateway 18081  ", "Rule Name:                            PRRO Gateway 18080",
        'Rule Name:                            PrroPrintService', 'Rule Name:                            PRRO Gateway', 'Rule Name:                            Old PRRO Gateway 18082',
        'Rule Name:                            PRRO Gateway 18083 copy', 'LocalPort:                            18084')
    Check 'finds exactly the rules the gateway names' ((@(Get-GatewayRuleNames $listing) -join '|') -ceq 'PRRO Gateway 18080|PRRO Gateway 18081') (@(Get-GatewayRuleNames $listing) -join '|')
    Check 'none there: none found' (@(Get-GatewayRuleNames @('No rules match the specified criteria.')).Count -eq 0 -and @(Get-GatewayRuleNames @()).Count -eq 0)
    $deleted = [System.Collections.ArrayList]@()
    $ops = [pscustomobject]@{
        List   = { $listing }.GetNewClosure()
        Delete = { param($name) [void]$deleted.Add($name); if ($name -like '*18081') { 1 } else { 0 } }.GetNewClosure()
    }
    $r = Invoke-GatewayRulesRemove $ops
    Check 'each is deleted by its own name, once' ((@($deleted) -join '|') -ceq 'PRRO Gateway 18080|PRRO Gateway 18081') (@($deleted) -join '|')
    Check 'a refused one is a warning with the command' (($r.removed -join '|') -ceq 'PRRO Gateway 18080' -and $r.warnings.Count -eq 1 -and $r.warnings[0].Contains('netsh advfirewall firewall delete rule name="PRRO Gateway 18081"')) ($r.warnings -join ' / ')
    $r = Invoke-GatewayRulesRemove ([pscustomobject]@{ List = { throw 'no netsh' }; Delete = { 0 } })
    Check 'no netsh: a warning, no failure' ($r.removed.Count -eq 0 -and $r.warnings.Count -eq 1)

    Write-Host 'Mark of the Web'
    $motwDir = Join-Path $work 'motw'
    New-Item -ItemType Directory -Force -Path $motwDir | Out-Null
    $paths = @()
    foreach ($name in @('a.exe', 'b.dll', 'c.ps1', 'd.txt')) {
        $path = Join-Path $motwDir $name
        [IO.File]::WriteAllText($path, 'x')
        $paths += $path
    }
    foreach ($name in @('a.exe', 'c.ps1')) { Set-Content -LiteralPath (Join-Path $motwDir $name) -Stream 'Zone.Identifier' -Value "[ZoneTransfer]`r`nZoneId=3" }
    Check 'counts the files with a Zone.Identifier stream: 2 of 4' ((Get-MotwCount $paths) -eq 2)
    Check 'the pre-flight line says 2 of 4' ((Get-KitPreflight 0 $null 2 4).lines[2].Contains('2 ') -and (Get-KitPreflight 0 $null 2 4).lines[2].Contains(' 4 '))
    Check 'no mark: ok' ((Get-KitPreflight 0 $null 0 4).lines[2].EndsWith('ok'))
    $fake = New-FakeDefender
    $u = Invoke-KitUnblock (Get-KitPreflight 0 $null 2 4) $paths $fake.ops
    Check 'unblock touches exactly the two marked files' ($u.unblocked -eq 2 -and @($fake.state.calls | Where-Object { $_ -like 'unblock *' }).Count -eq 2)
    Check 'and the marks are gone' ((Get-MotwCount $paths) -eq 0)

    Write-Host 'The gateway folder: SYSTEM and Administrators only (pure description)'
    $spec = Get-GatewayDirAclSpec
    Check 'owner: Administrators by SID' ($spec.owner_sid -eq 'S-1-5-32-544')
    Check 'inheritance off' ($spec.protected -eq $true)
    Check 'exactly SYSTEM and Administrators, by well-known SID' ((@($spec.rules | ForEach-Object { $_.sid }) -join ',') -eq 'S-1-5-18,S-1-5-32-544')
    Check 'full control, allow, down to every subfolder and file' (@($spec.rules | Where-Object { $_.rights -ne 'FullControl' -or $_.type -ne 'Allow' -or $_.inheritance -ne 'ContainerInherit, ObjectInherit' }).Count -eq 0)
    Check 'no Users, Everyone, Authenticated Users' (@($spec.rules | Where-Object { $_.sid -in @('S-1-5-32-545', 'S-1-1-0', 'S-1-5-11') }).Count -eq 0)
    $commands = @(Get-GatewayDirAclCommands 'C:\Data\gateway' $spec | ForEach-Object { Format-IcaclsCommand $_ })
    Check 'icacls 1: owner Administrators on everything (first: the owner may always change rights)' ($commands[0] -eq 'icacls C:\Data\gateway /setowner *S-1-5-32-544 /T /C /Q') $commands[0]
    Check 'icacls 2: everything inside back to inherited-only' ($commands[1] -eq 'icacls C:\Data\gateway /reset /T /C /Q') $commands[1]
    Check 'icacls 3: the folder - no inheritance, SYSTEM and Administrators, inherited down' ($commands[2] -eq 'icacls C:\Data\gateway /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F /C /Q') $commands[2]
    Check 'three commands, no more' ($commands.Count -eq 3)
    Check 'a folder with spaces is quoted' ((Format-IcaclsCommand (@(Get-GatewayDirAclCommands 'C:\Pro Data\gateway' $spec))[1]) -eq 'icacls "C:\Pro Data\gateway" /reset /T /C /Q')
    $rule = { param($sid, $inherited = $false) [pscustomobject]@{ sid = $sid; name = $sid; rights = 'FullControl'; type = 'Allow'; inherited = $inherited; inheritance = 'ContainerInherit, ObjectInherit' } }
    $closed = [pscustomobject]@{ exists = $true; readable = $true; protected = $true; owner_sid = 'S-1-5-32-544'; entries = @((& $rule 'S-1-5-18'), (& $rule 'S-1-5-32-544')) }
    Check 'a folder set like the description matches' (Test-DirAccessMatchesSpec $closed $spec)
    $withUsers = [pscustomobject]@{ exists = $true; readable = $true; protected = $true; owner_sid = 'S-1-5-32-544'; entries = @($closed.entries + [pscustomobject]@{ sid = 'S-1-5-32-545'; name = 'Users'; rights = 'ReadAndExecute, Synchronize'; type = 'Allow'; inherited = $false; inheritance = 'ContainerInherit, ObjectInherit' }) }
    Check 'an extra Users entry does not match' (-not (Test-DirAccessMatchesSpec $withUsers $spec))
    $open = [pscustomobject]@{ exists = $true; readable = $true; protected = $false; owner_sid = 'S-1-5-21-1'; entries = @((& $rule 'S-1-5-18' $true), (& $rule 'S-1-5-32-544' $true)) }
    Check 'inherited from ProgramData does not match' (-not (Test-DirAccessMatchesSpec $open $spec))
    $closedText = Cyr '0437 0430 043a 0440 044b 0442 0430'   # zakryta
    Check 'status: closed folder says closed' ((@(Get-GatewayDirAccessLines 'D:\g' $closed $spec) -join ' ').Contains($closedText))
    $lines = @(Get-GatewayDirAccessLines 'D:\g' $withUsers $spec)
    Check 'status: an open folder lists who has access' ($lines.Count -eq 4 -and -not $lines[0].Contains($closedText) -and ($lines -join ' ').Contains('S-1-5-32-545'))
    $unreadable = [pscustomobject]@{ exists = $true; readable = $false; protected = $false; owner_sid = ''; entries = @() }
    Check 'status: unreadable (not an administrator) says so in one line' (@(Get-GatewayDirAccessLines 'D:\g' $unreadable $spec).Count -eq 1)
    Check 'status: no folder yet' (@(Get-GatewayDirAccessLines 'D:\g' ([pscustomobject]@{ exists = $false; readable = $false; protected = $false; owner_sid = ''; entries = @() }) $spec).Count -eq 1)
    $plain = Join-Path $work 'plain-folder'
    New-Item -ItemType Directory -Force -Path $plain | Out-Null
    $real = Get-DirAccess $plain
    Check 'a fresh temp folder reads as inherited, not closed' ($real.exists -and $real.readable -and -not $real.protected -and $real.entries.Count -gt 0 -and -not (Test-DirAccessMatchesSpec $real $spec))

    Write-Host 'Where the kit lies: a service only from Program Files'
    $places = @('C:\Program Files', 'C:\Program Files (x86)')
    foreach ($good in @('C:\Program Files\PrroWebCheckRig', 'c:\program files\PrroWebCheckRig\', 'C:\Program Files (x86)\PrroWebCheckRig')) {
        Check "a service may run from '$good'" ((Get-KitPlaceRefusal $good $places) -eq '')
    }
    foreach ($bad in @('C:\Users\cashier\Downloads\kit', 'C:\PrroWebCheckRig', 'C:\Program Files', 'C:\Program Files Copy\kit', 'C:\Program Files\..\kit', 'D:\Program Files\kit')) {
        $refusal = Get-KitPlaceRefusal $bad $places
        Check "refused from '$bad', naming it and setup.cmd" ($refusal.Contains($bad) -and $refusal.Contains('setup.cmd')) $refusal
    }
    Check 'the folders are the real ones of this Windows' (@(Get-ProgramFolders) -contains $env:ProgramFiles)

    Write-Host 'Who owns the data that is already there'
    $owner = { param($path, $sid, $exists = $true) [pscustomobject]@{ path = $path; exists = $exists; sid = $sid; name = "PC\$sid" } }
    $admin = 'S-1-5-21-1-500'
    $refusal = Get-DataOwnerRefusal @((& $owner 'D:\d' '' $false), (& $owner 'D:\d\gateway' '' $false)) $admin
    Check 'nothing there yet: accepted' ($refusal -eq '') $refusal
    $refusal = Get-DataOwnerRefusal @((& $owner 'D:\d' 'S-1-5-18'), (& $owner 'D:\d\gateway' 'S-1-5-32-544'), (& $owner 'D:\d\gateway\prro.toml' $admin)) $admin
    Check 'SYSTEM, Administrators and the administrator who installs: accepted' ($refusal -eq '') $refusal
    $refusal = Get-DataOwnerRefusal @((& $owner 'D:\d' 'S-1-5-32-544'), (& $owner 'D:\d\gateway' 'S-1-5-21-1-1001'), (& $owner 'D:\d\gateway\prro.toml' 'S-1-5-21-1-1001')) $admin
    Check 'a user''s folder and file: refused, naming the owner and a command for each' ($refusal.Contains('PC\S-1-5-21-1-1001') -and $refusal.Contains('icacls "D:\d\gateway" /setowner *S-1-5-32-544') -and $refusal.Contains('icacls "D:\d\gateway\prro.toml" /setowner *S-1-5-32-544')) $refusal
    Check 'and none for the folder that is fine' (-not $refusal.Contains('"D:\d"')) $refusal
    Check 'an owner that cannot be read: refused' ((Get-DataOwnerRefusal @(& $owner 'D:\d' '') $admin) -ne '')
    Check 'not an administrator (-DryRun): no owner of his own is accepted' ((Get-DataOwnerRefusal @(& $owner 'D:\d' $admin) '') -ne '')
    $here = Get-PathOwner $plain
    Check 'the owner of a real folder is read' ($here.exists -and $here.sid -match '^S-1-' -and $here.sid -eq (Get-DirAccess $plain).owner_sid) $here.sid
    Check 'a folder that is not there has none' (-not (Get-PathOwner (Join-Path $work 'no-such-folder')).exists)

    # ---- setup.ps1 itself (-DryRun, -Status), fake kit -------------------------------------
    $files = @('PrroWebCheckTee.dll', 'install.ps1', 'uninstall.ps1', 'status.ps1', 'smoke.ps1', 'mode.ps1', 'prro-webcheck-mirror.exe',
        'setup.cmd', 'uninstall.cmd', 'status.cmd', 'summary.cmd', 'prro.exe', 'rehearsal.ps1', 'rig-mapping.ps1',
        'rig-webcheck.ps1', 'mapping.ps1', 'mapping.cmd', 'gateway-setup.cmd', 'gateway-install.cmd', 'gateway-add-register.cmd', 'gateway-start.cmd',
        'mirror-start.cmd', 'gateway-service-on.cmd', 'gateway-service-off.cmd', 'autostart-on.cmd', 'autostart-off.cmd',
        'journal.cmd', 'reconcile.cmd', 'rehearsal-status.cmd', 'README.txt',
        'rig-mode.ps1', 'rig-answer.ps1', 'rig-print.ps1', 'webcheck-answer-service-on.cmd', 'webcheck-answer-service-off.cmd', 'webcheck-answer-on.cmd',
        'webcheck-answer-off.cmd', 'webcheck-answer-status.cmd', 'webcheck-answer-trial.ps1', 'webcheck-answer-trial.cmd',
        'setup-files-only.cmd', 'webcheck-replacement.txt')
    foreach ($name in $files) { [IO.File]::WriteAllText((Join-Path $kit $name), "exit 0`r`n") }
    foreach ($name in @('prro.exe', 'PrroWebCheckTee.dll')) { Set-Content -LiteralPath (Join-Path $kit $name) -Stream 'Zone.Identifier' -Value "[ZoneTransfer]`r`nZoneId=3" }
    $env:PRRO_RIG_DATA = $rigData
    $dryInstall = Join-Path $work 'never-created\PrroWebCheckRig'

    Write-Host 'setup.ps1 -DryRun, Smart App Control on'
    $run = Invoke-Kit "-DryRun -InstallDir '$dryInstall'" '{"sac": 1, "defender": null}'
    Check 'exits 1 with the stop line' ($run.code -eq 1 -and $run.out.Contains($stopped)) "exit=$($run.code)"
    Check 'nothing created' (-not (Test-Path -LiteralPath (Split-Path -Parent $dryInstall)))
    Check 'stopped before the 1C check and the smoke test' (-not $run.out.Contains('== 1.'))

    Write-Host 'setup.ps1 -DryRun, evaluation mode, no Defender, two marked files'
    $run = Invoke-Kit "-DryRun -InstallDir '$dryInstall'" '{"sac": 2, "defender": null}'
    Check 'exits 0' ($run.code -eq 0) "exit=$($run.code)"
    Check 'warns about evaluation mode' ($run.out.Contains($evaluation))
    Check 'says no exclusions (another antivirus or no Defender)' ($run.out.Contains($otherAv))
    # The dummy files plus setup.ps1 and rig-trust.ps1 copied above.
    $kitFileCount = $files.Count + 2
    Check "counts the marked kit files: 2 of $kitFileCount" ($run.out.Contains("2 $(Cyr '0437') $kitFileCount "))
    Check 'nothing created' (-not (Test-Path -LiteralPath (Split-Path -Parent $dryInstall)))
    if ($run.code -ne 0) { Write-Host $run.out }

    Write-Host 'setup.ps1 -DryRun, Defender active'
    $run = Invoke-Kit "-DryRun -InstallDir '$dryInstall'" ('{"sac": 0, "defender": {"AMRunningMode": "Normal", "AntivirusEnabled": true, "RealTimeProtectionEnabled": true}}')
    Check 'exits 0 and names the three folders it would exclude' ($run.code -eq 0 -and $run.out.Contains($dryInstall) -and $run.out.Contains($rigData) -and $run.out.Contains((Join-Path $env:ProgramData 'PrroWebCheckTee'))) "exit=$($run.code)"
    Check 'never a WebCheck folder' (-not $run.out.Contains((Join-Path $env:ProgramData 'WebCheck') + '\') -and -not ($run.out -match [regex]::Escape($env:ProgramData) + '\\WebCheck(\s|$)'))
    Check 'nothing created' (-not (Test-Path -LiteralPath (Split-Path -Parent $dryInstall)))

    Write-Host 'setup.ps1 -DryRun -FilesOnly'
    # The fake kit's install.ps1 fails: the run passes only when it is not asked.
    [IO.File]::WriteAllText((Join-Path $kit 'install.ps1'), "exit 7`r`n")
    $run = Invoke-Kit "-DryRun -InstallDir '$dryInstall'" '{"sac": 0, "defender": null}'
    Check 'without the switch the tee is tried' ($run.code -eq 1) "exit=$($run.code)"
    $run = Invoke-Kit "-DryRun -FilesOnly -InstallDir '$dryInstall'" '{"sac": 0, "defender": null}'
    Check 'with it the tee is not installed' ($run.code -eq 0 -and $run.out.Contains('-FilesOnly')) "exit=$($run.code)"
    [IO.File]::WriteAllText((Join-Path $kit 'install.ps1'), "exit 0`r`n")

    Write-Host 'setup.ps1 -Status'
    Write-ExclusionRecord (Join-Path $rigData 'defender-exclusions.json') @($installDir, $rigData)
    $run = Invoke-Kit '-Status' '{"sac": 0, "defender": null}'
    Check 'exits 0, shows the three lines and the recorded exclusions' ($run.code -eq 0 -and $run.out.Contains('Smart App Control') -and $run.out.Contains($otherAv) -and $run.out.Contains('Zone.Identifier') -and $run.out.Contains($installDir) -and $run.out.Contains($rigData)) "exit=$($run.code)"
    if ($run.code -ne 0) { Write-Host $run.out }
}
finally {
    $env:PRRO_RIG_DATA = $savedRigData
    $env:PRRO_KIT_FAKE_READINGS = $savedFake
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "KIT TRUST TESTS FAILED: $failures of $checks check(s)."
    exit 1
}
Write-Host "Kit trust tests passed: $checks checks ($($PSVersionTable.PSEdition) $($PSVersionTable.PSVersion))."
