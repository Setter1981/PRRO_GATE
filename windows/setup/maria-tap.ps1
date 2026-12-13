<#
.SYNOPSIS
  Прослойка записи (maria304-tap) между 1С и кассой Мария-304 - служба Windows.

.DESCRIPTION
  1С подключается к прослойке (tcp://127.0.0.1:9104), прослойка - к настоящей кассе по её
  сетевому адресу. Байты идут в обе стороны без изменений; копия каждого байта пишется в папку
  записи (пароль кассира скрыт). Прослойка ничего не отправляет кассе от себя.

  Действия (каждое запускается своим .cmd из папки комплекта):

    On      ставит прослойку СЛУЖБОЙ Windows и запускает её. Спрашивает адрес кассы - тот,
            что сейчас стоит в строке подключения 1С (tcp://АДРЕС:ПОРТ). Служба запускается
            вместе с Windows и перезапускается сама, если упадёт. Нужны права администратора
            (maria-tap-on.cmd просит их сам).
    Off     останавливает и снимает службу. СНАЧАЛА верните в 1С прежнюю строку подключения.
            Запись остаётся.
    Status  установлена ли служба и что говорит прослойка.

  Запись: %ProgramData%\PrroMaria304Tap\spool
    frames-ГГГГММДД.jsonl          что прошло между 1С и кассой - НАСТОЯЩИЕ ЧЕКИ, остаются
                                   на этом компьютере
    maria304-tap.heartbeat.json    состояние прослойки

  Откат: вернуть в 1С прежнюю строку подключения (адрес кассы). Только это - и прослойки на
  пути уже нет; затем maria-tap-off.cmd.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('On', 'Off', 'Status')]
    [string]$Action,

    # Адрес кассы АДРЕС:ПОРТ - без вопроса.
    [string]$Device = '',
    # Порт, на котором прослойка ждёт 1С (только на 127.0.0.1).
    [int]$Port = 9104,
    # Off: снять службу, даже если 1С сейчас подключена через неё.
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Kit = $PSScriptRoot
$Exe = Join-Path $Kit 'maria304-tap.exe'
$Data = Join-Path $env:ProgramData 'PrroMaria304Tap'
$Spool = Join-Path $Data 'spool'
$ServiceName = 'PrroMaria304Tap'
$Listen = "127.0.0.1:$Port"

function Step([string]$text) { Write-Host ''; Write-Host "== $text" -ForegroundColor Cyan }
function Fail([string]$text) { Write-Host ''; Write-Host "ОШИБКА: $text" -ForegroundColor Red; exit 1 }

function Ask([string]$question, [string]$pattern, [string]$hint) {
    while ($true) {
        $answer = (Read-Host $question).Trim() -replace '^tcp://', ''
        if ($answer -match $pattern) { return $answer }
        Write-Host "  Не подходит: $hint" -ForegroundColor Yellow
    }
}

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    return ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Get-TapService { return Get-Service -Name $ServiceName -ErrorAction SilentlyContinue }

# Состояние прослойки, если она жива (иначе $null). Файл читает сама программа: она открывает
# его так, что не мешает прослойке его заменять. (`status` пишет только в stdout: перенаправлять
# stderr не нужно - в PowerShell 5.1 при 'Stop' это превратило бы его в ошибку.)
function Get-Heartbeat {
    if (-not (Test-Path -LiteralPath $Exe)) { return $null }
    $text = & $Exe status --json --spool $Spool
    if ($LASTEXITCODE -ne 0) { return $null }
    try { return ($text -join "`n") | ConvertFrom-Json } catch { return $null }
}

$AddressPattern = '^[A-Za-z0-9.\-]+:\d{1,5}$'

switch ($Action) {

    'On' {
        if (-not (Test-Path -LiteralPath $Exe)) { Fail "Нет $Exe - комплект неполный." }
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите maria-tap-on.cmd (он попросит их сам).' }
        if (Get-TapService) { Fail "Служба $ServiceName уже установлена. Состояние - maria-tap-status.cmd." }

        Write-Host 'Прослойка встанет между 1С и кассой Мария-304. Нужен адрес кассы - тот, что сейчас'
        Write-Host 'стоит в строке подключения 1С (например, tcp://192.168.1.50:9100 - адрес 192.168.1.50:9100).'
        Write-Host 'ЗАПИШИТЕ прежнюю строку подключения: откат - вернуть её в 1С.'
        if (-not $Device) { $Device = Ask 'Адрес кассы (АДРЕС:ПОРТ)' $AddressPattern 'например 192.168.1.50:9100' }
        $Device = $Device -replace '^tcp://', ''
        if ($Device -notmatch $AddressPattern) { Fail "Адрес кассы '$Device' - не АДРЕС:ПОРТ." }
        if ($Device -eq $Listen -or $Device -eq "localhost:$Port") { Fail "Адрес кассы совпадает с адресом самой прослойки ($Listen)." }

        Step 'Служба Windows'
        New-Item -ItemType Directory -Force -Path $Spool | Out-Null
        & $Exe service install --name $ServiceName --listen $Listen --device $Device --spool $Spool | Out-Host
        if ($LASTEXITCODE -ne 0) { Fail "Не удалось установить службу (код $LASTEXITCODE)." }

        Step 'Запуск'
        try { Start-Service -Name $ServiceName }
        catch { Fail "Служба установлена, но не запустилась: $($_.Exception.Message)" }
        $beat = $null
        for ($i = 0; $i -lt 30; $i++) {
            Start-Sleep -Milliseconds 500
            $beat = Get-Heartbeat
            if ($beat -and $beat.listening) { break }
        }
        if (-not ($beat -and $beat.listening)) {
            & $Exe status --spool $Spool | Out-Host
            Fail "Служба запущена, но прослойка не слушает $Listen (причина - выше, last error)."
        }

        Step 'Готово'
        Write-Host "Прослойка работает службой Windows ($ServiceName): запускается вместе с Windows,"
        Write-Host 'перезапускается сама, если упадёт.'
        Write-Host ''
        Write-Host 'Теперь в 1С (настройки фискального регистратора) замените строку подключения:'
        Write-Host "    было:   tcp://$Device"
        Write-Host "    стало:  tcp://$Listen"
        Write-Host 'и переподключите кассу в 1С. Проверка - maria-tap-status.cmd (пока 1С на связи:'
        Write-Host '"1C connected", счётчики байтов растут, "0 dropped").'
        Write-Host ''
        Write-Host "ОТКАТ: вернуть в 1С строку tcp://$Device и переподключить кассу; затем maria-tap-off.cmd."
        Write-Host "Запись: $Spool - это настоящие чеки, они остаются на этом компьютере."
    }

    'Off' {
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите maria-tap-off.cmd (он попросит их сам).' }
        if (-not (Get-TapService)) { Write-Host 'Служба прослойки и не была установлена.'; break }
        $beat = Get-Heartbeat
        if ($beat -and $beat.connected -and -not $Force) {
            Fail ('Сейчас 1С подключена к кассе через прослойку. Сначала верните в 1С прежнюю строку ' +
                'подключения (адрес кассы) и переподключите кассу (или закройте 1С), затем запустите это ещё раз.')
        }
        Step 'Остановка и снятие службы'
        & $Exe service uninstall --name $ServiceName | Out-Host
        if ($LASTEXITCODE -ne 0) { Fail "Не удалось снять службу (код $LASTEXITCODE). Она оставлена как есть." }
        Write-Host "Служба снята. Запись осталась: $Spool"
        Write-Host "Если в 1С всё ещё стоит tcp://$Listen - верните прежнюю строку подключения: по этому адресу больше никто не отвечает."
    }

    'Status' {
        $service = Get-TapService
        if ($service) {
            $state = if ($service.Status -eq 'Running') { 'работает' } else { "НЕ работает ($($service.Status))" }
            Write-Host "Служба ${ServiceName} - $state"
        }
        else { Write-Host 'Служба прослойки не установлена (установить - maria-tap-on.cmd).' }
        if (Test-Path -LiteralPath $Exe) { & $Exe status --spool $Spool | Out-Host }
        else { Write-Host "Нет $Exe - комплект неполный." }
        Write-Host "Запись: $Spool"
    }
}
