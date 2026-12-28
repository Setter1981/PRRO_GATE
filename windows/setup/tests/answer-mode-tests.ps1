<#
.SYNOPSIS
  Tests of the kit's "the gateway answers 1C instead of WebCheck" (windows/setup/rig-answer.ps1):
  which condition a PC is in, when it may be switched on, what switching on and off does, what the
  status shows. And of the print service's part (windows/setup/rig-print.ps1): the address, the
  firewall rule.

.DESCRIPTION
  Self-contained; runs in Windows PowerShell 5.1 and in pwsh:

      powershell -NoProfile -ExecutionPolicy Bypass -File windows\setup\tests\answer-mode-tests.ps1

  Only the pure functions are called, on invented data: no registry, no service, no gateway. The
  scripts that use them (rehearsal.ps1, webcheck-answer-trial.ps1) are parsed, not run. ASCII on
  purpose, as the other tests here.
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

$source = Split-Path -Parent $PSScriptRoot
$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-answer-mode-tests-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $work | Out-Null

$ours = @{
    'WebCheck.ClassFiscal' = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}'
    'AddIn.vk_WebCheck'    = '{c4d9a2e6-8b31-4f70-a5c8-2e6f0b9d7a14}'
}
$theirs = '{0F2E8C47-1D3B-4A5E-9C6F-7B8A9D0E1F01}'

# The PC's registry as Read-WebCheckFacts would read it. $com, $addIn: ours, theirs or ''.
function New-Pc([string]$com, [string]$addIn, [string]$mode = '', [string]$installedFor = '', [bool]$nothingBehind = $false) {
    $class = { param($progId, $who) if ($who -eq 'ours') { $ours[$progId] } elseif ($who -eq 'theirs') { $theirs } else { '' } }
    return New-WebCheckFacts @{
        'WebCheck.ClassFiscal' = (& $class 'WebCheck.ClassFiscal' $com); 'AddIn.vk_WebCheck' = (& $class 'AddIn.vk_WebCheck' $addIn)
        'WebCheckServer.ClassFiscal' = ''; 'AddIn.vk_WebCheckServer' = ''
    } $mode '' $installedFor $nothingBehind
}
function New-Register([string]$webcheck, [string]$gateway, [int]$port, [bool]$answers = $true) {
    return [pscustomobject]@{ webcheck = $webcheck; gateway = $gateway; port = $port; answers = $answers }
}
function New-State([string]$json) { return ($json | ConvertFrom-Json) }

try {
    # As build.sh ships them: a byte-order mark and CRLF.
    $bom = New-Object System.Text.UTF8Encoding($true)
    Write-Host 'Parsing'
    foreach ($name in @('rig-answer.ps1', 'rig-print.ps1', 'rig-mapping.ps1', 'rehearsal.ps1', 'setup.ps1', 'webcheck-answer-trial.ps1',
            'print-service-trial.ps1', 'print-session-trial.ps1')) {
        $text = [IO.File]::ReadAllText((Join-Path $source $name), [Text.Encoding]::UTF8)
        [IO.File]::WriteAllText((Join-Path $work $name), (($text -replace "`r`n", "`n") -replace "`n", "`r`n"), $bom)
        $tokens = $null; $errors = $null
        [void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path $work $name), [ref]$tokens, [ref]$errors)
        Check "$name parses" (@($errors).Count -eq 0) "$(@($errors) -join '; ')"
    }
    . (Join-Path $work 'rig-mapping.ps1')
    . (Join-Path $work 'rig-answer.ps1')
    . (Join-Path $work 'rig-print.ps1')

    Write-Host 'The four entry points are the installer''s'
    $installer = [IO.File]::ReadAllText((Join-Path (Split-Path -Parent $source) 'webcheck-tee\install.ps1'), [Text.Encoding]::UTF8)
    foreach ($entry in $AnswerEntries) {
        Check $entry.ProgId ($installer -match ("ProgId = '" + [regex]::Escape($entry.ProgId) + "';\s+TeeClsid = '" + [regex]::Escape($entry.OurClsid) + "'"))
    }

    Write-Host 'Condition, and what "on" and "off" do in it'
    # name, the PC, condition, on, off
    $rows = @(
        @('WebCheck alone',                      (New-Pc 'theirs' 'theirs'),                          'webcheck', 'install',                  'nothing'),
        @('the tee',                             (New-Pc 'ours' 'ours'),                              'tee',      'install',                  'nothing'),
        @('the tee, its mode written',           (New-Pc 'ours' 'ours' 'tee'),                        'tee',      'install',                  'nothing'),
        @('the tee on the COM object alone',     (New-Pc 'ours' ''),                                  'tee',      'refuse',                   'nothing'),
        @('answer where the tee was in use',     (New-Pc 'ours' 'ours' 'answer'),                     'answer',   'install',                  'mode_tee'),
        @('answer over WebCheck alone',          (New-Pc 'theirs' 'ours' 'Answer ' 'answer'),         'answer',   'install',                  'uninstall'),
        @('answer without WebCheck',             (New-Pc '' 'ours' 'answer' 'answer' $true),          'answer',   'install_without_webcheck', 'uninstall'),
        @('no WebCheck, but the tee''s mode',    (New-Pc '' 'ours' 'tee' 'answer' $true),             'broken',   'install_without_webcheck', 'uninstall'),
        @('a mode that is none',                 (New-Pc 'ours' 'ours' 'both'),                       'broken',   'install',                  'mode_tee'),
        @('a mode that is none, for the answer', (New-Pc 'theirs' 'ours' 'both' 'answer'),            'broken',   'install',                  'uninstall'),
        @('WebCheck took its entry back',        (New-Pc 'theirs' 'theirs' 'answer' 'answer'),        'webcheck', 'install',                  'nothing'),
        @('WebCheck without its add-in',         (New-Pc 'theirs' ''),                                'webcheck', 'refuse',                   'nothing'),
        @('nothing at all',                      (New-Pc '' ''),                                      'none',     'install_without_webcheck', 'nothing')
    )
    foreach ($row in $rows) {
        $condition = (Get-MachineCondition $row[1]).name
        $on = (Get-AnswerOnPlan $row[1]).action
        $off = (Get-AnswerOffPlan $row[1]).action
        Check "$($row[0]): $($row[2]), on: $($row[3]), off: $($row[4])" ($condition -eq $row[2] -and $on -eq $row[3] -and $off -eq $row[4]) "got $condition, $on, $off"
    }
    Check 'every condition has a line' (@($rows | Where-Object { -not (Get-MachineCondition $_[1]).line }).Count -eq 0)

    Write-Host 'Refusals of "on"'
    $registers = @((New-Register '4000000001' '4000000101' 18080), (New-Register '4000000002' '4000000102' 18081))
    $state = New-State '{"registers":[{"register":"4000000002","gateway_register":"4000000102","gateway":"http://127.0.0.1:18081","printer":null},{"register":"4000000001","gateway_register":"4000000101","gateway":"http://127.0.0.1:18080/","printer":"front"}],"pending":[],"orphans":[],"not_printed":[]}'
    $service = [pscustomobject]@{ installed = $true; running = $true; state = $state }
    Check 'everything answers: none' (@(Get-AnswerOnRefusals $registers $service).Count -eq 0) "$(@(Get-AnswerOnRefusals $registers $service) -join '; ')"
    $silent = @($registers[0], (New-Register '4000000002' '4000000102' 18081 $false))
    $refusals = @(Get-AnswerOnRefusals $silent $service)
    Check 'the gateway silent about ONE register: refused, that one named' ($refusals.Count -eq 1 -and $refusals[0].Contains('4000000102') -and -not $refusals[0].Contains('4000000101')) ($refusals -join '; ')
    $refusals = @(Get-AnswerOnRefusals $registers ([pscustomobject]@{ installed = $false; running = $false; state = $null }))
    Check 'no answering service: refused, what installs it named' ($refusals.Count -eq 1 -and $refusals[0].Contains('webcheck-answer-service-on.cmd')) ($refusals -join '; ')
    foreach ($running in $true, $false) {
        $refusals = @(Get-AnswerOnRefusals $registers ([pscustomobject]@{ installed = $true; running = $running; state = $null }))
        Check "the service installed, running=$running, silent: refused" ($refusals.Count -eq 1) ($refusals -join '; ')
    }
    $refusals = @(Get-AnswerOnRefusals @($registers[0]) $service)
    Check 'the service has other registers than the kit: refused' ($refusals.Count -eq 1 -and $refusals[0].Contains('4000000102')) ($refusals -join '; ')
    $moved = @((New-Register '4000000001' '4000000101' 18090), $registers[1])
    Check 'the same register at another address: refused' (@(Get-AnswerOnRefusals $moved $service).Count -eq 1)
    Check 'a state without registers (another build): refused' (@(Get-AnswerOnRefusals $registers ([pscustomobject]@{ installed = $true; running = $true; state = (New-State '{"pending":[]}') })).Count -eq 1)

    Write-Host 'What the status shows'
    $busy = New-State '{"registers":[{"register":"4000000001","gateway_register":"4000000101","gateway":"http://127.0.0.1:18080","printer":"front"}],"pending":[{"key":"k1","register":"4000000001"}],"orphans":[{"key":"k2","register":"4000000001"},{"key":"k3","register":"4000000001"}],"not_printed":[{"register":"4000000001","document_id":"d2","code":"queue_full","at":"2026-12-23T11:00:00Z"},{"register":"4000000001","document_id":"d1","code":"unknown_printer","at":"2026-12-23T10:00:00Z"}]}'
    $lines = @(Get-AnswerServiceLines ([pscustomobject]@{ installed = $true; running = $true; state = $busy }) 'SVC') -join "`n"
    Check 'the service, the register, its printer' ($lines.Contains('SVC') -and $lines.Contains('4000000001 -> ') -and $lines.Contains('front')) $lines
    Check 'pending and orphans counted, what lists them named' ($lines -match ': 1;[^\n]*: 2\.' -and $lines.Contains('answer-pending list')) $lines
    Check 'the LAST print failure' ($lines.Contains('queue_full') -and -not $lines.Contains('unknown_printer')) $lines
    $lines = @(Get-AnswerServiceLines $service 'SVC') -join "`n"
    Check 'nothing pending: nobody is sent to answer-pending' (-not $lines.Contains('answer-pending')) $lines
    Check 'not installed: one line' (@(Get-AnswerServiceLines ([pscustomobject]@{ installed = $false; running = $false; state = $null }) 'SVC').Count -eq 1)

    Write-Host 'The service''s installation'
    Check 'the print service''s address: its settings''' ((Get-PrintServiceUrl "# c`r`nlisten = `"127.0.0.1:9200`"`r`n[[printer]]`r`n") -eq 'http://127.0.0.1:9200')
    Check 'none given, or in another section: the usual one' ((Get-PrintServiceUrl '') -eq 'http://127.0.0.1:9120' -and (Get-PrintServiceUrl "[[printer]]`nlisten = `"127.0.0.1:9`"") -eq 'http://127.0.0.1:9120')
    $mapping = [pscustomobject]@{ registers = $registers; cashiers = @([pscustomobject]@{ webcheck = '1'; gateway = '3123456789' }); pay_forms = @() }
    $line = @(Get-AnswerServiceArguments 'SVC' $mapping 'http://127.0.0.1:9120' @{ '4000000002' = 'back' } 'C:\Beats') -join ' '
    $expected = 'service install --answer --name SVC -- --gateway http://127.0.0.1:18080 --fn-map 4000000001=4000000101 --fn-map 4000000002=4000000102 --gateway-map 4000000102=http://127.0.0.1:18081 --cashier-map 1=3123456789 --print-url http://127.0.0.1:9120 --printer-map 4000000002=back --heartbeat-dir C:\Beats'
    Check 'its command line' ($line -eq $expected) $line
    $line = @(Get-AnswerServiceArguments 'SVC' $mapping 'http://127.0.0.1:9120' @{} 'C:\Beats') -join ' '
    Check 'without a printer: no print options' (-not $line.Contains('--print')) $line

    Write-Host 'The print service: its address, the firewall rule, whose service it is'
    $starter = [IO.File]::ReadAllText((Join-Path $source 'print-service.toml'), [Text.Encoding]::UTF8)
    Check 'the starter settings: this computer only' ((Get-PrintListen $starter) -eq '127.0.0.1:9120' -and (Test-PrintLoopback (Get-PrintListen $starter)))
    # the settings' listen, this computer only?, the port, the address for a program of this computer
    $rows = @(
        @('127.0.0.1:9120',       $true,  9120, 'http://127.0.0.1:9120'),
        @('127.0.0.2:9121',       $true,  9121, 'http://127.0.0.2:9121'),
        @('[::1]:9120',           $true,  9120, 'http://[::1]:9120'),
        @('0.0.0.0:9122',         $false, 9122, 'http://127.0.0.1:9122'),
        @('[::]:9120',            $false, 9120, 'http://[::1]:9120'),
        @('192.0.2.7:9200',       $false, 9200, 'http://192.0.2.7:9200'),
        @('[2001:db8::7]:9200',   $false, 9200, 'http://[2001:db8::7]:9200')
    )
    foreach ($row in $rows) {
        $url = Get-PrintServiceUrl "listen = `"$($row[0])`""
        $parts = Split-PrintListen $row[0]
        Check "$($row[0]): loopback $($row[1]), port $($row[2]), $($row[3])" ((Test-PrintLoopback $row[0]) -eq $row[1] -and $null -ne $parts -and $parts.port -eq $row[2] -and $url -eq $row[3]) "got $url"
    }
    foreach ($bad in @('', 'localhost:9120', '9120', '0.0.0.0', '127.0.0.1:99999')) {
        Check "'$bad' is no address, and never loopback" ($null -eq (Split-PrintListen $bad) -and -not (Test-PrintLoopback $bad))
    }
    Check 'an address in single quotes' ((Get-PrintListen "listen = '0.0.0.0:9120'") -eq '0.0.0.0:9120')
    $exe = 'C:\Program Files\PrroWebCheckRig\print-service.exe'
    $add = @(Get-PrintFirewallArguments 'add' $exe 9122)
    foreach ($part in @('dir=in', 'action=allow', 'protocol=TCP', 'localport=9122', "program=$exe", 'profile=domain,private', 'name=PrroPrintService')) {
        Check "the rule: $part" ($add -ccontains $part) ($add -join ' ')
    }
    $wide = @(Get-PrintFirewallArguments 'add' $exe 9122 $true)
    Check 'asked for: the same rule, for public networks too' (($wide -join ' ') -ceq (($add -join ' ') -replace 'profile=domain,private', 'profile=domain,private,public')) ($wide -join ' ')
    # The networks the computer is on, as Get-ConnectedNetworks gives them; the script's path has a quote.
    $home1 = [pscustomobject]@{ name = 'Shop'; index = 7; category = 'Private' }
    $domain = [pscustomobject]@{ name = 'Office'; index = 8; category = 'DomainAuthenticated' }
    $public1 = [pscustomobject]@{ name = 'Network 2'; index = 12; category = 'Public' }
    $public2 = [pscustomobject]@{ name = 'Guests'; index = 15; category = 'Public' }
    $on = 'C:\Shop''s\print-service-on.cmd'
    Check 'no public network, or not known: nothing is said' (@(Get-PublicNetworkLines @($home1, $domain) $on).Count -eq 0 -and @(Get-PublicNetworkLines @() $on).Count -eq 0)
    $lines = @(Get-PublicNetworkLines @($home1, $public1) $on)
    $text = $lines -join "`n"
    Check 'a public network: it is named, the others are not' ($text.Contains('Network 2') -and -not $text.Contains([string][char]0xAB + 'Shop')) $text
    $commands = @($lines | Where-Object { $_ -match '^ {5}\S' } | ForEach-Object { $_.Trim() })
    Check 'two ways out, a ready command each' ($commands.Count -eq 2 -and $commands[0] -ceq 'Set-NetConnectionProfile -InterfaceIndex 12 -NetworkCategory Private' -and $commands[1] -ceq '& ''C:\Shop''''s\print-service-on.cmd'' -PublicNetworks') ($commands -join ' | ')
    foreach ($command in $commands) {
        $tokens = $null; $errors = $null
        [void][System.Management.Automation.Language.Parser]::ParseInput($command, [ref]$tokens, [ref]$errors)
        Check "it can be pasted: $command" (@($errors).Count -eq 0)
    }
    $text = @(Get-PublicNetworkLines @($public1, $public2) $on) -join "`n"
    Check 'two public networks: both named, one command' ($text.Contains('Network 2') -and $text.Contains('Guests') -and $text.Contains('-InterfaceIndex 12,15 ')) $text
    foreach ($what in 'show', 'delete') {
        $line = @(Get-PrintFirewallArguments $what) -join ' '
        Check "$what goes by our name alone" ($line -ceq "advfirewall firewall $what rule name=PrroPrintService") $line
    }
    $config = 'C:\ProgramData\PrroWebCheckRig\print-service\print-service.toml'
    Check 'installed by this kit' (Test-PrintServiceIsOurs "`"$($exe.ToUpper())`" service run --config $config --name PrroPrintService" $exe $config)
    Check 'other settings: not ours' (-not (Test-PrintServiceIsOurs "`"$exe`" service run --name PrroPrintService" $exe $config))
    Check 'another program: not ours' (-not (Test-PrintServiceIsOurs "C:\other\print-service.exe service run --config $config" $exe $config))
}
finally { Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue }

Write-Host ''
if ($failures -gt 0) {
    Write-Host "ANSWER MODE TESTS FAILED: $failures of $checks check(s)."
    exit 1
}
Write-Host "Answer mode tests passed: $checks checks ($($PSVersionTable.PSVersion))."
