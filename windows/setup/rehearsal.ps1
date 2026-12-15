<#
.SYNOPSIS
  Репетиция на этом компьютере: шлюз (prro.exe) и зеркало, которое отправляет ему записанные
  вызовы 1С. Только ТЕСТОВАЯ касса и демо-сервер ДПС.

.DESCRIPTION
  Действия (каждое запускается своим .cmd из папки комплекта):

    GatewaySetup   один раз: спрашивает номера, создаёт настройки и базу шлюза, заводит
                   тестовую кассу и кассира (пароль ключа спрашивает сам шлюз).
    GatewayAddRegister  добавляет шлюзу ещё одну ТЕСТОВУЮ кассу (свой порт, свой кассир) и
                   записывает её в соответствия. Шлюз при этом должен быть остановлен.
    GatewayStart   запускает шлюз в этом окне; остановить — Ctrl+C.
    GatewayServiceOn   ставит шлюз СЛУЖБОЙ Windows: он работает без входа пользователя и без
                   окна, запускается вместе с Windows, останавливается корректно. Нужны права
                   администратора (gateway-service-on.cmd просит их сам).
    GatewayServiceOff  снимает службу; базы, настройки и журналы остаются.
    MirrorStart    запускает зеркало в этом окне: читает запись прослойки и отправляет
                   вызовы шлюзу, ведёт журнал сравнения; остановить — Ctrl+C.
                   Какая касса, кассир и форма оплаты чему соответствуют — задаётся в окне
                   mapping.cmd (несколько касс, кассиров, формы оплаты сверх четырёх).
    AutostartOn    шлюз и зеркало будут запускаться при входе в Windows.
    AutostartOff   отменяет автозапуск.
    Journal        счётчики журнала сравнения (только числа).
    Reconcile      сверка смен: Z-отчёт WebCheck (из записи) рядом с Z шлюза, строка за
                   строкой, итог EQUAL / DIFFERS (только числа). -ReconcileArgs: «--date ГГГГ-ММ-ДД»
                   или «--last» и пары «касса 1С=касса шлюза»; без пар — все кассы соответствий.
    Status         что настроено и что сейчас работает.

  Данные лежат в %ProgramData%\PrroWebCheckRig (переменная PRRO_RIG_DATA задаёт другую папку):
    gateway\prro.toml, gateway\var\   настройки и базы шлюза
    mirror\state.json, journal.jsonl  где остановилось зеркало и журнал сравнения
    rehearsal.settings.json           номера касс и кассиров

  Ничего не меняет в 1С, WebCheck и реестре Windows.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('GatewaySetup', 'GatewayAddRegister', 'GatewayStart', 'GatewayServiceOn', 'GatewayServiceOff', 'MirrorStart', 'AutostartOn', 'AutostartOff', 'Journal', 'Reconcile', 'Status')]
    [string]$Action,

    # GatewaySetup без вопросов (для проверки комплекта): все номера параметрами.
    [string]$GatewayFn = '',
    [string]$TaxNumber = '',
    [string]$WebCheckFn = '',
    [string]$WebCheckCashier = '',
    [string]$OperatorInn = '',
    [string]$OperatorName = '',
    [string]$KeyPath = '',
    [int]$Port = 18080,
    # Не заводить кассира (ключ) — только касса и база.
    [switch]$SkipOperator,

    # Reconcile: what reconcile.cmd was given, as one string (cmd.exe splits %1 at «=», and
    # PowerShell would take «--last» for a parameter of its own). Not named «Arguments»:
    # PowerShell names ignore case, and the actions' own $arguments arrays would become this
    # typed string.
    [string]$ReconcileArgs = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Kit = $PSScriptRoot
$Data = if ($env:PRRO_RIG_DATA) { $env:PRRO_RIG_DATA } else { Join-Path $env:ProgramData 'PrroWebCheckRig' }
$GatewayDir = Join-Path $Data 'gateway'
$MirrorDir = Join-Path $Data 'mirror'
$SettingsFile = Join-Path $Data 'rehearsal.settings.json'
$ConfigFile = Join-Path $GatewayDir 'prro.toml'
$JournalFile = Join-Path $MirrorDir 'journal.jsonl'
$Spool = if ($env:PRRO_WEBCHECK_TEE_SPOOL) { $env:PRRO_WEBCHECK_TEE_SPOOL } else { Join-Path $env:ProgramData 'PrroWebCheckTee\spool' }
# PRRO_RIG_GATEWAY_EXE подменяет программу шлюза — только для проверки самого комплекта.
$GatewayExe = if ($env:PRRO_RIG_GATEWAY_EXE) { $env:PRRO_RIG_GATEWAY_EXE } else { Join-Path $Kit 'prro.exe' }
$MirrorExe = Join-Path $Kit 'prro-webcheck-mirror.exe'
$StartupEntry = Join-Path ([Environment]::GetFolderPath('Startup')) 'PrroRehearsal.cmd'
# Имя службы Windows для шлюза репетиции. PRRO_RIG_SERVICE_NAME — только для проверки комплекта.
$ServiceName = if ($env:PRRO_RIG_SERVICE_NAME) { $env:PRRO_RIG_SERVICE_NAME } else { 'PrroRehearsalGateway' }

. (Join-Path $Kit 'rig-mapping.ps1')
$Utf8 = New-Object System.Text.UTF8Encoding($false)

# Демо-сервер ДПС. Комплект репетиции работает только с ним и только с тестовой кассой.
# PRRO_RIG_DPS_ENDPOINT — только для проверки самого комплекта (закрытый локальный порт
# вместо сервера ДПС); шлюз примет для тестовой кассы лишь демо-сервер или локальный адрес.
$DemoDps = if ($env:PRRO_RIG_DPS_ENDPOINT) { $env:PRRO_RIG_DPS_ENDPOINT } else { 'https://cabinet.tax.gov.ua:9443' }

function Step([string]$text) { Write-Host ''; Write-Host "== $text" -ForegroundColor Cyan }
function Fail([string]$text) { Write-Host ''; Write-Host "ОШИБКА: $text" -ForegroundColor Red; exit 1 }

function Ask([string]$question, [string]$pattern, [string]$hint) {
    while ($true) {
        $answer = (Read-Host $question).Trim()
        if ($answer -match $pattern) { return $answer }
        Write-Host "  Не подходит: $hint" -ForegroundColor Yellow
    }
}

function Read-Settings {
    if (-not (Test-Path -LiteralPath $SettingsFile)) {
        Fail "Репетиция ещё не настроена: запустите gateway-setup.cmd."
    }
    return [System.IO.File]::ReadAllText($SettingsFile, $Utf8) | ConvertFrom-Json
}

# Запуск программы комплекта в папке шлюза; возвращает код выхода.
function Invoke-Gateway([string[]]$arguments) {
    Push-Location -LiteralPath $GatewayDir
    try {
        & $GatewayExe @arguments | Out-Host
        return $LASTEXITCODE
    }
    finally { Pop-Location }
}

# Служба Windows шлюза репетиции, если она установлена.
function Get-GatewayService { return Get-Service -Name $ServiceName -ErrorAction SilentlyContinue }

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    return ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Файл автозапуска при входе в Windows. Шлюз, установленный службой, запускается сам —
# тогда при входе стартует только зеркало.
function Write-StartupEntry {
    $lines = @('@echo off', 'rem Rehearsal autostart. Remove with autostart-off.cmd.')
    if (-not (Get-GatewayService)) {
        $lines += "start `"PRRO gateway`" /min `"$(Join-Path $Kit 'gateway-start.cmd')`""
        $lines += 'timeout /t 15 /nobreak >nul'
    }
    $lines += "start `"PRRO mirror`" /min `"$(Join-Path $Kit 'mirror-start.cmd')`""
    [System.IO.File]::WriteAllText($StartupEntry, ($lines -join "`r`n") + "`r`n", [System.Text.Encoding]::Default)
}

# Причина «касса требует внимания» по-русски (коды — из ответа шлюза на запрос состояния).
function Get-AttentionText([string]$code) {
    switch ($code) {
        'NODE_STOP_MODE' { return 'касса остановлена: есть документ, о судьбе которого шлюз не знает (нужен оператор)' }
        'NODE_BLOCKED' { return 'касса заблокирована налоговой' }
        'NODE_CRYPTO_DEGRADED' { return 'неисправность подписи (ключ, сертификат)' }
        'SHIFT_REQUIRES_MANUAL_RECONCILIATION' { return 'смена ждёт ручной сверки' }
        'SHIFT_ERROR' { return 'смена в состоянии ошибки' }
        'DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION' { return 'есть документы на ручной сверке' }
        'NO_SIGNING_KEY' { return 'ключ кассира не загружен' }
        'KEY_EXPIRING' { return 'срок действия ключа заканчивается (меньше 15 дней)' }
        'NO_OFFLINE_CODES' { return 'не осталось офлайн-кодов: в офлайне касса работать не сможет' }
        'OFFLINE_MONTH_LIMIT_REACHED' { return 'исчерпан месячный лимит работы офлайн (168 часов)' }
        'AUTO_REPLENISH_STOPPED' { return 'автозапрос офлайн-кодов приостановлен: на последний запрос не пришёл ответ; возобновится сам после следующего принятого ДПС документа' }
        default { return $code }
    }
}

# Отвечает ли шлюз; возвращает разобранный ответ или $null.
function Get-GatewayStatus($settings) {
    $url = "http://127.0.0.1:$($settings.port)/v1/status/$($settings.fn_gateway)"
    try { return Invoke-RestMethod -Uri $url -TimeoutSec 3 }
    catch { return $null }
}

switch ($Action) {

    'GatewaySetup' {
        if (-not (Test-Path -LiteralPath $GatewayExe)) { Fail "Нет $GatewayExe — комплект неполный." }
        if (Test-Path -LiteralPath $ConfigFile) {
            Fail "Шлюз уже настроен ($ConfigFile). Повторная настройка поверх не делается: в базе шлюза — выпущенные документы кассы."
        }

        Write-Host 'Касса шлюза должна быть ТЕСТОВОЙ (демо-сервер ДПС) — не боевой.'
        Write-Host 'Если этой кассой уже работал другой экземпляр шлюза (например, в WSL), НЕ заводите'
        Write-Host 'её здесь: два шлюза на одной кассе ломают цепочку документов. Возьмите другую'
        Write-Host 'тестовую кассу или перенесите базу того экземпляра.'

        if (-not $GatewayFn) { $GatewayFn = Ask 'Номер ТЕСТОВОЙ кассы для шлюза (10 цифр)' '^\d{10}$' 'ровно 10 цифр' }
        if (-not $TaxNumber) { $TaxNumber = Ask 'Налоговый номер владельца кассы (8-12 цифр)' '^\d{8,12}$' 'от 8 до 12 цифр' }
        if (-not $WebCheckFn) { $WebCheckFn = Ask 'Номер кассы в WebCheck, вызовы которой повторять (10 цифр)' '^\d{10}$' 'ровно 10 цифр' }
        if ($GatewayFn -notmatch '^\d{10}$' -or $WebCheckFn -notmatch '^\d{10}$' -or $TaxNumber -notmatch '^\d{8,12}$') {
            Fail 'Номера касс — по 10 цифр, налоговый номер — от 8 до 12 цифр.'
        }
        if (-not $SkipOperator) {
            if (-not $OperatorInn) { $OperatorInn = Ask 'РНОКПП кассира, чей ключ будет подписывать (10 цифр)' '^\d{10}$' 'ровно 10 цифр' }
            if (-not $OperatorName) { $OperatorName = Ask 'Имя кассира (для журнала)' '\S' 'не пусто' }
            if (-not $KeyPath) { $KeyPath = Ask 'Путь к файлу ключа кассира' '\S' 'не пусто' }
            if (-not (Test-Path -LiteralPath $KeyPath)) { Fail "Файл ключа не найден: $KeyPath" }
            if (-not $WebCheckCashier) {
                $WebCheckCashier = Ask 'Номер кассира в вызовах 1С (OperatorID; Enter - такой же, как РНОКПП)' '^\d*$' 'только цифры'
            }
        }
        if (-not $WebCheckCashier) { $WebCheckCashier = $OperatorInn }

        Step 'Папки и настройки'
        New-Item -ItemType Directory -Force -Path (Join-Path $GatewayDir 'var'), $MirrorDir | Out-Null
        $toml = @"
# Шлюз репетиции. ТЕСТОВАЯ касса, демо-сервер ДПС. Создано gateway-setup.cmd.
app_name = "prro"
version = "0.1.0"

[database]
db_path = "var/prro.sqlite3"
secure_db_path = "var/prro_secure.sqlite3"

[admin_ui]
enabled = false
listen = "127.0.0.1:8443"

[[listeners]]
type = "rest_http"
port = $Port
driver_id = "pos-1"
fn = "$GatewayFn"
listen_addr = "127.0.0.1"

[supervisor]
enabled = true

[supervisor.dps]
endpoint = "$DemoDps"
request_timeout_seconds = 30

[offline]
# При обрыве связи с ДПС касса сама уходит в офлайн (если смена открыта и есть офлайн-коды)
# и сама возвращается, когда связь появится.
auto_enter_on_unreachable = true
"@
        [System.IO.File]::WriteAllText($ConfigFile, ($toml -replace "`r`n", "`n"), $Utf8)
        $settings = [ordered]@{
            fn_webcheck      = $WebCheckFn
            fn_gateway       = $GatewayFn
            cashier_webcheck = $WebCheckCashier
            cashier_gateway  = $OperatorInn
            port             = $Port
        }
        [System.IO.File]::WriteAllText($SettingsFile, ($settings | ConvertTo-Json), $Utf8)
        Write-Host "  $ConfigFile"
        Write-Host "  $SettingsFile"

        Step 'База шлюза'
        if ((Invoke-Gateway @('migrate', '--config', 'prro.toml')) -ne 0) { Fail 'Не удалось создать базу шлюза.' }

        Step 'Касса (тестовая)'
        $code = Invoke-Gateway @('admin', 'add-fn', '--config', 'prro.toml', '--fn', $GatewayFn, '--tax-number', $TaxNumber, '--fiscal-mode', 'test')
        if ($code -ne 0) { Fail "Не удалось завести кассу (код $code)." }

        if ($SkipOperator) {
            Write-Host ''
            Write-Host 'Кассир не заведён (-SkipOperator): шлюз запустится, но подписывать ему нечем.'
        }
        else {
            Step 'Кассир и ключ'
            Write-Host 'Сейчас шлюз спросит пароль ключа. Пароль вводится здесь, в этом окне, и никуда не записывается.'
            $code = Invoke-Gateway @('admin', 'add-operator', '--config', 'prro.toml', '--fn', $GatewayFn, '--inn', $OperatorInn, '--name', $OperatorName, '--key-path', $KeyPath)
            if ($code -ne 0) { Fail "Не удалось завести кассира (код $code). Касса и база созданы; повторите: prro.exe admin add-operator ..." }
        }

        Step 'Готово'
        Write-Host 'Дальше: gateway-start.cmd (шлюз), затем mirror-start.cmd (зеркало).'
        Write-Host 'Чтобы они запускались сами после перезагрузки: autostart-on.cmd.'
    }

    'GatewayAddRegister' {
        if (-not (Test-Path -LiteralPath $GatewayExe)) { Fail "Нет $GatewayExe — комплект неполный." }
        if (-not (Test-Path -LiteralPath $ConfigFile)) { Fail 'Шлюз ещё не настроен: сначала gateway-setup.cmd.' }
        $settings = Read-Settings
        $mapping = Get-RigMapping $settings
        # Кассу добавляют при остановленном шлюзе: команды заведения берут базу целиком.
        foreach ($r in @($mapping.registers)) {
            $probe = [pscustomobject]@{ port = $r.port; fn_gateway = $r.gateway }
            if (Get-GatewayStatus $probe) {
                if (Get-GatewayService) {
                    Fail "Шлюз работает службой Windows ($ServiceName). Остановите службу (от администратора: net stop $ServiceName), запустите это ещё раз, затем net start $ServiceName."
                }
                Fail "Шлюз работает (порт $($r.port)). Остановите его - Ctrl+C в его окне - и запустите это ещё раз."
            }
        }

        Write-Host 'Новая касса шлюза должна быть ТЕСТОВОЙ (демо-сервер ДПС) и не работать ни в каком'
        Write-Host 'другом экземпляре шлюза.'
        if (-not $GatewayFn) { $GatewayFn = Ask 'Номер новой ТЕСТОВОЙ кассы шлюза (10 цифр)' '^\d{10}$' 'ровно 10 цифр' }
        if (-not $TaxNumber) { $TaxNumber = Ask 'Налоговый номер владельца кассы (8-12 цифр)' '^\d{8,12}$' 'от 8 до 12 цифр' }
        if (-not $WebCheckFn) { $WebCheckFn = Ask 'Номер кассы в WebCheck, вызовы которой повторять на ней (10 цифр)' '^\d{10}$' 'ровно 10 цифр' }
        if ($GatewayFn -notmatch '^\d{10}$' -or $WebCheckFn -notmatch '^\d{10}$' -or $TaxNumber -notmatch '^\d{8,12}$') {
            Fail 'Номера касс — по 10 цифр, налоговый номер — от 8 до 12 цифр.'
        }
        # Порт: если не задан явно — следующий за самым большим из занятых.
        if (-not $PSBoundParameters.ContainsKey('Port')) {
            $Port = (@($mapping.registers | ForEach-Object { [int]$_.port }) | Measure-Object -Maximum).Maximum + 1
        }
        $candidate = [pscustomobject]@{
            registers = @($mapping.registers) + [pscustomobject]@{ webcheck = $WebCheckFn; gateway = $GatewayFn; port = $Port }
            cashiers  = @($mapping.cashiers)
            pay_forms = @($mapping.pay_forms)
        }
        $problems = @(Test-RigMapping $candidate)
        if ($problems.Count -gt 0) { Fail ("Так добавить нельзя:`n  " + ($problems -join "`n  ")) }

        if (-not $SkipOperator) {
            if (-not $OperatorInn) { $OperatorInn = Ask 'РНОКПП кассира этой кассы, чей ключ будет подписывать (10 цифр)' '^\d{10}$' 'ровно 10 цифр' }
            if (-not $OperatorName) { $OperatorName = Ask 'Имя кассира (для журнала)' '\S' 'не пусто' }
            if (-not $KeyPath) { $KeyPath = Ask 'Путь к файлу ключа кассира' '\S' 'не пусто' }
            if (-not (Test-Path -LiteralPath $KeyPath)) { Fail "Файл ключа не найден: $KeyPath" }
            if (-not $WebCheckCashier) {
                $WebCheckCashier = Ask 'Номер кассира в вызовах 1С (OperatorID; Enter - такой же, как РНОКПП)' '^\d*$' 'только цифры'
            }
            if (-not $WebCheckCashier) { $WebCheckCashier = $OperatorInn }
        }

        Step 'Настройки шлюза'
        $toml = [System.IO.File]::ReadAllText($ConfigFile, $Utf8)
        $marker = "`n[supervisor]`n"
        if (-not $toml.Contains($marker)) { Fail "В $ConfigFile нет раздела [supervisor] - файл изменён вручную; добавьте кассу в него сами." }
        if ($toml.Contains("fn = `"$GatewayFn`"")) { Fail "Касса $GatewayFn уже есть в $ConfigFile." }
        $number = @($mapping.registers).Count + 1
        $listener = "`n[[listeners]]`ntype = `"rest_http`"`nport = $Port`ndriver_id = `"pos-$number`"`nfn = `"$GatewayFn`"`nlisten_addr = `"127.0.0.1`"`n"
        $backup = "$ConfigFile.before-$GatewayFn"
        [System.IO.File]::WriteAllText($backup, $toml, $Utf8)
        [System.IO.File]::WriteAllText($ConfigFile, $toml.Replace($marker, "$listener$marker"), $Utf8)
        Write-Host "  $ConfigFile (прежний: $backup)"

        Step 'Касса (тестовая)'
        $code = Invoke-Gateway @('admin', 'add-fn', '--config', 'prro.toml', '--fn', $GatewayFn, '--tax-number', $TaxNumber, '--fiscal-mode', 'test')
        if ($code -ne 0) {
            # Касса не заведена: настройки возвращаются, чтобы шлюз не ждал её на порту.
            [System.IO.File]::WriteAllText($ConfigFile, $toml, $Utf8)
            Fail "Не удалось завести кассу (код $code). Настройки шлюза возвращены как были."
        }

        if ($SkipOperator) {
            Write-Host ''
            Write-Host 'Кассир не заведён (-SkipOperator): на этой кассе подписывать нечем.'
        }
        else {
            Step 'Кассир и ключ'
            Write-Host 'Сейчас шлюз спросит пароль ключа. Пароль вводится здесь, в этом окне, и никуда не записывается.'
            $code = Invoke-Gateway @('admin', 'add-operator', '--config', 'prro.toml', '--fn', $GatewayFn, '--inn', $OperatorInn, '--name', $OperatorName, '--key-path', $KeyPath)
            if ($code -ne 0) { Fail "Не удалось завести кассира (код $code). Касса создана; повторите: prro.exe admin add-operator --config prro.toml --fn $GatewayFn --inn ... --name ... --key-path ..." }
        }

        Step 'Соответствия'
        $cashiers = @($mapping.cashiers)
        if ($WebCheckCashier -and $OperatorInn -and -not (@($cashiers | Where-Object { $_.webcheck -eq $WebCheckCashier }).Count)) {
            $cashiers += [pscustomobject]@{ webcheck = $WebCheckCashier; gateway = $OperatorInn }
        }
        $candidate.cashiers = @($cashiers)
        Save-RigMapping $SettingsFile $candidate
        Write-Host "  касса WebCheck $WebCheckFn -> касса шлюза $GatewayFn, порт $Port"

        Step 'Готово'
        Write-Host 'Дальше: gateway-start.cmd (шлюз), затем mirror-start.cmd (зеркало).'
        Write-Host 'Изменить соответствия касс, кассиров и форм оплаты: mapping.cmd.'
    }

    'GatewayStart' {
        $settings = Read-Settings
        if (Get-GatewayService) {
            Fail "Шлюз установлен службой Windows ($ServiceName) и запускается сам. Состояние - rehearsal-status.cmd; снять службу - gateway-service-off.cmd."
        }
        if (Get-GatewayStatus $settings) { Fail "Шлюз уже работает на порту $($settings.port)." }
        $log = Join-Path $GatewayDir 'serve.log'
        Write-Host "Шлюз работает (касса $($settings.fn_gateway), порт $($settings.port)). Журнал: $log"
        Write-Host 'Остановить - Ctrl+C. Не закрывайте окно крестиком: это жёсткая остановка.'
        Push-Location -LiteralPath $GatewayDir
        try {
            # Через cmd: перенаправление вывода байт в байт, Ctrl+C доходит до шлюза.
            & $env:ComSpec /c "`"$GatewayExe`" serve --config prro.toml >> serve.log 2>&1"
            Write-Host "Шлюз остановлен (код $LASTEXITCODE). Последние строки журнала:"
            Get-Content -LiteralPath $log -Tail 5 -ErrorAction SilentlyContinue
        }
        finally { Pop-Location }
    }

    'GatewayServiceOn' {
        $settings = Read-Settings
        if (-not (Test-Path -LiteralPath $GatewayExe)) { Fail "Нет $GatewayExe — комплект неполный." }
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите gateway-service-on.cmd (он попросит их сам).' }
        if (Get-GatewayService) { Fail "Служба $ServiceName уже установлена. Состояние - rehearsal-status.cmd." }
        if (Get-GatewayStatus $settings) { Fail 'Шлюз сейчас работает в окне. Остановите его (Ctrl+C в окне шлюза) и запустите это ещё раз.' }
        $logs = Join-Path $GatewayDir 'logs'

        Step 'Служба Windows'
        $code = Invoke-Gateway @('service', 'install', '--config', $ConfigFile, '--name', $ServiceName)
        if ($code -ne 0) { Fail "Не удалось установить службу (код $code)." }

        Step 'Запуск'
        try { Start-Service -Name $ServiceName }
        catch { Fail "Служба установлена, но не запустилась: $($_.Exception.Message) Журнал шлюза: $logs" }
        $status = $null
        for ($i = 0; $i -lt 120 -and -not $status; $i++) {
            Start-Sleep -Milliseconds 500
            $status = Get-GatewayStatus $settings
        }
        if (-not $status) { Fail "Служба запущена, но шлюз не отвечает на порту $($settings.port). Журнал шлюза: $logs" }
        if (Test-Path -LiteralPath $StartupEntry) { Write-StartupEntry }

        Step 'Готово'
        Write-Host "Шлюз работает службой Windows ($ServiceName): без окна, запускается вместе с Windows,"
        Write-Host 'останавливается корректно - и по команде, и при выключении компьютера.'
        Write-Host "Журнал шлюза (по файлу на день): $logs"
        Write-Host 'gateway-start.cmd больше не нужен. Зеркало по-прежнему - mirror-start.cmd.'
        Write-Host 'Снять службу: gateway-service-off.cmd.'
    }

    'GatewayServiceOff' {
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите gateway-service-off.cmd (он попросит их сам).' }
        if (-not (Get-GatewayService)) { Write-Host 'Служба шлюза и не была установлена.'; break }
        Step 'Остановка и снятие службы'
        $code = Invoke-Gateway @('service', 'uninstall', '--name', $ServiceName)
        if ($code -ne 0) { Fail "Не удалось снять службу (код $code). Она оставлена как есть; ничего не удалено." }
        if (Test-Path -LiteralPath $StartupEntry) { Write-StartupEntry }
        Write-Host 'Служба снята. Базы, настройки и журналы на месте.'
        Write-Host 'Запускать шлюз теперь снова gateway-start.cmd.'
    }

    'MirrorStart' {
        $settings = Read-Settings
        if (-not (Test-Path -LiteralPath $Spool)) { Fail "Нет папки записи прослойки: $Spool. Прослойка установлена (setup.cmd)?" }
        New-Item -ItemType Directory -Force -Path $MirrorDir | Out-Null
        $mapping = Get-RigMapping $settings
        $problems = @(Test-RigMapping $mapping)
        if ($problems.Count -gt 0) {
            Fail ("Соответствия касс заданы с ошибками — исправьте в окне mapping.cmd:`n  " + ($problems -join "`n  "))
        }
        $arguments = @('run', '--follow', '--include-refused')
        $arguments += Get-MirrorMapArguments $mapping
        $arguments += @('--state', (Join-Path $MirrorDir 'state.json'), '--journal', $JournalFile, $Spool)
        foreach ($r in @($mapping.registers)) {
            Write-Host "Зеркало: касса WebCheck $($r.webcheck) -> касса шлюза $($r.gateway) (порт $($r.port))."
        }
        Write-Host "Кассиров в соответствиях: $(@($mapping.cashiers).Count), форм оплаты: $(@($mapping.pay_forms).Count). Изменить: mapping.cmd."
        Write-Host "Журнал сравнения: $JournalFile"
        Write-Host 'Остановить - Ctrl+C. После остановки продолжит с того же места.'
        & $MirrorExe @arguments
        Write-Host "Зеркало остановлено (код $LASTEXITCODE)."
    }

    'AutostartOn' {
        Read-Settings | Out-Null
        Write-StartupEntry
        Write-Host "Автозапуск включён: $StartupEntry"
        if (Get-GatewayService) {
            Write-Host 'Зеркало будет запускаться при входе этого пользователя в Windows (шлюз работает службой и запускается сам).'
        }
        else {
            Write-Host 'Шлюз и зеркало будут запускаться при входе этого пользователя в Windows.'
        }
    }

    'AutostartOff' {
        if (Test-Path -LiteralPath $StartupEntry) {
            Remove-Item -LiteralPath $StartupEntry
            Write-Host 'Автозапуск отключён.'
        }
        else { Write-Host 'Автозапуск и не был включён.' }
    }

    'Journal' {
        if (-not (Test-Path -LiteralPath $JournalFile)) { Write-Host "Журнала ещё нет: $JournalFile"; break }
        $counts = @{}
        $unreadable = 0
        foreach ($line in [System.IO.File]::ReadLines($JournalFile, $Utf8)) {
            if (-not $line.Trim()) { continue }
            try { $result = ($line | ConvertFrom-Json).result } catch { $unreadable++; continue }
            if (-not $result) { $result = '(без результата)' }
            $counts[$result] = 1 + [int]$counts[$result]
        }
        Write-Host 'Журнал сравнения (только счётчики):'
        foreach ($name in ($counts.Keys | Sort-Object)) { Write-Host ('  {0,-14} {1}' -f $name, $counts[$name]) }
        if ($unreadable) { Write-Host "  нечитаемых строк: $unreadable" }
        Write-Host ''
        Write-Host '  match         - WebCheck и шлюз ответили одинаково (оба приняли или оба отказали)'
        Write-Host '  diverged      - ответили по-разному: это и есть то, что надо разбирать'
        Write-Host '  rehearsal     - WebCheck отказал, шлюзу вызов отправлен всё равно (режим репетиции)'
        Write-Host '  not_mirrored  - вызов не переводится в команду шлюза (причина - в журнале)'
    }

    'Reconcile' {
        $settings = Read-Settings
        if (-not (Test-Path -LiteralPath $Spool)) { Fail "Нет папки записи прослойки: $Spool. Прослойка установлена (setup.cmd)?" }
        $registers = @((Get-RigMapping $settings).registers)
        $given = @($ReconcileArgs -split '\s+' | Where-Object { $_ })
        $pairs = @($given | Where-Object { $_ -like '*=*' })
        $options = @($given | Where-Object { $_ -notlike '*=*' })
        if ($pairs.Count -eq 0) { $pairs = @($registers | ForEach-Object { "$($_.webcheck)=$($_.gateway)" }) }
        # Every register of the gateway answers on its own port (the mirror's --gateway-map).
        $gateway = @('--gateway', "http://127.0.0.1:$($registers[0].port)")
        foreach ($r in $registers) {
            if ($r.port -ne $registers[0].port) { $gateway += @('--gateway-map', "$($r.gateway)=http://127.0.0.1:$($r.port)") }
        }
        # The report is Ukrainian text in UTF-8.
        [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false)
        foreach ($pair in $pairs) {
            $arguments = @('reconcile') + $gateway + @('--journal', $JournalFile) + $options + @($pair, $Spool)
            & $MirrorExe @arguments
            Write-Host ''
        }
    }

    'Status' {
        Write-Host "Папка данных: $Data"
        if (-not (Test-Path -LiteralPath $SettingsFile)) { Write-Host 'Репетиция не настроена (gateway-setup.cmd).'; break }
        $settings = Read-Settings
        $service = Get-GatewayService
        if ($service) {
            Write-Host "Шлюз установлен службой Windows ($ServiceName): $(if ($service.Status -eq 'Running') { 'работает' } else { "НЕ работает ($($service.Status))" }). Журнал: $(Join-Path $GatewayDir 'logs')"
        }
        else { Write-Host 'Шлюз службой Windows не установлен (запуск - gateway-start.cmd; установить службой - gateway-service-on.cmd).' }
        foreach ($r in @((Get-RigMapping $settings).registers)) {
            Write-Host "Касса WebCheck $($r.webcheck) -> касса шлюза $($r.gateway) (тестовая), порт $($r.port)"
            $status = Get-GatewayStatus ([pscustomobject]@{ port = $r.port; fn_gateway = $r.gateway })
            if (-not $status) {
                Write-Host ("  Шлюз: не отвечает " + $(if ($service) { '(служба; смотрите журнал шлюза).' } else { '(gateway-start.cmd).' }))
                continue
            }
            Write-Host "  Шлюз: работает. Режим $($status.node_mode), смена $($status.shift_state), следующий номер документа $($status.next_local_number)."
            # Счётчики и причины «требует внимания» есть у шлюза начиная со сборки 2026-12-08.
            if ($status.PSObject.Properties.Name -contains 'attention') {
                Write-Host "  Офлайн-документов в очереди: $($status.offline_backlog); на ручной сверке: $($status.manual_reconciliation); свободных офлайн-кодов: $($status.offline_codes_free); офлайн в этом месяце: $([math]::Round($status.offline_month_seconds_used / 3600, 1)) ч из $([math]::Round($status.offline_month_seconds_limit / 3600)) ч."
                $reasons = @($status.attention)
                if ($reasons.Count -eq 0) { Write-Host '  Внимания не требует.' -ForegroundColor Green }
                else {
                    Write-Host '  ТРЕБУЕТ ВНИМАНИЯ:' -ForegroundColor Yellow
                    foreach ($reason in $reasons) { Write-Host "    - $(Get-AttentionText $reason)" -ForegroundColor Yellow }
                }
            }
        }
        $mirror = @(Get-Process -Name 'prro-webcheck-mirror' -ErrorAction SilentlyContinue)
        Write-Host ("Зеркало: " + $(if ($mirror.Count) { 'работает' } else { 'не запущено (mirror-start.cmd)' }))
        Write-Host ("Автозапуск: " + $(if (Test-Path -LiteralPath $StartupEntry) { 'включён' } else { 'выключен' }))
        if (Test-Path -LiteralPath $JournalFile) {
            Write-Host "Журнал сравнения: $JournalFile ($(@([System.IO.File]::ReadLines($JournalFile)).Count) строк; счётчики - journal.cmd)"
        }
    }
}
