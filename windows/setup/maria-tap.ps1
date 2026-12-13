<#
.SYNOPSIS
  Прослойка записи (maria304-tap) между 1С и кассой Мария-304 - служба Windows.

.DESCRIPTION
  1С подключается к прослойке (tcp://127.0.0.1:9104), прослойка - к настоящей кассе по её
  сетевому адресу. Байты идут в обе стороны без изменений; копия каждого байта пишется в папку
  записи (пароли скрыты). Прослойка ничего не отправляет кассе от себя.

  Действия (каждое запускается своим .cmd из папки комплекта; права администратора скрипт
  попросит сам - открывается отдельное окно):

    On      копирует программу в %ProgramFiles%\PrroMaria304Tap, закрывает папку записи от
            всех, кроме администраторов и системы, ставит прослойку СЛУЖБОЙ Windows и
            запускает её. Спрашивает адрес кассы - тот, что сейчас стоит в строке подключения
            1С (tcp://АДРЕС:ПОРТ). Служба запускается вместе с Windows и перезапускается сама,
            если упадёт. Если служба уже стоит - обновляет программу: остановить, заменить,
            запустить (адрес кассы прежний).
    Off     останавливает и снимает службу, удаляет программу из %ProgramFiles%. СНАЧАЛА
            верните в 1С прежнюю строку подключения. Запись остаётся.
    Status  установлена ли служба и что говорит прослойка.

  Запись: %ProgramData%\PrroMaria304Tap\spool - открыть может только администратор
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
    # Off и обновление: даже если 1С сейчас подключена через прослойку.
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Step([string]$text) { Write-Host ''; Write-Host "== $text" -ForegroundColor Cyan }
function Fail([string]$text) { Write-Host ''; Write-Host "ОШИБКА: $text" -ForegroundColor Red; exit 1 }

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    return ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Всё здесь требует прав администратора (запись открыта только им). Без них - попросить и
# продолжить в отдельном окне. Путь к скрипту передаётся в двойных кавычках: в нём может быть
# апостроф (имя пользователя, папка "Мар'яна"), который сломал бы строку в одинарных.
if (-not (Test-Administrator)) {
    $arguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-NoExit', '-File', "`"$PSCommandPath`"", '-Action', $Action)
    if ($Device) { $arguments += @('-Device', $Device) }
    if ($PSBoundParameters.ContainsKey('Port')) { $arguments += @('-Port', "$Port") }
    if ($Force) { $arguments += '-Force' }
    try { Start-Process -FilePath powershell -Verb RunAs -ArgumentList $arguments }
    catch { Fail 'Нужны права администратора - без них прослойку не поставить, не снять и не посмотреть.' }
    exit 0
}

$Kit = $PSScriptRoot
$KitExe = Join-Path $Kit 'maria304-tap.exe'
# В 32-битном процессе %ProgramFiles% - это "Program Files (x86)"; нужна настоящая.
$ProgramFilesDir = if ($env:ProgramW6432) { $env:ProgramW6432 } else { $env:ProgramFiles }
$InstallDir = Join-Path $ProgramFilesDir 'PrroMaria304Tap'
$Exe = Join-Path $InstallDir 'maria304-tap.exe'
$Data = Join-Path $env:ProgramData 'PrroMaria304Tap'
$Spool = Join-Path $Data 'spool'
$ServiceName = 'PrroMaria304Tap'
$Listen = "127.0.0.1:$Port"
$AddressPattern = '^[A-Za-z0-9.\-]+:\d{1,5}$'

function Ask([string]$question, [string]$pattern, [string]$hint) {
    while ($true) {
        $answer = (Read-Host $question).Trim() -replace '^tcp://', ''
        if ($answer -match $pattern) { return $answer }
        Write-Host "  Не подходит: $hint" -ForegroundColor Yellow
    }
}

function Get-TapService { return Get-Service -Name $ServiceName -ErrorAction SilentlyContinue }

# Программа, которой спрашивать состояние: установленная, иначе из комплекта.
function Get-TapExe {
    if (Test-Path -LiteralPath $Exe) { return $Exe }
    if (Test-Path -LiteralPath $KitExe) { return $KitExe }
    return $null
}

# Состояние прослойки, если она жива (иначе $null). Файл читает сама программа: она открывает
# его так, что не мешает прослойке его заменять. (`status` пишет только в stdout: перенаправлять
# stderr не нужно - в PowerShell 5.1 при 'Stop' это превратило бы его в ошибку.)
function Get-Heartbeat {
    $tap = Get-TapExe
    if (-not $tap) { return $null }
    $text = & $tap status --json --spool $Spool
    if ($LASTEXITCODE -ne 0) { return $null }
    try { return ($text -join "`n") | ConvertFrom-Json } catch { return $null }
}

function Wait-Listening {
    $beat = $null
    for ($i = 0; $i -lt 30; $i++) {
        Start-Sleep -Milliseconds 500
        $beat = Get-Heartbeat
        if ($beat -and $beat.listening) { return $true }
    }
    & $Exe status --spool $Spool | Out-Host
    return $false
}

function Assert-NotConnected([string]$what) {
    $beat = Get-Heartbeat
    if ($beat -and $beat.connected -and -not $Force) {
        Fail ("Сейчас 1С подключена к кассе через прослойку - $what оборвёт её посреди работы. " +
            'Сначала верните в 1С прежнюю строку подключения (адрес кассы) и переподключите кассу ' +
            '(или закройте 1С), затем запустите это ещё раз.')
    }
}

# Папка данных прослойки: владелец - администраторы, доступ - только у системы и
# администраторов, без наследования от ProgramData (там читать, а то и создавать файлы может
# любой пользователь). SID, а не имена: на русской и украинской Windows группы зовутся иначе.
function Protect-DataFolder {
    New-Item -ItemType Directory -Force -Path $Data | Out-Null
    & icacls.exe $Data /setowner '*S-1-5-32-544' /C /Q | Out-Null
    $system = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-18')
    $admins = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-32-544')
    $acl = New-Object System.Security.AccessControl.DirectorySecurity
    $acl.SetOwner($admins)
    $acl.SetAccessRuleProtection($true, $false)
    foreach ($sid in @($system, $admins)) {
        $acl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($sid, 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow')))
    }
    Set-Acl -LiteralPath $Data -AclObject $acl
    # Что уже лежит внутри (прежняя запись, или созданное кем-то заранее): владелец -
    # администраторы, права - только унаследованные от папки.
    if (@(Get-ChildItem -LiteralPath $Data -Force).Count -gt 0) {
        & icacls.exe (Join-Path $Data '*') /setowner '*S-1-5-32-544' /T /C /Q | Out-Null
        & icacls.exe (Join-Path $Data '*') /reset /T /C /Q | Out-Null
    }
    New-Item -ItemType Directory -Force -Path $Spool | Out-Null
}

switch ($Action) {

    'On' {
        if (-not (Test-Path -LiteralPath $KitExe)) { Fail "Нет $KitExe - комплект неполный." }

        if (Get-TapService) {
            # Служба уже стоит: обновить программу - остановить, заменить, запустить.
            $registered = (Get-CimInstance -ClassName Win32_Service -Filter "Name='$ServiceName'").PathName
            if ($registered.IndexOf($Exe, [StringComparison]::OrdinalIgnoreCase) -lt 0) {
                Fail "Служба $ServiceName запускает не $Exe ($registered). Снимите её (maria-tap-off.cmd) и запустите это ещё раз."
            }
            Assert-NotConnected 'обновление'
            Step 'Обновление программы'
            Stop-Service -Name $ServiceName
            Copy-Item -LiteralPath $KitExe -Destination $Exe -Force
            Protect-DataFolder
            Start-Service -Name $ServiceName
            if (-not (Wait-Listening)) { Fail "Программа заменена, но прослойка не слушает $Listen (причина - выше, last error)." }
            Write-Host "Программа обновлена ($Exe); адрес кассы и прочие настройки прежние."
            Write-Host 'Сменить адрес кассы: maria-tap-off.cmd, затем maria-tap-on.cmd.'
            break
        }

        Write-Host 'Прослойка встанет между 1С и кассой Мария-304. Нужен адрес кассы - тот, что сейчас'
        Write-Host 'стоит в строке подключения 1С (например, tcp://192.168.1.50:9100 - адрес 192.168.1.50:9100).'
        Write-Host 'ЗАПИШИТЕ прежнюю строку подключения: откат - вернуть её в 1С.'
        if (-not $Device) { $Device = Ask 'Адрес кассы (АДРЕС:ПОРТ)' $AddressPattern 'например 192.168.1.50:9100' }
        $Device = $Device -replace '^tcp://', ''
        if ($Device -notmatch $AddressPattern) { Fail "Адрес кассы '$Device' - не АДРЕС:ПОРТ." }
        if ($Device -eq $Listen -or $Device -eq "localhost:$Port") { Fail "Адрес кассы совпадает с адресом самой прослойки ($Listen)." }

        Step "Программа - в $InstallDir"
        New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
        Copy-Item -LiteralPath $KitExe -Destination $Exe -Force

        Step 'Папка записи - только администраторам и системе'
        Protect-DataFolder
        Write-Host "  $Spool"

        Step 'Служба Windows'
        & $Exe service install --name $ServiceName --listen $Listen --device $Device --spool $Spool | Out-Host
        if ($LASTEXITCODE -ne 0) { Fail "Не удалось установить службу (код $LASTEXITCODE)." }

        Step 'Запуск'
        try { Start-Service -Name $ServiceName }
        catch { Fail "Служба установлена, но не запустилась: $($_.Exception.Message)" }
        if (-not (Wait-Listening)) { Fail "Служба запущена, но прослойка не слушает $Listen (причина - выше, last error)." }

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
        if (Get-TapService) {
            Assert-NotConnected 'снятие службы'
            Step 'Остановка и снятие службы'
            $tap = Get-TapExe
            if (-not $tap) { Fail "Нет ни $Exe, ни $KitExe - снять службу нечем." }
            & $tap service uninstall --name $ServiceName | Out-Host
            if ($LASTEXITCODE -ne 0) { Fail "Не удалось снять службу (код $LASTEXITCODE). Она оставлена как есть." }
        }
        else { Write-Host 'Служба прослойки и не была установлена.' }
        if (Test-Path -LiteralPath $InstallDir) {
            Step "Удаление программы из $InstallDir"
            try { Remove-Item -LiteralPath $InstallDir -Recurse -Force }
            catch { Fail "Служба снята, но папку $InstallDir удалить не удалось: $($_.Exception.Message)" }
        }
        Write-Host "Готово. Запись осталась: $Spool (открыть может только администратор)."
        Write-Host "Если в 1С всё ещё стоит tcp://$Listen - верните прежнюю строку подключения: по этому адресу больше никто не отвечает."
    }

    'Status' {
        $service = Get-TapService
        if ($service) {
            $state = if ($service.Status -eq 'Running') { 'работает' } else { "НЕ работает ($($service.Status))" }
            Write-Host "Служба ${ServiceName} - $state"
        }
        else { Write-Host 'Служба прослойки не установлена (установить - maria-tap-on.cmd).' }
        $tap = Get-TapExe
        if ($tap) { & $tap status --spool $Spool | Out-Host }
        else { Write-Host "Нет ни $Exe, ни $KitExe." }
        Write-Host "Запись: $Spool"
    }
}
