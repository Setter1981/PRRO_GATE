<#
.SYNOPSIS
  Проба всей цепочки без 1С: компонента -> служба ответов -> шлюз -> печать.

.DESCRIPTION
  ВЫПУСКАЕТ НАСТОЯЩИЕ ДОКУМЕНТЫ кассы, номер которой ей дали. Сама номер не подставляет никогда:
  печатает его и ждёт слова yes.

  Запускает рядом, на своих портах и в своей папке в %TEMP%, службу ответов
  (prro-webcheck-mirror.exe answer, в консольном виде) и, если она есть в комплекте, службу печати
  с принтером «в файл». Загружает компоненту (PrroWebCheckTee.dll) в этот процесс PowerShell в
  режиме answer - мимо реестра - и зовёт её, как 1С (так же, как smoke.ps1):

    подключение - состояние - открытие смены, если закрыта - один чек продажи за наличные -
    внесение - X-отчёт - состояние

  После каждого вызова показывает, что он вернул и что говорит о кассе шлюз. Первый же документ,
  который не выпущен, останавливает пробу. Смену НЕ закрывает никогда.

  Не ставит и не переключает ничего: ни служб, ни реестра; установленные службы ответов и печати не
  трогает. Режим компоненты, который был, проверяется в начале и в конце. Права администратора не
  нужны.

  После удачной пробы остаются документы кассы, открытая смена и её наличные; папка удаляется. После
  неудачной папка остаётся: в ней чеки пробы, журнал и причина.

.PARAMETER Gateway
  Адрес шлюза этой кассы, например http://127.0.0.1:18080.

.PARAMETER Register
  Номер кассы на шлюзе (10 цифр). Единственная, которой касается проба.

.PARAMETER Cashier
  РНОКПП кассира, заведённого на этой кассе; если смена уже открыта - того, кто её открыл.

.PARAMETER Tax
  Ставка строки чека, как её пишет 1С: 20 (группа А), 0, 7, none (без ПДВ).

.PARAMETER Amount
  Сумма чека и сумма внесения.
#>
[CmdletBinding()]
param(
    [Parameter(Position = 0)][string]$Gateway = '',
    [Parameter(Position = 1)][string]$Register = '',
    [Parameter(Position = 2)][string]$Cashier = '',
    [string]$Tax = '20',
    [string]$Amount = '1.00',
    [int]$Port = 18098,
    [int]$PrintPort = 9128
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Step([string]$text) { Write-Host ''; Write-Host "== $text" -ForegroundColor Cyan }
function Fail([string]$text) { Write-Host ''; Write-Host "ОШИБКА: $text" -ForegroundColor Red; exit 1 }

$Kit = $PSScriptRoot
$answerExe = Join-Path $Kit 'prro-webcheck-mirror.exe'
$printExe = Join-Path $Kit 'print-service.exe'
$dll = Join-Path $Kit 'PrroWebCheckTee.dll'
. (Join-Path $Kit 'rig-answer.ps1')

if (-not $Gateway -or -not $Register -or -not $Cashier) {
    Fail "нужны три значения: адрес шлюза, номер кассы, РНОКПП кассира.`n  webcheck-answer-trial.cmd http://127.0.0.1:ПОРТ НОМЕР_КАССЫ РНОКПП_КАССИРА"
}
$Gateway = $Gateway.TrimEnd('/')
if ($Gateway -notmatch '^http://[^/\s]+$') { Fail "адрес шлюза - http://АДРЕС:ПОРТ, а дано: $Gateway" }
if ($Register -notmatch '^\d{10}$') { Fail "номер кассы - ровно 10 цифр, а дано: $Register" }
if ($Cashier -notmatch '^\d{10}$') { Fail 'РНОКПП кассира - ровно 10 цифр.' }
if ($Amount -notmatch '^\d{1,3}\.\d{2}$') { Fail 'сумма - от 0.01 до 999.99, с точкой и двумя знаками.' }
if ($Tax -notmatch '^[0-9a-z/]{1,5}$') { Fail 'ставка - 20, 0, 7 или none.' }
foreach ($file in @($answerExe, $dll)) { if (-not (Test-Path -LiteralPath $file)) { Fail "в комплекте нет файла $file" } }
if ([Environment]::Version.Major -lt 4) { Fail 'нужен PowerShell 3.0 или новее.' }

function Get-RegisterStatus { return Invoke-RestMethod -Uri "$Gateway/v1/status/$Register" -TimeoutSec 10 }
function Show-Register([string]$when) {
    try {
        $s = Get-RegisterStatus
        Write-Host "      шлюз ${when}: режим $($s.node_mode), смена $($s.shift_state), следующий документ № $($s.next_local_number)"
    }
    catch { Write-Host "      шлюз ${when}: не отвечает ($($_.Exception.Message))" -ForegroundColor Yellow }
}

Step 'Касса'
try { $status = Get-RegisterStatus }
catch { Fail "шлюз $Gateway не отвечает о кассе ${Register}: $($_.Exception.Message) Ничего не выпущено." }
$mode = [string](@(Get-Field $status 'fiscal_mode') -join '')
$server = switch ($mode) { 'test' { 'ТЕСТОВАЯ (тестовый сервер налоговой)' } 'prod' { 'БОЕВАЯ - документы уйдут в НАСТОЯЩУЮ налоговую' } default { 'режим неизвестен - считайте боевой' } }
$before = (Get-MachineCondition (Read-WebCheckFacts)).line
Write-Host "  Шлюз: $Gateway"
Write-Host "  Касса: $Register - $server; режим $($status.node_mode), смена $($status.shift_state)"
Write-Host "  1С на этом компьютере сейчас: $before"
Write-Host ''
Write-Host "Проба выпустит НАСТОЯЩИЕ документы кассы ${Register} в той налоговой, на которую настроена эта касса: чек продажи на $Amount грн, внесение $Amount грн и, если смена закрыта, открытие смены; смена останется открытой." -ForegroundColor Yellow
$raw = Read-Host "Выпускать на кассе ${Register}? Введите yes"
if ($null -eq $raw -or $raw.Trim() -ne 'yes') { Fail 'Отменено. Ничего не выпущено и не запущено.' }

foreach ($p in @($Port, $PrintPort)) {
    $probe = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Loopback, $p)
    try { $probe.Start(); $probe.Stop() } catch { Fail "порт $p занят: укажите другой (-Port, -PrintPort). Ничего не выпущено." }
}

$work = Join-Path ([IO.Path]::GetTempPath()) ('prro-answer-trial-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
$out = Join-Path $work 'printed'
New-Item -ItemType Directory -Force -Path $work, $out | Out-Null
$utf8 = New-Object Text.UTF8Encoding($false)
$started = @()
$savedSpool = $env:PRRO_WEBCHECK_TEE_SPOOL
$savedCompanions = $env:PRRO_WEBCHECK_TEE_COMPANIONS
$passed = $false

# Запускает программу комплекта без окна; ждёт, пока $url ответит.
function Start-Trial([string]$exe, [string[]]$arguments, [string]$name, [string]$url) {
    $quoted = @($arguments | ForEach-Object { if ($_ -match '\s') { "`"$_`"" } else { $_ } })
    $process = Start-Process -FilePath $exe -ArgumentList $quoted -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $work "$name.out.txt") -RedirectStandardError (Join-Path $work "$name.err.txt")
    $script:started += $process
    for ($i = 0; $i -lt 40; $i++) {
        try { Invoke-RestMethod -Uri $url -TimeoutSec 3 | Out-Null; return } catch { Start-Sleep -Milliseconds 250 }
        if ($process.HasExited) { break }
    }
    throw "$name не запустилась: $((Get-Content -LiteralPath (Join-Path $work "$name.err.txt") -ErrorAction SilentlyContinue) -join ' ')"
}

# Один вызов компоненты, как его делает 1С. Возвращает { ok, ret, params, reason }.
function Invoke-AddIn([string]$name, [object[]]$parameters) {
    [int]$number = -1
    $addIn.FindMethod($name, [ref]$number)
    [object]$returned = $null
    [Array]$values = $parameters
    $addIn.CallAsFunc($number, [ref]$returned, [ref]$values)
    $ok = $returned -eq $true
    $reason = ''
    if (-not $ok) {
        [object]$code = $null
        [Array]$last = [object[]]@('')
        $addIn.FindMethod('GetLastError', [ref]$number)
        $addIn.CallAsFunc($number, [ref]$code, [ref]$last)
        $reason = "$code, $($last.GetValue(0))"
    }
    $shown = @($values | ForEach-Object { $text = [string]$_; if ($text.Length -gt 60) { $text.Substring(0, 57) + '...' } else { $text } }) -join ' | '
    if ($ok) { Write-Host "  $name -> $returned   [$shown]" -ForegroundColor Green }
    else { Write-Host "  $name -> $returned   причина: $reason" -ForegroundColor Red }
    return [pscustomobject]@{ ok = $ok; ret = $returned; params = @($values); reason = $reason }
}
function Invoke-Document([string]$name, [object[]]$parameters) {
    $call = Invoke-AddIn $name $parameters
    Show-Register 'после'
    if (-not $call.ok) { throw "$name не выпущен: $($call.reason)" }
}

try {
    $env:PRRO_WEBCHECK_TEE_SPOOL = Join-Path $work 'spool'
    $env:PRRO_WEBCHECK_TEE_COMPANIONS = Join-Path $work 'companions'

    Step 'Запуск пробных служб'
    $arguments = @('answer', '--gateway', $Gateway, '--fn-map', "$Register=$Register", '--listen', "127.0.0.1:$Port",
        '--state', (Join-Path $work 'state.json'), '--journal-dir', (Join-Path $work 'journal'))
    $printing = Test-Path -LiteralPath $printExe
    if ($printing) {
        $config = Join-Path $work 'print-service.toml'
        $toml = "listen = `"127.0.0.1:$PrintPort`"`r`n`r`n[[printer]]`r`nname = `"trial`"`r`nmethod = `"file`"`r`ndir = `"$($out.Replace('\', '/'))`"`r`nbase = `"80mm`"`r`ncode_page = `"cp1251`"`r`n"
        [IO.File]::WriteAllText($config, $toml, $utf8)
        Start-Trial $printExe @('--config', $config) 'print-service' "http://127.0.0.1:$PrintPort/v1/printers"
        Write-Host "  служба печати: порт $PrintPort, принтер - файлы в $out"
        $arguments += @('--print-url', "http://127.0.0.1:$PrintPort", '--printer-map', "$Register=trial")
    }
    else { Write-Host '  службы печати в комплекте нет: проба идёт без печати' -ForegroundColor Yellow }
    Start-Trial $answerExe $arguments 'answer' "http://127.0.0.1:$Port/v1/addin/state"
    Write-Host "  служба ответов: порт $Port"

    # Как в smoke.ps1: класс из файла, не через COM и реестр; таймер heartbeat выключен.
    $assembly = [Reflection.Assembly]::LoadFile($dll)
    $assembly.GetType('PrroWebCheckTee.Heartbeat', $true).GetField('TimerEnabled', [Reflection.BindingFlags]'NonPublic, Static').SetValue($null, $false)
    $behind = $assembly.GetType('PrroWebCheckTee.AddInMode', $true).GetMethod('Behind', [Reflection.BindingFlags]'Public, Static')
    $class = $assembly.GetType('PrroWebCheckTee.VkWebCheckTee', $true)
    $constructor = $class.GetConstructor([Reflection.BindingFlags]'NonPublic, Instance', $null, [Type[]]@([object]), $null)
    $addIn = $constructor.Invoke([object[]]@(, $behind.Invoke($null, [object[]]@('answer', "http://127.0.0.1:$Port"))))

    Step 'Вызовы'
    $who = "<InputParameters><Parameters CashierVATIN=`"$Cashier`"/></InputParameters>"
    if (-not (Invoke-AddIn 'SetParameter' @('FN', $Register)).ok) { throw 'номер кассы не принят' }
    if (-not (Invoke-AddIn 'Open' @('')).ok) { throw 'подключение не удалось' }
    $state = Invoke-AddIn 'GetCurrentStatus' @('', 0, 0, 0, '')
    if (-not $state.ok) { throw 'состояние не получено' }
    Show-Register 'до'
    # Параметр 3: 1 - смена закрыта, 2 - открыта.
    if ([int]$state.params[3] -ne 2) { Invoke-Document 'OpenShift' @('', $who, '', 0, '') }
    else { Write-Host '  смена уже открыта - не открывается' }

    $check = "<CheckPackage><Parameters PaymentType=`"1`" CashierVATIN=`"$Cashier`"/><Positions><FiscalString Name=`"Проба`" Quantity=`"1`" Price=`"$Amount`" SumWithDiscount=`"$Amount`" Tax=`"$Tax`"/></Positions><Payments Cash=`"$Amount`"/></CheckPackage>"
    Invoke-Document 'ProcessCheck' @('', $false, $check, 0, 0, '', '')
    Invoke-Document 'CashInOutcome' @('', $who, [double]::Parse($Amount, [Globalization.CultureInfo]::InvariantCulture))
    Invoke-Document 'PrintXReport' @('', $who)
    [void](Invoke-AddIn 'GetCurrentStatus' @('', 0, 0, 0, ''))

    Step 'Служба ответов'
    $answered = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/v1/addin/state" -TimeoutSec 10
    foreach ($line in @(Get-AnswerServiceLines ([pscustomobject]@{ installed = $true; running = $true; state = $answered }) 'проба')) { Write-Host "  $line" }

    $enough = $true
    if ($printing) {
        Step 'Напечатано (в файлы)'
        $files = @()
        for ($i = 0; $i -lt 20; $i++) {
            $files = @(Get-ChildItem -LiteralPath $out -Filter '*.prn' | Sort-Object LastWriteTime, Name)
            if ($files.Count -ge 3) { break }
            Start-Sleep -Milliseconds 500
        }
        $enough = $files.Count -ge 3
        Write-Host "  файлов: $($files.Count) (чек, внесение, X-отчёт)" -ForegroundColor $(if ($enough) { 'Green' } else { 'Red' })
        if ($files.Count -gt 0) {
            Write-Host "  начало первого, $($files[0].Name) (команды принтера убраны приблизительно):"
            $text = [Text.Encoding]::GetEncoding(1251).GetString([IO.File]::ReadAllBytes($files[0].FullName))
            $text = $text -replace '[\x1B\x1D][\x20-\x7E][\x00-\x1F]?', '' -replace '[\x00-\x09\x0B-\x1F]', ''
            foreach ($line in @($text -split "`n" | Where-Object { $_.Trim() } | Select-Object -First 14)) { Write-Host "      $line" }
        }
    }
    $passed = $enough -and @(Get-Field $answered 'pending').Count -eq 0 -and @(Get-Field $answered 'orphans').Count -eq 0
}
catch { Write-Host ''; Write-Host "ПРОБА ОСТАНОВЛЕНА: $($_.Exception.Message) (строка $($_.InvocationInfo.ScriptLineNumber))" -ForegroundColor Red }
finally {
    foreach ($process in $started) {
        if (-not $process.HasExited) { Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue; [void]$process.WaitForExit(5000) }
    }
    $env:PRRO_WEBCHECK_TEE_SPOOL = $savedSpool
    $env:PRRO_WEBCHECK_TEE_COMPANIONS = $savedCompanions
}

Step 'Итог'
$after = (Get-MachineCondition (Read-WebCheckFacts)).line
Write-Host "  1С на этом компьютере, как и было: $after"
if ($after -ne $before) { Write-Host "  ВНИМАНИЕ: до пробы было иначе: $before" -ForegroundColor Yellow; $passed = $false }
Show-Register 'в конце'
Write-Host "  Документы пробы остаются документами кассы $Register. Смену проба не закрывает: Z-отчёт - обычным путём."
if ($passed) {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $work) { Write-Host "  Папку пробы удалить не вышло: $work" -ForegroundColor Yellow }
    Write-Host 'ПРОБА ПРОШЛА. Пробные службы остановлены, папка пробы удалена.' -ForegroundColor Green
    exit 0
}
Write-Host "ПРОБА НЕ ПРОШЛА. Папка оставлена (в ней чеки пробы, журнал, вывод программ): $work" -ForegroundColor Red
Write-Host "Если результат документа остался неизвестен, посмотрите документы кассы на шлюзе; повторять пробу до этого не нужно."
exit 1
