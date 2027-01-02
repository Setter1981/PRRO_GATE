<#
.SYNOPSIS
  Репетиция на этом компьютере: шлюз (prro.exe) и зеркало, которое отправляет ему записанные
  вызовы 1С. Только ТЕСТОВАЯ касса и демо-сервер ДПС.

.DESCRIPTION
  Действия (каждое запускается своим .cmd из папки комплекта):

    GatewaySetup   один раз: создаёт настройки и базу шлюза, заводит тестовые кассы и
                   кассиров. Ничего не спрашивает, кроме одного подтверждения: кассы WebCheck —
                   из его settings.ini (повторяются только выбранные), касса шлюза — из файла
                   ответов gateway-answers.json рядом со скриптом, кассиры, ключи и пароли
                   ключей — из WebCheck отдельной программой комплекта
                   (prro-webcheck-import.exe, только для выбранных касс), которая заводит их
                   через шлюз (prro.exe admin add-operator). Без файла ответов —
                   выбор касс и вопросы, как раньше; без WebCheck или со старой сборкой шлюза —
                   кассир и ключ спрашиваются, пароль ключа спрашивает шлюз. Перед записью —
                   сводка и одно подтверждение (Y); -DryRun — только сводка; -Yes — без
                   подтверждения (для проверки комплекта).
    GatewayInstall  шлюз БЕЗ КАСС, сразу службой Windows: настройки (тестовый сервер ДПС), базы,
                   служба; проверяет, что отвечает страница администрирования. Кассы заводят на ней.
                   Ничего не спрашивает; его зовёт установщик (windows/installer). Настройки и базы,
                   которые уже есть, не трогает — только ставит службу. Нужны права администратора.
                   Обновления включены, канал stable (у репетиции — выключены). -Reports 0|1|2 и
                   -UpdatesByButton — выбор при новой установке, командами самого шлюза.
                   Режим — тестовый или боевой — у комплекта (kit-mode.txt, rig-mode.ps1); шлюз
                   другого режима здесь — отказ. -DryRun показывает prro.toml целиком.
    GatewayAddRegister  добавляет шлюзу ещё одну ТЕСТОВУЮ кассу (свой порт, свой кассир) и
                   записывает её в соответствия. Шлюз при этом должен быть остановлен.
    GatewayStart   запускает шлюз в этом окне; остановить — Ctrl+C.
    GatewayServiceOn   ставит шлюз СЛУЖБОЙ Windows: он работает без входа пользователя и без
                   окна, запускается вместе с Windows, останавливается корректно. Нужны права
                   администратора (gateway-service-on.cmd просит их сам).
    GatewayServiceOff  снимает службу; базы, настройки и журналы остаются.
    PrintServiceOn     ставит службу печати (print-service.exe) СЛУЖБОЙ Windows и запускает её. Принтер
                   в файле настроек не нужен: его описывает программа, которая печатает. Уже
                   стоящую службу перезапускает с настройками из файла. Если она слушает не только
                   этот компьютер (listen в настройках), разрешает входящие соединения к ней в
                   брандмауэре Windows (правило PrroPrintService); если только этот - такое правило
                   убирает. Правило - для сетей «Частная» и «Доменная», с -PublicNetworks - и для
                   «Общедоступной». Нужны права администратора (print-service-on.cmd просит сам).
    PrintServiceOff    снимает службу печати и её правило брандмауэра; настройки и журнал остаются.
    AnswerServiceOn    ставит службу ответов (prro-webcheck-mirror.exe answer) СЛУЖБОЙ Windows:
                   она отвечает 1С вместо WebCheck по данным шлюза. Кассы, кассиры и формы оплаты —
                   из соответствий комплекта, принтеры — у службы печати. Сама по себе ничего не
                   переключает. Нужны права администратора.
    AnswerServiceOff   снимает службу ответов; её данные и журнал остаются. Отказывает, пока 1С
                   отвечает шлюз.
    WebCheckAnswerOn   1С отвечает ШЛЮЗ вместо WebCheck. Отказывает, если шлюз не отвечает хоть об
                   одной кассе соответствий или служба ответов не отвечает. Просит закрыть 1С и
                   слово yes. Нужны права администратора.
    WebCheckAnswerOff  возвращает как было: прослойку, где она стояла раньше, иначе сам WebCheck.
    WebCheckAnswerStatus  кто отвечает 1С: WebCheck сам, WebCheck с прослойкой или шлюз; служба
                   ответов; кассы; сколько документов без известного результата и не напечатано.
    PrintSessionOn    сервер терминалов: служба печати будет запускаться в сеансе КАЖДОГО
                   пользователя при входе в Windows (общий для компьютера раздел реестра Run) и
                   отвечать на порту -PrintBasePort + номер сеанса. Файл настроек - тот же, что у
                   PrintServiceOn. Нужны права администратора (print-session-on.cmd просит сам).
    PrintSessionOff    отменяет этот запуск; уже запущенные программы не останавливает.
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
    print-service\print-service.toml, print-service\logs\   настройки и журнал службы печати

  Брандмауэр Windows меняют только PrintServiceOn / PrintServiceOff - одно правило, PrroPrintService
  (что решать - в rig-print.ps1).

  Файлов и настроек WebCheck и 1С не меняет ни одно действие. Реестр меняют только две пары
  действий: WebCheckAnswerOn / WebCheckAnswerOff — какой класс отвечает 1С под именем
  AddIn.vk_WebCheck и в каком режиме (скриптами прослойки install.ps1, uninstall.ps1, mode.ps1;
  решения этих действий — в rig-answer.ps1), и PrintSessionOn / PrintSessionOff — одно значение,
  PrroPrintSession в HKLM\...\CurrentVersion\Run.

  Из папки WebCheck (%ProgramData%\WebCheck; PRRO_WEBCHECK_DIR — другая, только для проверки
  комплекта) скрипты комплекта открывают ТОЛЬКО settings.ini, ospus.ini и
  Logo\ChekFooterSection.ini. Никогда не открывают и не просматривают DB\, Keys\, Lic\, Backup\,
  никогда не читают пароли ключей; в ospus.ini не читается ни одно значение с «pass» в имени.
  Правило и его сторож (Resolve-WebCheckFile) — в rig-webcheck.ps1. Базу WebCheck читает только
  prro-webcheck-import.exe, только для выбранных касс; сам шлюз чужих баз не читает.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('GatewaySetup', 'GatewayInstall', 'GatewayAddRegister', 'GatewayStart', 'GatewayServiceOn', 'GatewayServiceOff', 'PrintServiceOn', 'PrintServiceOff', 'PrintSessionOn', 'PrintSessionOff', 'AnswerServiceOn', 'AnswerServiceOff', 'WebCheckAnswerOn', 'WebCheckAnswerOff', 'WebCheckAnswerStatus', 'MirrorStart', 'AutostartOn', 'AutostartOff', 'Journal', 'Reconcile', 'Status')]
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
    # Только показать, что было бы сделано, ничего не записывать (GatewaySetup, GatewayInstall, GatewayServiceOn,
    # AnswerServiceOn, WebCheckAnswerOn, WebCheckAnswerOff).
    [switch]$DryRun,
    # Не ждать подтверждения (для проверки комплекта; при запущенной 1С — спросит всё равно).
    [switch]$Yes,

    # GatewayInstall, только новая установка: согласие на отчёты разработчику (0 / 1 / 2; -1 - не
    # задано, остаётся 0) и «обновлять только по кнопке» - те же переключатели, что на странице «Шлюз».
    [ValidateRange(-1, 2)]
    [int]$Reports = -1,
    [switch]$UpdatesByButton,

    # PrintSessionOn: базовый порт; служба печати сеанса N отвечает на порту «базовый + N».
    [ValidateRange(1, 65000)]
    [int]$PrintBasePort = 9200,

    # PrintServiceOn: правило брандмауэра - и для сетей, которые Windows считает «Общедоступными».
    # Действует до следующего запуска: без этого ключа правило снова только для «Частной» и «Доменной».
    [switch]$PublicNetworks,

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
# Кассиры из WebCheck: отдельная программа комплекта, заводит их через prro.exe admin add-operator.
# PRRO_RIG_IMPORT_EXE подменяет её — только для проверки самого комплекта.
$ImportExe = if ($env:PRRO_RIG_IMPORT_EXE) { $env:PRRO_RIG_IMPORT_EXE } else { Join-Path $Kit 'prro-webcheck-import.exe' }
$StartupEntry = Join-Path ([Environment]::GetFolderPath('Startup')) 'PrroRehearsal.cmd'
# Имя службы Windows для шлюза репетиции. PRRO_RIG_SERVICE_NAME — только для проверки комплекта.
$ServiceName = if ($env:PRRO_RIG_SERVICE_NAME) { $env:PRRO_RIG_SERVICE_NAME } else { 'PrroRehearsalGateway' }
# Служба печати: отдельная программа, со шлюзом не связана.
$PrintServiceName = 'PrroPrintService'
$PrintExe = Join-Path $Kit 'print-service.exe'
$PrintDir = Join-Path $Data 'print-service'
$PrintConfigFile = Join-Path $PrintDir 'print-service.toml'
# Служба ответов: 1С отвечает шлюз вместо WebCheck. Своя служба, не зеркало.
$AnswerServiceName = 'PrroWebCheckAnswer'
$AnswerUrl = 'http://127.0.0.1:18090'
$AnswerDir = Join-Path $env:ProgramData 'PRRO\answer'
$CompanionsDir = Join-Path $env:ProgramData 'PrroWebCheckTee\companions'
# Запуск службы печати в сеансе каждого пользователя: значение общего раздела Run - его Windows
# выполняет при входе любого пользователя и показывает в автозагрузке диспетчера задач.
$PrintRunKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'
$PrintRunName = 'PrroPrintSession'

. (Join-Path $Kit 'rig-mapping.ps1')
. (Join-Path $Kit 'rig-webcheck.ps1')
. (Join-Path $Kit 'rig-trust.ps1')
. (Join-Path $Kit 'rig-mode.ps1')
if ($Action -like '*Answer*') { . (Join-Path $Kit 'rig-answer.ps1') }
if ($Action -like 'Print*' -or $Action -like '*Answer*') { . (Join-Path $Kit 'rig-print.ps1') }
$Utf8 = New-Object System.Text.UTF8Encoding($false)
# Файл ответов разработчика: тестовые кассы шлюза и какие кассы WebCheck на них повторять.
$AnswersFile = Join-Path $Kit 'gateway-answers.json'

# Демо-сервер ДПС. Комплект репетиции работает только с ним и только с тестовой кассой.
# PRRO_RIG_DPS_ENDPOINT — только для проверки самого комплекта (закрытый локальный порт
# вместо сервера ДПС); шлюз примет для тестовой кассы лишь демо-сервер или локальный адрес.
$DemoDps = if ($env:PRRO_RIG_DPS_ENDPOINT) { $env:PRRO_RIG_DPS_ENDPOINT } else { 'https://cabinet.tax.gov.ua:9443' }
# Боевой комплект (rig-mode.ps1) — только шлюз установщика, GatewayInstall; его адрес — $ProductionDps.
$KitMode = Get-KitMode $Kit

function Step([string]$text) { Write-Host ''; Write-Host "== $text" -ForegroundColor Cyan }
# Что ещё сказать при отказе (GatewayInstall: выбор человека, который не успели применить).
$FailNote = ''
function Fail([string]$text) { Write-Host ''; Write-Host "ОШИБКА: $text$FailNote" -ForegroundColor Red; exit 1 }

function Ask([string]$question, [string]$pattern, [string]$hint) {
    while ($true) {
        $raw = Read-Host $question
        if ($null -eq $raw) { Fail "Ответа нет (ввод закончился): $question" }
        $answer = $raw.Trim()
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

# Запуск программы шлюза в папке $dir с перехватом вывода (UTF-8): { code, lines }. Только для
# команд без вопросов — вывод показывается после окончания.
function Invoke-GatewayCaptured([string]$dir, [string[]]$arguments) {
    return (Invoke-Captured $GatewayExe $dir $arguments)
}

# То же для программы импорта кассиров из WebCheck.
function Invoke-ImportCaptured([string]$dir, [string[]]$arguments) {
    return (Invoke-Captured $ImportExe $dir $arguments)
}

function Invoke-Captured([string]$exe, [string]$dir, [string[]]$arguments) {
    $ErrorActionPreference = 'Continue'
    $encoding = $null
    try {
        $encoding = [Console]::OutputEncoding
        [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
    }
    catch { $encoding = $null }
    Push-Location -LiteralPath $dir
    try {
        $lines = @(& $exe @arguments 2>&1 | ForEach-Object { "$_" })
        return [pscustomobject]@{ code = $LASTEXITCODE; lines = $lines }
    }
    finally {
        Pop-Location
        if ($null -ne $encoding) { try { [Console]::OutputEncoding = $encoding } catch { } }
    }
}

# Настройки шлюза репетиции: ТЕСТОВЫЕ кассы, каждая на своём порту, демо-сервер ДПС.
# $updatesOn — новая установка шлюза (GatewayInstall): обновления включены; у репетиции — выключены.
# $mode production — боевой комплект: другой адрес податковой и другая первая строка, больше ничего.
function New-GatewayToml($registers, [bool]$emergencyRegime = $false, [int]$adminPort = 8443, $site = $null, [bool]$updatesOn = $false, [string]$mode = 'test') {
    $production = ($mode -ceq 'production')
    $lines = @(
        $(if ($production) { '# Шлюз. БОЙОВИЙ режим: справжні фіскальні чеки. Створено встановлювачем.' } else { '# Шлюз репетиции. ТЕСТОВАЯ касса, демо-сервер ДПС. Создано gateway-setup.cmd.' })
        'app_name = "prro"'
        'version = "0.1.0"'
        ''
        '[database]'
        'db_path = "var/prro.sqlite3"'
        'secure_db_path = "var/prro_secure.sqlite3"'
        ''
        '[admin_ui]'
        '# Страница администрирования (журнал проблем, настройки касс, диагностика) — только на этом'
        '# компьютере. Порт выбран при настройке: 8443 или следующий свободный до 8452.'
        'enabled = true'
        "listen = `"127.0.0.1:$adminPort`""
        ''
    )
    $number = 0
    foreach ($r in @($registers)) {
        $number++
        $lines += @('[[listeners]]', 'type = "rest_http"', "port = $($r.port)", "driver_id = `"pos-$number`"",
            "fn = `"$($r.gateway_fn)`"", 'listen_addr = "127.0.0.1"', '')
    }
    # Строка «[supervisor]» после пустой: по ней gateway-add-register.cmd находит, куда добавить кассу.
    $lines += @(
        '[supervisor]'
        'enabled = true'
        ''
        '[supervisor.dps]'
        "endpoint = `"$(if ($production) { $ProductionDps } else { $DemoDps })`""
        'request_timeout_seconds = 30'
        '# Командный API налоговой, только чтение: список касс, с которыми может работать ключ'
        '# («Заповнити з ДПС» на странице «Нова каса» в админке).'
        'command_url = "http://fs.tax.gov.ua:8609/fs/cmd"'
        ''
        '[offline]'
        '# При обрыве связи с ДПС касса сама уходит в офлайн (если смена открыта и есть офлайн-коды)'
        '# и сама возвращается, когда связь появится.'
        'auto_enter_on_unreachable = true'
        '# Касса сама просит у ДПС офлайн-коды, пока она онлайн и смена открыта, когда свободных кодов'
        '# остаётся не больше минимума (у кассы со своими мин / макс — по ним, иначе 50 и запрос 500).'
        'auto_replenish_codes = true'
        'auto_replenish_min_free = 50'
        'auto_replenish_batch = 500'
        '# Военное или чрезвычайное положение (Закон 265/95-ВР, разд. II, п. 13): true снимает лимиты'
        '# офлайна 36 ч подряд и 168 ч в месяц; офлайн-коды остаются обязательными. Ответ при настройке.'
        "emergency_regime = $(if ($emergencyRegime) { 'true' } else { 'false' })"
    )
    # Адреса отчётов разработчику и обновлений (Get-SiteSettings); пустой адрес — раздела нет.
    if ($null -ne $site -and $site.telemetry_url) {
        $lines += @('', '[telemetry]', '# Отчёты разработчику уходят только после согласия на странице «Шлюз» админки.', "url = $(ConvertTo-TomlString $site.telemetry_url)")
        if ($site.enrollment_key) { $lines += "enrollment_key = $(ConvertTo-TomlString $site.enrollment_key)" }
    }
    if ($null -ne $site -and $site.manifest_url) {
        $state = @('# Обновления ВЫКЛЮЧЕНЫ: комплект их не включает никогда.', 'enabled = false')
        if ($updatesOn) { $state = @('# Канал stable. Сам или только по кнопке — переключатель на странице «Шлюз», не здесь.', 'enabled = true') }
        $lines += @('', '[updates]') + $state + "manifest_url = $(ConvertTo-TomlString $site.manifest_url)"
    }
    return (($lines -join "`n") + "`n")
}

# Строка TOML в кавычках: обратная косая черта и кавычка экранируются.
function ConvertTo-TomlString([string]$value) { return '"' + $value.Replace('\', '\\').Replace('"', '\"') + '"' }

# Военное или чрезвычайное положение: снять лимиты офлайна 36 ч / 168 ч? Один вопрос; Enter или
# конец ввода — нет (лимиты действуют).
function Read-EmergencyRegime {
    $raw = Read-Host 'Военное или чрезвычайное положение: снять лимиты офлайна 36 ч подряд / 168 ч в месяц? Y - да, Enter - нет'
    if ($null -eq $raw) { return $false }
    return ($raw.Trim() -match '^[YyДд]$')
}

# Шапка ТЕСТОВОЙ кассы: без названия, точки и адреса шлюз кассу не заводит. Значения условные —
# чеки репетиции не покупательские; сменить: страница «Налаштування» кассы или prro.exe admin set-header.
function Get-TestHeaderArguments {
    return @('--org-name', 'Тестове підприємство', '--point-name', 'Репетиція', '--org-address', 'Тестова адреса')
}

function Get-AddFnArguments($r) {
    $arguments = @('admin', 'add-fn', '--config', 'prro.toml', '--fn', $r.gateway_fn, '--tax-number', $r.tax_number, '--fiscal-mode', 'test')
    if ($r.offline) { $arguments += @('--min-offline-codes', [string]$r.offline.min, '--max-offline-codes', [string]$r.offline.max) }
    return ($arguments + @(Get-TestHeaderArguments))
}

# Можно ли взять кассиров из WebCheck: есть ли в комплекте prro-webcheck-import.exe и знает ли
# шлюз `admin add-operator --outcome-codes` (в старых сборках — нет). '' — можно, иначе причина.
function Get-ImportUnavailable {
    if (-not (Test-Path -LiteralPath $ImportExe)) { return "в комплекте нет программы $(Split-Path -Leaf $ImportExe)" }
    $run = Invoke-GatewayCaptured ([System.IO.Path]::GetTempPath()) @('admin', 'add-operator', '--help')
    if ($run.code -ne 0 -or -not ((@($run.lines) -join "`n").Contains('--outcome-codes'))) {
        return 'в этой сборке шлюза нет admin add-operator --outcome-codes (старая сборка)'
    }
    return ''
}

# Кого программа импорта возьмёт из WebCheck для выбранных касс (--dry-run: имена, последние 4
# цифры налоговых номеров, что проверил шлюз; паролей и путей нет). Для этого шлюз во
# ВРЕМЕННОЙ папке — не в папке данных — заводит пробную базу и кассы; папка сразу удаляется.
# Возвращает '' (строки — в $r.preview) или причину, почему не вышло.
function Get-ImportPreview($registers, [string]$webCheckDir) {
    $scratch = Join-Path ([System.IO.Path]::GetTempPath()) ('prro-rig-preview-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path (Join-Path $scratch 'var') | Out-Null
    try {
        [System.IO.File]::WriteAllText((Join-Path $scratch 'prro.toml'), (New-GatewayToml $registers), $Utf8)
        $run = Invoke-GatewayCaptured $scratch @('migrate', '--config', 'prro.toml')
        if ($run.code -ne 0) { return "шлюз не создал пробную базу (код $($run.code))" }
        foreach ($r in @($registers)) {
            $run = Invoke-GatewayCaptured $scratch (Get-AddFnArguments $r)
            if ($run.code -ne 0) { return "шлюз не завёл кассу $($r.gateway_fn) в пробной базе (код $($run.code))" }
            $run = Invoke-ImportCaptured $scratch @('--gateway', $GatewayExe, '--config', 'prro.toml', '--fn', $r.gateway_fn,
                '--webcheck-dir', $webCheckDir, '--webcheck-fn', $r.webcheck_fn, '--dry-run')
            if ($run.code -ne 0) {
                $why = (@($run.lines) | Select-Object -Last 3) -join ' / '
                if ($why) { $why = ": $why" }
                return "не прочитаны кассиры кассы $($r.webcheck_fn) в WebCheck (prro-webcheck-import, код $($run.code))$why"
            }
            $r.preview = @($run.lines)
            if ($r.preview.Count -eq 0) { $r.preview = @('(программа импорта не назвала ни одного кассира)') }
        }
        return ''
    }
    finally { Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue }
}

# Какие кассы WebCheck повторять — выбирает человек; по умолчанию не выбрана ни одна.
function Select-WebCheckRegisters($webCheck) {
    $list = @($webCheck.registers)
    Write-Host ''
    Write-Host 'Кассы в настройках WebCheck:'
    for ($i = 0; $i -lt $list.Count; $i++) { Write-Host "  [$($i + 1)] $(Format-WebCheckRegister $list[$i])" }
    while ($true) {
        $raw = Read-Host 'Какие из них повторять на шлюзе? Номера касс или [номера] строк через пробел (Enter - ни одной, ничего не менять)'
        if ($null -eq $raw) { return @() }
        $chosen = @()
        $unknown = @()
        foreach ($token in @($raw.Trim() -split '[\s,;]+' | Where-Object { $_ })) {
            $token = $token.Trim('[]'.ToCharArray())
            $position = 0
            if (@($list | Where-Object { $_.fn -eq $token }).Count -gt 0) { $fn = $token }
            elseif ([int]::TryParse($token, [ref]$position) -and $position -ge 1 -and $position -le $list.Count) { $fn = $list[$position - 1].fn }
            else { $unknown += $token; continue }
            $chosen += $fn
        }
        # Одна касса WebCheck — один раз (то же правило, что для файла ответов).
        # Касса шлюза и порт ещё не выбраны: у каждой строки свои, чтобы сработало только это правило.
        $i = 0
        $twice = @(Test-RegisterUniqueness @($chosen | ForEach-Object { $i++; [pscustomobject]@{ webcheck = $_; gateway = "?$i"; port = $i } }))
        if ($unknown.Count -eq 0 -and $twice.Count -eq 0) { return @($chosen) }
        if ($unknown.Count -gt 0) { Write-Host "  Таких касс в списке нет: $($unknown -join ', ')." -ForegroundColor Yellow }
        foreach ($message in $twice) { Write-Host "  Не підходить: $message" -ForegroundColor Yellow }
    }
}

# Налоговый номер владельца для кассы шлюза; Enter — как у этой кассы в WebCheck (если он там есть).
function Read-TaxNumber($webCheck, [string]$webCheckFn) {
    $tin = ''
    foreach ($w in @($webCheck.registers)) { if ($w.fn -eq $webCheckFn -and $w.tin -match '^\d{8,12}$') { $tin = $w.tin } }
    if (-not $tin) { return (Ask 'Налоговый номер владельца кассы (8-12 цифр)' '^\d{8,12}$' 'от 8 до 12 цифр') }
    return (Ask "Налоговый номер владельца кассы (8-12 цифр; Enter - как у кассы $webCheckFn в WebCheck, $(Format-TaxNumber $tin))" '^(\d{8,12})?$' 'от 8 до 12 цифр или Enter')
}

# Кассир кассы шлюза — как раньше: вопросы (или параметры); пароль ключа потом спросит шлюз.
function Read-Cashier($r, [string]$inn, [string]$name, [string]$keyPath, [string]$webCheckCashier) {
    Write-Host "Кассир кассы шлюза $($r.gateway_fn):"
    if (-not $inn) { $inn = Ask 'РНОКПП кассира, чей ключ будет подписывать (10 цифр)' '^\d{10}$' 'ровно 10 цифр' }
    if (-not $name) { $name = Ask 'Имя кассира (для журнала)' '\S' 'не пусто' }
    if (-not $keyPath) { $keyPath = Ask 'Путь к файлу ключа кассира' '\S' 'не пусто' }
    if (-not (Test-Path -LiteralPath $keyPath)) { Fail "Файл ключа не найден: $keyPath" }
    if (-not $webCheckCashier) {
        $webCheckCashier = Ask 'Номер кассира в вызовах 1С (OperatorID; Enter - такой же, как РНОКПП)' '^\d*$' 'только цифры'
    }
    if (-not $webCheckCashier) { $webCheckCashier = $inn }
    return [pscustomobject]@{ inn = $inn; name = $name; key_path = $keyPath; webcheck_id = $webCheckCashier }
}

# Завести кассира с ключом — как раньше: пароль ключа спрашивает шлюз.
function Add-Cashier($r) {
    Step "Кассир и ключ (касса $($r.gateway_fn))"
    Write-Host 'Сейчас шлюз спросит пароль ключа. Пароль вводится здесь, в этом окне, и никуда не записывается.'
    $code = Invoke-Gateway @('admin', 'add-operator', '--config', 'prro.toml', '--fn', $r.gateway_fn, '--inn', $r.cashier.inn, '--name', $r.cashier.name, '--key-path', $r.cashier.key_path)
    if ($code -ne 0) { Fail "Не удалось завести кассира (код $code). Касса и база созданы; повторите: prro.exe admin add-operator --config prro.toml --fn $($r.gateway_fn) --inn ... --name ... --key-path ..." }
}

# Соответствие кассиров для зеркала: номер кассира в вызовах 1С -> РНОКПП кассира шлюза. Кассиры,
# которых шлюз взял из WebCheck, заведены под своими номерами — для них строк не нужно.
function Get-PlanCashiers($registers) {
    $cashiers = @()
    $seen = @{}
    foreach ($r in @($registers)) {
        if ($null -eq $r.cashier -or $seen.ContainsKey($r.cashier.webcheck_id)) { continue }
        $seen[$r.cashier.webcheck_id] = $true
        $cashiers += [pscustomobject]@{ webcheck = $r.cashier.webcheck_id; gateway = $r.cashier.inn }
    }
    return @($cashiers)
}

# Можно ли этому пользователю открыть настройки шлюза. Установка службой закрывает папку шлюза
# для всех, кроме SYSTEM и Администраторов (rig-trust.ps1, Get-GatewayDirAclSpec).
function Test-GatewayDirOpen {
    if (-not (Test-Path -LiteralPath $GatewayDir)) { return $true }
    try { [void][System.IO.Directory]::GetFileSystemEntries($GatewayDir); return $true }
    catch [System.UnauthorizedAccessException] { return $false }
    catch { return $true }
}

function Fail-GatewayDirClosed {
    Fail "шлюз встановлено службою; консольний запуск — лише від адміністратора. Папка $GatewayDir закрыта для всех, кроме SYSTEM и Администраторов: запустите это из окна администратора."
}

# Служба Windows шлюза репетиции, если она установлена.
function Get-GatewayService { return Get-Service -Name $ServiceName -ErrorAction SilentlyContinue }

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    return ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Закрыть папку шлюза, установить службу и запустить её (GatewayServiceOn, GatewayInstall).
# Дождаться, что шлюз отвечает, — дело вызвавшего действия: у каждого своя проверка.
function Install-GatewayService($aclSpec, [string]$logs) {
    Step 'Права на папку шлюза'
    $aclFailures = @(Set-GatewayDirAcl $GatewayDir $aclSpec)
    if ($aclFailures.Count -gt 0) {
        Fail ("Не удалось закрыть папку шлюза $GatewayDir; служба не установлена:`n  " + ($aclFailures -join "`n  "))
    }
    Write-Host "  $GatewayDir и всё в ней: полный доступ только у SYSTEM и Администраторов."
    Write-Host '  Запись прослойки и папка зеркала не тронуты.'

    Step 'Служба Windows'
    $code = Invoke-Gateway @('service', 'install', '--config', $ConfigFile, '--name', $ServiceName)
    if ($code -ne 0) { Fail "Не удалось установить службу (код $code)." }

    Step 'Запуск'
    try { Start-Service -Name $ServiceName }
    catch { Fail "Служба установлена, но не запустилась: $($_.Exception.Message) Журнал шлюза: $logs" }
}

# Адрес страницы администрирования из prro.toml ('' — страница выключена или адреса нет).
function Get-AdminPageUrl([string]$toml) {
    $section = [regex]::Match($toml, '(?ms)^\[admin_ui\][ \t]*\r?$(.*?)(?=^\[|\z)').Groups[1].Value
    if ($section -notmatch '(?m)^[ \t]*enabled[ \t]*=[ \t]*true\b') { return '' }
    if ($section -match '(?m)^[ \t]*listen[ \t]*=[ \t]*"(127\.0\.0\.1:\d+)"') { return "http://$($Matches[1])/" }
    return ''
}

# Отвечает ли по этому адресу страница администрирования шлюза: её форма входа.
function Test-AdminPage([string]$url) {
    try { return ([string](Invoke-WebRequest -Uri "$($url)login" -UseBasicParsing -TimeoutSec 5).Content).Contains('action="/login"') }
    catch { return $false }
}

# Адреса новой установки (GatewayInstall): отчёты — как у репетиции, без ключа сборщика;
# обновления — канал stable для той сборки, что в комплекте (channels/<канал>/<сборка>, раскладка —
# scripts/release/README.md). PRRO_RIG_TELEMETRY_URL / PRRO_RIG_UPDATES_URL — только для проверки
# комплекта: чтобы она не обращалась ни к сборщику, ни к серверу обновлений.
function Get-InstallSite {
    $site = Get-SiteSettings $null
    if ($env:PRRO_RIG_TELEMETRY_URL) { $site.telemetry_url = $env:PRRO_RIG_TELEMETRY_URL }
    if ($env:PRRO_RIG_UPDATES_URL) { $site.manifest_url = $env:PRRO_RIG_UPDATES_URL; return $site }
    $run = Invoke-GatewayCaptured ([System.IO.Path]::GetTempPath()) @('version')
    $target = ''
    foreach ($line in @($run.lines)) { if ($line -match '^\s*prro\s+\S+\s+\(([a-z0-9_]+(-[a-z0-9_]+)+)\)\s*$') { $target = $Matches[1] } }
    if (-not $target) { Fail "prro.exe не каже, яка це збірка (prro.exe version, код $($run.code)): адресу оновлень не визначити. Нічого не записано." }
    $site.manifest_url = "https://updates.omela.pp.ua/channels/stable/$target/manifest.json"
    return $site
}

# Выбор человека при новой установке — теми же командами, что и страница «Шлюз» (одна реализация в
# шлюзе). Возвращает, что не вышло, словами.
function Set-FirstChoices {
    $problems = @()
    if ($Reports -ge 0) {
        Step "Звіти розробнику: рівень $Reports"
        $code = Invoke-Gateway @('admin', 'telemetry', '--config', 'prro.toml', '--level', [string]$Reports)
        if ($code -ne 0) { $problems += "рівень звітів $Reports (код $code)" }
    }
    if ($UpdatesByButton) {
        Step 'Оновлення: тільки по кнопці'
        $code = Invoke-Gateway @('admin', 'update', 'auto', 'off', '--config', 'prro.toml')
        if ($code -ne 0) { $problems += "«оновлювати тільки по кнопці» (код $code)" }
    }
    return $problems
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

# Команда, которой служба печати запускается при входе пользователя; $null - запуск не включён.
function Get-PrintSessionCommand {
    $run = Get-ItemProperty -LiteralPath $PrintRunKey -ErrorAction SilentlyContinue
    if ($run -and $run.PSObject.Properties.Name -contains $PrintRunName) { return [string]$run.$PrintRunName }
    return $null
}

# Правило брандмауэра Windows для службы печати (что в нём - rig-print.ps1). Код netsh: 0 - сделано,
# для show - правило есть.
function Invoke-Netsh([string[]]$arguments) {
    $ErrorActionPreference = 'Continue'
    $lines = @(& (Join-Path $env:SystemRoot 'System32\netsh.exe') @arguments 2>&1 | ForEach-Object { "$_" })
    return [pscustomobject]@{ code = $LASTEXITCODE; lines = $lines }
}

# Убирает наше правило; было ли оно.
function Remove-PrintFirewallRule {
    if ((Invoke-Netsh (Get-PrintFirewallArguments 'show')).code -ne 0) { return $false }
    [void](Invoke-Netsh (Get-PrintFirewallArguments 'delete'))
    if ((Invoke-Netsh (Get-PrintFirewallArguments 'show')).code -eq 0) {
        Fail "Правило брандмауэра Windows «$PrintFirewallRule» не удаляется. Уберите его сами: «Монитор брандмауэра Защитника Windows», «Правила для входящих подключений»."
    }
    return $true
}

# К каким сетям подключён компьютер и чем их считает Windows: { name, index, category }. Не узнать (до
# Windows 8 такой команды нет) - пусто: это только подсказка, служба из-за неё не страдает.
function Get-ConnectedNetworks {
    try {
        return @(Get-NetConnectionProfile -ErrorAction Stop | ForEach-Object {
                [pscustomobject]@{ name = [string]$_.Name; index = [int]$_.InterfaceIndex; category = [string]$_.NetworkCategory }
            })
    }
    catch { return @() }
}

# Причина «касса требует внимания» по-русски (коды — из ответа шлюза на запрос состояния).
function Get-AttentionText([string]$code) {
    switch ($code) {
        'NODE_STOP_MODE' { return 'касса остановлена: есть документ, о судьбе которого шлюз не знает (нужен оператор)' }
        'WAITS_TAX_SERVICE' { return 'касса ждёт ответа налоговой о документе и продолжит сама (оператор не нужен)' }
        'NODE_BLOCKED' { return 'касса заблокирована налоговой' }
        'NODE_CRYPTO_DEGRADED' { return 'неисправность подписи (ключ, сертификат)' }
        'SHIFT_REQUIRES_MANUAL_RECONCILIATION' { return 'смена ждёт ручной сверки' }
        'SHIFT_ERROR' { return 'смена в состоянии ошибки' }
        'SHIFT_DURATION_LIMIT_NEAR' { return 'смена идёт 23 часа или дольше: в 24 часа продажа будет запрещена, смену закроет автоматический Z — закройте смену' }
        'DOCUMENTS_REQUIRE_MANUAL_RECONCILIATION' { return 'есть документы на ручной сверке' }
        'NO_SIGNING_KEY' { return 'ключ кассира не загружен' }
        'KEY_EXPIRING' { return 'срок действия ключа заканчивается (меньше 15 дней)' }
        'NO_OFFLINE_CODES' { return 'не осталось офлайн-кодов: в офлайне касса работать не сможет' }
        'OFFLINE_MONTH_LIMIT_REACHED' { return 'исчерпан месячный лимит работы офлайн (168 часов)' }
        'AUTO_REPLENISH_STOPPED' { return 'автозапрос офлайн-кодов приостановлен: на последний запрос не пришёл ответ; возобновится сам после следующего принятого ДПС документа' }
        'HEADER_INCOMPLETE' { return 'в шапке чека не хватает названия предприятия, названия точки, адреса или налогового номера: заполните их на странице «Налаштування» кассы, раздел «Шапка чека»' }
        default { return $code }
    }
}

# Отвечает ли шлюз; возвращает разобранный ответ или $null.
function Get-GatewayStatus($settings) {
    $url = "http://127.0.0.1:$($settings.port)/v1/status/$($settings.fn_gateway)"
    try { return Invoke-RestMethod -Uri $url -TimeoutSec 3 }
    catch { return $null }
}

# Шлюз запущен, но ещё не обслуживает: запускается или ставит обновление (на любой запрос
# отвечает 503 с кодом GATEWAY_STARTING / GATEWAY_UPDATING). Возвращает этот код или $null.
function Get-GatewayNotYet($settings) {
    $url = "http://127.0.0.1:$($settings.port)/v1/status/$($settings.fn_gateway)"
    try { Invoke-RestMethod -Uri $url -TimeoutSec 3 | Out-Null; return $null }
    catch {
        # У ошибки без ответа сервера (никто не слушает, порт держит чужая программа) в
        # PowerShell 7 свойства Response нет вовсе, а строгий режим чтение такого свойства
        # превращает в ошибку: сначала спросить, есть ли оно.
        $failure = $_
        $response = $null
        if ($failure.Exception.PSObject.Properties['Response']) { $response = $failure.Exception.Response }
        if (($null -eq $response) -or ([int]$response.StatusCode -ne 503)) { return $null }
        $body = ''
        if ($failure.ErrorDetails -and $failure.ErrorDetails.Message) { $body = [string]$failure.ErrorDetails.Message }
        if ($body -match '"error_code"\s*:\s*"(GATEWAY_STARTING|GATEWAY_UPDATING)"') { return $Matches[1] }
        return $null
    }
}

# Работает ли наш шлюз на порту: обслуживает или ещё не обслуживает (выше).
function Test-GatewayRunning($settings) {
    return [bool]((Get-GatewayStatus $settings) -or (Get-GatewayNotYet $settings))
}

# Служба ответов: установлена ли, работает ли, что отвечает на запрос состояния ($null — ничего).
function Get-AnswerServiceState {
    $service = Get-Service -Name $AnswerServiceName -ErrorAction SilentlyContinue
    $state = $null
    if ($service) {
        try { $state = Invoke-RestMethod -Uri "$AnswerUrl/v1/addin/state" -TimeoutSec 5 } catch { $state = $null }
    }
    return [pscustomobject]@{ installed = [bool]$service; running = ($null -ne $service -and $service.Status -eq 'Running'); state = $state }
}

# Перед переключением: 1С закрыта, смена закрыта — и слово yes. Загружена ли компонента именно в
# эту 1С, просто не узнать (32-битная 1С, чужие сеансы), поэтому называется любая запущенная.
function Confirm-Switch {
    $running = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -like '1cv8*' })
    if ($running.Count -gt 0) {
        Write-Host "СНАЧАЛА ЗАКРОЙТЕ 1С. Сейчас запущено: $(@($running | ForEach-Object { "$($_.ProcessName) (PID $($_.Id))" }) -join ', ')." -ForegroundColor Yellow
        Write-Host 'Открытая 1С до перезапуска продолжит работать по-старому.' -ForegroundColor Yellow
    }
    Write-Host 'Смена должна быть закрыта: WebCheck и шлюз - две разные кассы, о смене друг друга они не знают.'
    if ($Yes -and $running.Count -eq 0) { return }
    $raw = Read-Host 'Продолжить? Введите yes'
    if ($null -eq $raw -or $raw.Trim() -ne 'yes') { Fail 'Отменено, ничего не изменено.' }
}

# Скрипт прослойки (install / uninstall / mode) в этом же окне; его отказ — отказ действия.
function Invoke-TeeScript([string]$name, [hashtable]$arguments) {
    try { & (Join-Path $Kit $name) @arguments }
    catch { Fail "$($_.Exception.Message)" }
}

# Процессы зеркала: та же программа, но не служба ответов.
function Get-MirrorProcesses {
    $answer = Get-CimInstance -ClassName Win32_Service -Filter "Name='$AnswerServiceName'" -ErrorAction SilentlyContinue
    $answerPid = if ($answer) { [int]$answer.ProcessId } else { 0 }
    return @(Get-Process -Name 'prro-webcheck-mirror' -ErrorAction SilentlyContinue | Where-Object { $_.Id -ne $answerPid })
}

# В боевом комплекте нет дороги репетиции: она заводит ТЕСТОВЫЕ кассы, а зеркало повторяет шлюзу
# записанные чеки WebCheck — здесь каждый такой повтор стал бы настоящим фискальным чеком.
if ($KitMode -ne 'test' -and @('GatewaySetup', 'GatewayAddRegister', 'MirrorStart', 'AutostartOn') -contains $Action) {
    Fail "Дії $Action у цьому комплекті немає (його режим: $KitMode). Каси додають на сторінці налаштувань шлюзу. Нічого не змінено."
}
if (-not $DryRun -and @('GatewayInstall', 'GatewayServiceOn', 'GatewayStart') -contains $Action) {
    $refusal = Get-ProductionRunRefusal $KitMode @(Get-ChildItem -Path Env: | ForEach-Object { $_.Name })
    if ($refusal) { Fail $refusal }
}
# PRRO_RIG_ANY_FOLDER — только для проверки самого комплекта: он лежит во временной папке.
if (-not $DryRun -and -not $env:PRRO_RIG_ANY_FOLDER -and @('GatewayInstall', 'GatewayServiceOn', 'PrintServiceOn', 'AnswerServiceOn', 'PrintSessionOn') -contains $Action) {
    $refusal = Get-KitPlaceRefusal $Kit (Get-ProgramFolders)
    if ($refusal) { Fail $refusal }
}

switch ($Action) {

    'GatewaySetup' {
        if (-not (Test-Path -LiteralPath $GatewayExe)) { Fail "Нет $GatewayExe — комплект неполный." }
        # Уже настроенный шлюз поверх не перенастраивается. С файлом ответов (или параметрами)
        # его кассы сравниваются с записанными: то же самое — ничего не меняется; касса шлюза под
        # другой кассой WebCheck — отказ с номерами.
        $setUpMessage = ''
        if (-not (Test-GatewayDirOpen)) {
            $setUpMessage = "Шлюз уже настроен и установлен службой: папка $GatewayDir закрыта для всех, кроме SYSTEM и Администраторов. Повторная настройка поверх не делается."
        }
        elseif (Test-Path -LiteralPath $ConfigFile) {
            $setUpMessage = "Шлюз уже настроен ($ConfigFile). Повторная настройка поверх не делается: в базе шлюза — выпущенные документы кассы. Ещё одна касса — gateway-add-register.cmd."
        }
        $recorded = @()
        if (Test-Path -LiteralPath $SettingsFile) { $recorded = @((Get-RigMapping (Read-Settings)).registers) }
        if ($setUpMessage -and ($recorded.Count -eq 0 -or (-not $GatewayFn -and -not (Test-Path -LiteralPath $AnswersFile)))) {
            Fail $setUpMessage
        }

        Write-Host 'Касса шлюза должна быть ТЕСТОВОЙ (демо-сервер ДПС) — не боевой.'
        Write-Host 'Если этой кассой уже работал другой экземпляр шлюза (например, в WSL), НЕ заводите'
        Write-Host 'её здесь: два шлюза на одной кассе ломают цепочку документов. Возьмите другую'
        Write-Host 'тестовую кассу или перенесите базу того экземпляра.'

        # Кассы WebCheck — из его settings.ini (сторож: rig-webcheck.ps1, Resolve-WebCheckFile).
        $webCheckDir = Get-WebCheckDir
        $webCheck = Get-WebCheckRegisters $webCheckDir
        Write-Host ''
        if ($webCheck.problem) {
            Write-Host "WebCheck: $($webCheck.problem)." -ForegroundColor Yellow
            Write-Host 'Номер кассы WebCheck, вызовы которой повторять, будет спрошен; кассиров из WebCheck взять не получится.' -ForegroundColor Yellow
        }
        else { Write-Host "Настройки WebCheck прочитаны: $($webCheck.file) (касс: $(@($webCheck.registers).Count))." }

        # Какие кассы WebCheck повторять и на каких ТЕСТОВЫХ кассах шлюза.
        $registers = @()
        $answers = $null
        if ($GatewayFn) {
            $source = 'параметры запуска'
            if (-not $WebCheckFn) { $WebCheckFn = Ask 'Номер кассы в WebCheck, вызовы которой повторять (10 цифр)' '^\d{10}$' 'ровно 10 цифр' }
            if (-not $TaxNumber) { $TaxNumber = Read-TaxNumber $webCheck $WebCheckFn }
            $registers += New-PlanRegister $webCheck $WebCheckFn $GatewayFn $TaxNumber $Port
        }
        elseif (Test-Path -LiteralPath $AnswersFile) {
            $source = "из файла ответов $AnswersFile"
            $answers = Read-GatewayAnswers $AnswersFile $Port
            if (@($answers.problems).Count -gt 0) { Fail ("В файле ответов $AnswersFile ошибки:`n  " + (@($answers.problems) -join "`n  ")) }
            foreach ($a in @($answers.registers)) { $registers += New-PlanRegister $webCheck $a.webcheck_fn $a.gateway_fn $a.tax_number $a.port }
        }
        elseif (-not $webCheck.problem) {
            $source = 'ответы на вопросы'
            Write-Host "Файла ответов нет ($AnswersFile): кассы выбираются здесь."
            $next = $Port
            foreach ($fn in @(Select-WebCheckRegisters $webCheck)) {
                $gateway = Ask "Номер ТЕСТОВОЙ кассы шлюза, на которой повторять кассу WebCheck $fn (10 цифр)" '^\d{10}$' 'ровно 10 цифр'
                $tax = Read-TaxNumber $webCheck $fn
                $registers += New-PlanRegister $webCheck $fn $gateway $tax $next
                $next++
            }
        }
        else {
            $source = 'ответы на вопросы'
            Write-Host "Файла ответов нет ($AnswersFile): вопросы, как раньше."
            $GatewayFn = Ask 'Номер ТЕСТОВОЙ кассы для шлюза (10 цифр)' '^\d{10}$' 'ровно 10 цифр'
            $TaxNumber = Ask 'Налоговый номер владельца кассы (8-12 цифр)' '^\d{8,12}$' 'от 8 до 12 цифр'
            $WebCheckFn = Ask 'Номер кассы в WebCheck, вызовы которой повторять (10 цифр)' '^\d{10}$' 'ровно 10 цифр'
            $registers += New-PlanRegister $webCheck $WebCheckFn $GatewayFn $TaxNumber $Port
        }
        if ($registers.Count -eq 0) {
            Write-Host ''
            Write-Host 'Ни одна касса WebCheck не выбрана - ничего не меняется.' -ForegroundColor Yellow
            exit 0
        }

        $problems = @()
        foreach ($r in $registers) {
            if ($r.tax_number -notmatch '^\d{8,12}$') {
                $problems += "Касса шлюза $($r.gateway_fn): налоговый номер — от 8 до 12 цифр (не указан, и у кассы $($r.webcheck_fn) в WebCheck его нет)."
            }
            $problems += @(Test-GatewayRegisterNotWebCheck $webCheck.registers $r.gateway_fn)
        }
        $mapping = [pscustomobject]@{
            registers = @($registers | ForEach-Object { [pscustomobject]@{ webcheck = $_.webcheck_fn; gateway = $_.gateway_fn; port = $_.port } })
            cashiers  = @()
            pay_forms = @()
        }
        # Каждая касса — один раз (rig-mapping.ps1, Test-RegisterUniqueness) и не под другой кассой
        # WebCheck, чем уже записано на этом шлюзе. До любой записи и до вызова шлюза.
        $problems += @(Test-RigMapping $mapping)
        $problems += @(Test-RegistersAgainstRecorded $mapping.registers $recorded)
        if ($problems.Count -gt 0) { Fail ("Так настроить нельзя:`n  " + ($problems -join "`n  ")) }
        if ($setUpMessage) {
            if (Test-SameRegisters $mapping.registers $recorded) {
                Write-Host ''
                Write-Host 'Ці каси вже налаштовані на цьому шлюзі саме так - нічого не змінюється.' -ForegroundColor Green
                exit 0
            }
            Fail $setUpMessage
        }
        $uniqueness = "Номери кас: кожна каса WebCheck і кожна каса шлюзу - по одному разу, порти різні$(if ($recorded.Count -gt 0) { ', з уже налаштованим на цьому шлюзі не конфліктують' }) - ok."
        # Порты касс свободны? Сюда доходит только новая установка: уже настроенный этот шлюз (его
        # служба держит свои порты) выше либо ничего не меняет, либо получает отказ.
        $busy = @(Get-BusyListenerPorts $mapping.registers)
        if ($busy.Count -gt 0) {
            Fail ("Так настроить нельзя: порт кассы занят другой программой на этом компьютере, и шлюз на нём не запустится. Сам порт кассы не меняется - на него настроена программа кассы. Освободите порт или укажите другой (`"port`" этой кассы в файле ответов) и запустите настройку ещё раз. Ничего не записано.`n  " + ($busy -join "`n  "))
        }
        # Порт страницы администрирования: занятый порт не даст службе запуститься.
        $adminPort = Select-AdminPort @($registers | ForEach-Object { [int]$_.port })
        if ($adminPort -eq 0) {
            Fail 'Порты 127.0.0.1:8443-8452 для страницы администрирования шлюза заняты другими программами: с такими настройками служба шлюза не запустится. Освободите один из них и запустите настройку ещё раз. Ничего не записано.'
        }

        # Кассиры: из WebCheck программой импорта через шлюз — только для выбранных касс; не выходит — как раньше.
        $cashierMode = 'none'
        $cashierReason = ''
        if (-not $SkipOperator) {
            $cashierMode = 'import'
            $missing = @($registers | Where-Object { $null -eq $_.webcheck } | ForEach-Object { $_.webcheck_fn })
            if ($OperatorInn -or $KeyPath) { $cashierMode = 'ask'; $cashierReason = 'кассир задан параметрами запуска' }
            elseif ($webCheck.problem) { $cashierMode = 'ask'; $cashierReason = 'настройки WebCheck не прочитаны' }
            elseif ($missing.Count -gt 0) { $cashierMode = 'ask'; $cashierReason = "касс $($missing -join ', ') нет в настройках WebCheck" }
            else {
                $why = Get-ImportUnavailable
                if (-not $why) {
                    Write-Host 'Проверка: кого программа импорта возьмёт из WebCheck (во временной папке; ничего не записывается)...'
                    $why = Get-ImportPreview $registers $webCheckDir
                }
                if ($why) { $cashierMode = 'ask'; $cashierReason = $why }
            }
            if ($cashierMode -eq 'ask') {
                Write-Host ''
                Write-Host "Кассиров из WebCheck взять нельзя: $cashierReason." -ForegroundColor Yellow
                Write-Host 'Кассир и ключ - как раньше; пароль ключа спросит шлюз.' -ForegroundColor Yellow
                $first = $true
                foreach ($r in $registers) {
                    if ($first) { $r.cashier = Read-Cashier $r $OperatorInn $OperatorName $KeyPath $WebCheckCashier }
                    else { $r.cashier = Read-Cashier $r '' '' '' '' }
                    $first = $false
                }
            }
        }

        # Лимиты офлайна: из файла ответов (emergency_regime; нет ключа — нет), иначе один вопрос.
        $emergencyRegime = if ($answers) { [bool]$answers.emergency_regime } else { Read-EmergencyRegime }
        # Адреса отчётов разработчику и обновлений: из файла ответов, иначе по умолчанию.
        $site = if ($answers) { $answers.site } else { Get-SiteSettings $null }

        # Одна сводка и одно подтверждение — до того, как что-либо записано.
        $commands = 'prro.exe migrate, admin add-fn --fiscal-mode test'
        if ($cashierMode -eq 'import') { $commands += ', prro-webcheck-import.exe (admin add-operator)' }
        if ($cashierMode -eq 'ask') { $commands += ', admin add-operator' }
        $summary = Get-GatewaySetupSummary $webCheck ([pscustomobject]@{
                source         = $source
                registers      = $registers
                cashier_mode   = $cashierMode
                cashier_reason = $cashierReason
                checks         = @($uniqueness)
                writes         = @($ConfigFile, $SettingsFile, "$(Join-Path $GatewayDir 'var') - базы шлюза ($commands)")
                emergency_regime = $emergencyRegime
                admin_port     = $adminPort
                site           = $site
            })
        Step 'Что будет сделано - проверьте'
        foreach ($line in @($summary)) { Write-Host $line }
        if ($DryRun) {
            Write-Host ''
            Write-Host 'Только просмотр (-DryRun): ничего не записано.' -ForegroundColor Green
            exit 0
        }
        if (-not $Yes) {
            Write-Host ''
            $answer = Read-Host 'Всё верно? Y - записать и продолжить, любой другой ответ - отмена'
            if ($null -eq $answer -or $answer.Trim() -notmatch '^[YyДд]$') {
                Write-Host 'Отменено. Ничего не записано.' -ForegroundColor Yellow
                exit 1
            }
        }

        Step 'Папки и настройки'
        New-Item -ItemType Directory -Force -Path (Join-Path $GatewayDir 'var'), $MirrorDir | Out-Null
        [System.IO.File]::WriteAllText($ConfigFile, (New-GatewayToml $registers $emergencyRegime $adminPort $site), $Utf8)
        $mapping.cashiers = @(Get-PlanCashiers $registers)
        Save-RigMapping $SettingsFile $mapping
        Write-Host "  $ConfigFile"
        Write-Host "  $SettingsFile"

        Step 'База шлюза'
        if ((Invoke-Gateway @('migrate', '--config', 'prro.toml')) -ne 0) { Fail 'Не удалось создать базу шлюза.' }

        foreach ($r in $registers) {
            Step "Касса $($r.gateway_fn) (тестовая)"
            $code = Invoke-Gateway (Get-AddFnArguments $r)
            if ($code -ne 0) { Fail "Не удалось завести кассу $($r.gateway_fn) (код $code)." }
        }

        if ($cashierMode -eq 'none') {
            Write-Host ''
            Write-Host 'Кассир не заведён (-SkipOperator): шлюз запустится, но подписывать ему нечем.'
        }
        foreach ($r in $registers) {
            if ($cashierMode -eq 'none') { break }
            if ($cashierMode -eq 'import') {
                Step "Кассиры кассы $($r.gateway_fn) - из WebCheck (касса $($r.webcheck_fn))"
                Write-Host 'Касири та ключі — з WebCheck (ті самі, що на бойовій касі); паролі на екран не виводяться.'
                $run = Invoke-ImportCaptured $GatewayDir @('--gateway', $GatewayExe, '--config', 'prro.toml', '--fn', $r.gateway_fn,
                    '--webcheck-dir', $webCheckDir, '--webcheck-fn', $r.webcheck_fn)
                foreach ($line in @($run.lines)) { Write-Host "  $line" }
                if ($run.code -eq 0) { continue }
                Write-Host ''
                Write-Host "Кассиров из WebCheck взять не вышло (prro-webcheck-import, код $($run.code)). Кассир кассы $($r.gateway_fn) заводится как раньше: кассир и ключ - здесь, пароль ключа спросит шлюз." -ForegroundColor Yellow
                $r.cashier = Read-Cashier $r '' '' '' ''
                $mapping.cashiers = @(Get-PlanCashiers $registers)
                Save-RigMapping $SettingsFile $mapping
            }
            Add-Cashier $r
        }

        # Согласие на отчёты разработчику (ответ telemetry_consent) — тот же путь, что на странице «Шлюз».
        if ($site.consent -gt 0) {
            Step "Согласие на отчёты разработчику: уровень $($site.consent)"
            $code = Invoke-Gateway @('admin', 'telemetry', '--config', 'prro.toml', '--level', [string]$site.consent)
            if ($code -ne 0) { Write-Host "Согласие не дано (код $code): дайте его на странице «Шлюз» админки." -ForegroundColor Yellow }
        }

        Step 'Готово'
        Write-Host 'Дальше: gateway-start.cmd (шлюз), затем mirror-start.cmd (зеркало).'
        Write-Host 'Чтобы они запускались сами после перезагрузки: autostart-on.cmd.'
        exit 0
    }

    'GatewayInstall' {
        if (-not (Test-Path -LiteralPath $GatewayExe)) { Fail "Немає $GatewayExe — комплект неповний." }
        if (-not $DryRun -and -not (Test-Administrator)) { Fail 'Потрібні права адміністратора: запустіть gateway-install.cmd (він попросить їх сам).' }
        if (Get-GatewayService) { Fail "Службу $ServiceName вже встановлено. Стан - rehearsal-status.cmd." }
        if (-not (Test-GatewayDirOpen)) { Fail-GatewayDirClosed }
        # Тестовый и боевой шлюзы не делят базу: комплект другого режима здесь ничего не меняет.
        $refusal = Get-ModeRefusal $KitMode @(Get-InstalledModes $GatewayDir) $GatewayDir
        if ($refusal) { Fail $refusal }
        $me = if (Test-Administrator) { [Security.Principal.WindowsIdentity]::GetCurrent().User.Value } else { '' }
        $refusal = Get-DataOwnerRefusal @(@($Data, $GatewayDir, $ConfigFile) | ForEach-Object { Get-PathOwner $_ }) $me
        if ($refusal) { Fail $refusal }

        # Настройки уже есть (обновление поверх, снятая служба) — они остаются как есть, до байта.
        $isNew = -not (Test-Path -LiteralPath $ConfigFile)
        if ($isNew) {
            $adminPort = Select-AdminPort @()
            if ($adminPort -eq 0) {
                Fail 'Порти 127.0.0.1:8443-8452 для сторінки налаштувань зайняті іншими програмами: служба шлюзу не запуститься. Звільніть один із них і повторіть. Нічого не записано.'
            }
            $toml = New-GatewayToml @() $false $adminPort (Get-InstallSite) $true $KitMode
            if ($Reports -gt 0 -or $UpdatesByButton) { $FailNote = "`nВибір «Оновлення і звіти» не застосовано: зробіть його на сторінці налаштувань, «Шлюз»." }
        }
        else { $toml = [System.IO.File]::ReadAllText($ConfigFile, $Utf8) }
        $page = Get-AdminPageUrl $toml
        if (-not $isNew) {
            # Шлюз, запущенный в окне, держит базу; занятый порт кассы не даст службе запуститься.
            if ($page -and (Test-AdminPage $page)) { Fail "Шлюз зараз працює у вікні ($page відповідає). Зупиніть його (Ctrl+C у його вікні) і повторіть." }
            if (Test-Path -LiteralPath $SettingsFile) {
                $busy = @(Get-BusyListenerPorts (Get-RigMapping (Read-Settings)).registers)
                if ($busy.Count -gt 0) { Fail ("Службу не встановлено: порт каси зайнятий іншою програмою на цьому комп'ютері. Звільніть порт і повторіть.`n  " + ($busy -join "`n  ")) }
            }
        }
        $server = if ($KitMode -eq 'production') { "БОЙОВИЙ сервер податкової: $ProductionDps" } else { "ТЕСТОВИЙ сервер податкової: $DemoDps" }
        if ($DryRun) {
            Step 'Що було б зроблено (-DryRun, нічого не змінюється)'
            if ($isNew) { Write-Host "Нові налаштування: $ConfigFile (без кас, $server), нові бази в $(Join-Path $GatewayDir 'var')." }
            else { Write-Host "Налаштування і бази вже є, лишаються як є: $ConfigFile" }
            Write-Host "Служба: prro.exe service install --config $ConfigFile --name $ServiceName, потім запуск."
            Write-Host "Сторінка налаштувань: $page"
            if ($isNew) {
                Write-Host "Звіти розробнику: рівень $([Math]::Max(0, $Reports)); оновлення: $(if ($UpdatesByButton) { 'тільки по кнопці' } else { 'самі' })."
                Write-Host "Файл налаштувань буде таким:"
                Write-Host $toml
            }
            elseif ($Reports -ge 0 -or $UpdatesByButton) { Write-Host 'Оновлення і звіти лишаються, як були: шлюз тут уже налаштовано.' }
            exit 0
        }

        # Режим записывается раньше настроек и баз: прерванная установка — тоже установка этого режима.
        $modeFile = Join-Path $GatewayDir 'installed-mode.txt'
        if (-not (Test-Path -LiteralPath $modeFile)) {
            New-Item -ItemType Directory -Force -Path $GatewayDir | Out-Null
            [System.IO.File]::WriteAllText($modeFile, "$KitMode`r`n", $Utf8)
        }
        if ($isNew) {
            Step "Папки, налаштування і бази шлюзу (без кас, $server)"
            New-Item -ItemType Directory -Force -Path (Join-Path $GatewayDir 'var') | Out-Null
            [System.IO.File]::WriteAllText($ConfigFile, $toml, $Utf8)
            Write-Host "  $ConfigFile"
            if ((Invoke-Gateway @('migrate', '--config', 'prro.toml')) -ne 0) { Fail 'Не вдалося створити базу шлюзу.' }
        }
        # Пустые соответствия: остальные действия комплекта читают этот файл (состояние, окно
        # mapping.cmd, ответы 1С) и без него отвечают «запустите gateway-setup.cmd».
        if (-not (Test-Path -LiteralPath $SettingsFile)) {
            [System.IO.File]::WriteAllText($SettingsFile, "{`n  `"registers`": [],`n  `"cashiers`": [],`n  `"pay_forms`": []`n}`n", $Utf8)
            Write-Host "  $SettingsFile"
        }

        $logs = Join-Path $GatewayDir 'logs'
        Install-GatewayService (Get-GatewayDirAclSpec) $logs
        $running = $false
        for ($i = 0; $i -lt 120 -and -not $running; $i++) {
            Start-Sleep -Milliseconds 500
            # Страница выключена в настройках — остаётся то, что служба не остановилась сама.
            $running = if ($page) { Test-AdminPage $page } else { $i -ge 10 -and (Get-GatewayService).Status -eq 'Running' }
        }
        # И если страница не ответила: служба, возможно, работает, а выбор человека уже сделан.
        $problems = @()
        if ($isNew) {
            $problems = @(Set-FirstChoices)
            $FailNote = ''
        }
        elseif ($Reports -ge 0 -or $UpdatesByButton) { Write-Host 'Оновлення і звіти лишаються, як були: шлюз тут уже налаштовано.' }
        $undone = if ($problems.Count -gt 0) { "Не застосовано: $($problems -join '; '). Зробіть це на сторінці налаштувань, «Шлюз»." } else { '' }
        if (-not $running) { Fail "Службу запущено, але сторінка налаштувань $page не відповідає. Журнал шлюзу: $logs $undone" }
        if ($undone) { Fail "Шлюз працює ($page), але вибір при встановленні записано не весь. $undone" }
        if (Test-Path -LiteralPath $StartupEntry) { Write-StartupEntry }

        Step 'Готово'
        Write-Host "Шлюз працює службою Windows ($ServiceName) і запускається разом із Windows."
        if ($page) { Write-Host "Сторінка налаштувань: $page" }
        Write-Host "Журнал шлюзу (читається від адміністратора): $logs"
        Write-Host 'Зняти службу: gateway-service-off.cmd.'
    }

    'GatewayAddRegister' {
        if (-not (Test-Path -LiteralPath $GatewayExe)) { Fail "Нет $GatewayExe — комплект неполный." }
        if (-not (Test-Path -LiteralPath $ConfigFile)) { Fail 'Шлюз ещё не настроен: сначала gateway-setup.cmd.' }
        if (-not (Test-GatewayDirOpen)) { Fail-GatewayDirClosed }
        $settings = Read-Settings
        $mapping = Get-RigMapping $settings
        # Кассу добавляют при остановленном шлюзе: команды заведения берут базу целиком.
        foreach ($r in @($mapping.registers)) {
            $probe = [pscustomobject]@{ port = $r.port; fn_gateway = $r.gateway }
            if (Test-GatewayRunning $probe) {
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
        # Касса из списка WebCheck (тем более боевая) кассой шлюза быть не может.
        $refusals = @(Test-GatewayRegisterNotWebCheck (Get-WebCheckRegisters (Get-WebCheckDir)).registers $GatewayFn)
        if ($refusals.Count -gt 0) { Fail ($refusals -join ' ') }
        # Та же пара уже настроена — ничего не меняется (повторный запуск — не дубль).
        $same = @($mapping.registers | Where-Object { [string]$_.webcheck -eq $WebCheckFn -and [string]$_.gateway -eq $GatewayFn })
        if ($same.Count -gt 0 -and (-not $PSBoundParameters.ContainsKey('Port') -or [int]$same[0].port -eq $Port)) {
            Write-Host "Каса WebCheck $WebCheckFn вже повторюється на касі шлюзу $GatewayFn (порт $($same[0].port)) - нічого не змінюється." -ForegroundColor Green
            exit 0
        }
        # Порт: если не задан явно — следующий за самым большим из занятых.
        if (-not $PSBoundParameters.ContainsKey('Port')) {
            $Port = (@($mapping.registers | ForEach-Object { [int]$_.port }) | Measure-Object -Maximum).Maximum + 1
        }
        $new = [pscustomobject]@{ webcheck = $WebCheckFn; gateway = $GatewayFn; port = $Port }
        $candidate = [pscustomobject]@{
            registers = @($mapping.registers) + $new
            cashiers  = @($mapping.cashiers)
            pay_forms = @($mapping.pay_forms)
        }
        # Те же правила, что у gateway-setup, — против уже настроенного (rig-mapping.ps1).
        $problems = @(Test-RegistersAgainstRecorded @($new) $mapping.registers)
        if ($problems.Count -eq 0) { $problems = @(Test-RigMapping $candidate) }
        if ($problems.Count -gt 0) { Fail ("Так добавить нельзя:`n  " + ($problems -join "`n  ")) }
        # Порт новой кассы свободен? (Шлюз выше проверен остановленным.)
        $busy = @(Get-BusyListenerPorts @($new))
        if ($busy.Count -gt 0) {
            Fail ("Так добавить нельзя: порт кассы занят другой программой на этом компьютере, и шлюз на нём не запустится. Освободите порт или укажите другой (-Port). Ничего не изменено.`n  " + ($busy -join "`n  "))
        }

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
        $code = Invoke-Gateway (@('admin', 'add-fn', '--config', 'prro.toml', '--fn', $GatewayFn, '--tax-number', $TaxNumber, '--fiscal-mode', 'test') + @(Get-TestHeaderArguments))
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
        if (Test-GatewayRunning $settings) { Fail "Шлюз уже работает на порту $($settings.port)." }
        if (-not (Test-GatewayDirOpen)) { Fail-GatewayDirClosed }
        $log = Join-Path $GatewayDir 'serve.log'
        Write-Host "Шлюз работает (касса $($settings.fn_gateway), порт $($settings.port)). Журнал: $log"
        Write-Host 'Остановить - Ctrl+C. Не закрывайте окно крестиком: это жёсткая остановка.'
        Push-Location -LiteralPath $GatewayDir
        try {
            # Через cmd: перенаправление вывода байт в байт, Ctrl+C доходит до шлюза.
            & $env:ComSpec /c "`"$GatewayExe`" serve --config prro.toml >> serve.log 2>&1"
            Write-Host "Шлюз остановлен (код $LASTEXITCODE). Последние строки журнала:"
            Get-Content -LiteralPath $log -Tail 5 -Encoding UTF8 -ErrorAction SilentlyContinue
        }
        finally { Pop-Location }
    }

    'GatewayServiceOn' {
        $settings = Read-Settings
        if (-not (Test-Path -LiteralPath $GatewayExe)) { Fail "Нет $GatewayExe — комплект неполный." }
        if (-not $DryRun -and -not (Test-Administrator)) { Fail 'Нужны права администратора: запустите gateway-service-on.cmd (он попросит их сам).' }
        if (Get-GatewayService) { Fail "Служба $ServiceName уже установлена. Состояние - rehearsal-status.cmd." }
        if (Test-GatewayRunning $settings) { Fail 'Шлюз сейчас работает в окне. Остановите его (Ctrl+C в окне шлюза) и запустите это ещё раз.' }
        # Наш шлюз не работает (выше): занятый порт кассы держит другая программа.
        $busy = @(Get-BusyListenerPorts (Get-RigMapping $settings).registers)
        if ($busy.Count -gt 0) {
            Fail ("Служба не установлена: порт кассы занят другой программой на этом компьютере, и шлюз на нём не запустится. Освободите порт и запустите это ещё раз.`n  " + ($busy -join "`n  "))
        }
        $logs = Join-Path $GatewayDir 'logs'

        # Папка шлюза (база, пароли ключей кассиров, журналы): только SYSTEM и Администраторы.
        $aclSpec = Get-GatewayDirAclSpec
        $aclCommands = @(Get-GatewayDirAclCommands $GatewayDir $aclSpec)
        if ($DryRun) {
            Step 'Что было бы сделано (-DryRun, ничего не меняется)'
            Write-Host "Права на папку шлюза $GatewayDir и всё в ней: наследование выключено, владелец - Администраторы ($($aclSpec.owner_sid)), полный доступ только:"
            foreach ($rule in $aclSpec.rules) { Write-Host "  $($rule.name) ($($rule.sid)): $($rule.rights)" }
            foreach ($arguments in $aclCommands) { Write-Host "  $(Format-IcaclsCommand $arguments)" }
            Write-Host "Служба: prro.exe service install --config $ConfigFile --name $ServiceName, затем запуск."
            Write-Host 'Не трогаются: %ProgramData%\PrroWebCheckTee (запись 1С), rehearsal.settings.json и mirror\ (зеркало от пользователя).'
            exit 0
        }

        Install-GatewayService $aclSpec $logs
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
        Write-Host "Журнал шлюза (по файлу на день, читается от администратора): $logs"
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
        Write-Host 'Служба снята. Базы, настройки и журналы на месте; права на папку шлюза оставлены как есть'
        Write-Host '(полный доступ только у SYSTEM и Администраторов).'
        Write-Host 'Запускать шлюз теперь снова gateway-start.cmd - от администратора: шлюз встановлено службою; консольний запуск — лише від адміністратора.'
    }

    'PrintServiceOn' {
        if (-not (Test-Path -LiteralPath $PrintExe)) { Fail "Нет $PrintExe — комплект неполный." }
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите print-service-on.cmd (он попросит их сам).' }
        $printLog = "$(Join-Path $PrintDir 'logs\print-service.log') (или log_file из настроек)"
        if (-not (Test-Path -LiteralPath $PrintConfigFile)) {
            New-Item -ItemType Directory -Force -Path $PrintDir | Out-Null
            Copy-Item -LiteralPath (Join-Path $Kit 'print-service.toml') -Destination $PrintConfigFile
            Write-Host "Создан файл настроек: $PrintConfigFile. Заполнять его не обязательно."
        }

        $registered = @(Get-WmiObject -Class Win32_Service -Filter "Name='$PrintServiceName'")
        if ($registered.Count -gt 0 -and -not (Test-PrintServiceIsOurs ([string]$registered[0].PathName) $PrintExe $PrintConfigFile)) {
            Fail "Служба $PrintServiceName уже установлена, но не этим комплектом или с другими настройками: $($registered[0].PathName) Снимите её (print-service-off.cmd) и запустите это ещё раз."
        }
        # Прежнее правило - для прежнего порта. Новое, если нужно, добавляется ниже, когда служба ответит.
        # До остановки службы: если правило не удаляется, работающая служба остаётся работать.
        $hadRule = Remove-PrintFirewallRule

        if ($registered.Count -gt 0) {
            Step 'Служба уже установлена: перезапуск с настройками из файла'
            # Что делает служба при остановке - rust/print-service/src/printers.rs, worker и join_workers.
            Write-Host 'Задание, которое печатается прямо сейчас, служба допечатывает (ждёт до 5 секунд, если в настройках нет'
            Write-Host 'другого stop_grace_ms). Задания, которые ждут за ним в очереди, при перезапуске ПРОПАДАЮТ: очередь -'
            Write-Host 'в памяти. Пропавшие - в журнале, слово dropped_at_stop; такой чек напечатайте из программы ещё раз.'
            try { Stop-Service -Name $PrintServiceName }
            catch {
                $lost = if ($hadRule) { ' Правило брандмауэра уже убрано: с других компьютеров печатать нельзя, пока этот скрипт не пройдёт до конца. Запустите его ещё раз.' } else { '' }
                Fail "Не удалось остановить службу печати: $($_.Exception.Message) Она оставлена как есть, со старыми настройками.$lost"
            }
        }
        else {
            Step 'Служба Windows'
            & $PrintExe service install --config $PrintConfigFile --name $PrintServiceName | Out-Host
            if ($LASTEXITCODE -ne 0) { Fail "Не удалось установить службу печати (код $LASTEXITCODE; причина выше). Настройки: $PrintConfigFile" }
        }

        Step 'Запуск'
        # «Запущена» служба сообщает, когда уже слушает свой адрес; не смогла - причина в журнале.
        try { Start-Service -Name $PrintServiceName }
        catch { Fail "Служба печати установлена, но не запустилась: $($_.Exception.Message) Причина - в конце журнала: $printLog." }
        $printUrl = Get-PrintServiceUrl ([System.IO.File]::ReadAllText($PrintConfigFile, $Utf8))
        $about = $null
        for ($i = 0; $i -lt 10 -and -not $about; $i++) {
            try { $about = Invoke-RestMethod -Uri "$printUrl/v2/about" -TimeoutSec 5 } catch { Start-Sleep -Milliseconds 500 }
        }
        if (-not $about) { Fail "Служба печати запущена, но не отвечает: $printUrl/v2/about. Журнал: $printLog." }

        Step 'Кто может печатать'
        $noRule = ''
        $notReached = @()
        if (Test-PrintLoopback $about.listen) {
            Write-Host "Служба слушает $($about.listen): печатать могут только программы этого компьютера."
            if ($hadRule) { Write-Host "Правило брандмауэра Windows «$PrintFirewallRule» больше не нужно и убрано." }
            if ($PublicNetworks) { Write-Host 'Ключ -PublicNetworks ничего не изменил: с этим адресом правило брандмауэра не нужно (listen в настройках).' }
        }
        else {
            $printPort = (Split-PrintListen $about.listen).port
            $said = Invoke-Netsh (Get-PrintFirewallArguments 'add' $PrintExe $printPort ([bool]$PublicNetworks))
            Write-Host "Служба слушает $($about.listen): печатать может ЛЮБАЯ программа, которая достаёт до порта $printPort, пароля нет." -ForegroundColor Yellow
            if ($said.code -eq 0) {
                Write-Host "В брандмауэр Windows добавлено правило «$PrintFirewallRule»: входящие соединения TCP на порт $printPort, только"
                if ($PublicNetworks) {
                    Write-Host "к программе $PrintExe, во ВСЕХ сетях, и в «Общедоступной» (-PublicNetworks)." -ForegroundColor Yellow
                    Write-Host 'Следующий запуск print-service-on.cmd без этого ключа снова оставит только «Частную» и «Доменную».'
                }
                else {
                    Write-Host "к программе $PrintExe, в сетях «Частная» и «Доменная» (в «Общедоступной» - нет)."
                    $notReached = @(Get-PublicNetworkLines @(Get-ConnectedNetworks) (Join-Path $Kit 'print-service-on.cmd'))
                }
                Write-Host "С другого компьютера: http://<адрес этого компьютера>:$printPort/v2/about"
            }
            else { $noRule = "Правило брандмауэра Windows не добавлено (netsh, код $($said.code)): $(($said.lines | Where-Object { $_.Trim() }) -join ' ')" }
        }

        Step 'Готово'
        if ($registered.Count -gt 0) { Write-Host 'Служба печати перезапущена: настройки из файла действуют.' }
        Write-Host "Служба печати работает службой Windows ($PrintServiceName): без окна, запускается вместе с Windows."
        Write-Host "Сборка: $($about.build). Проверить, что она отвечает: откройте в браузере $printUrl/v2/about"
        Write-Host 'Проверочная страница на ваш принтер: готовые команды - README.txt, пункт 7.'
        Write-Host "Настройки: $PrintConfigFile (изменили - запустите print-service-on.cmd ещё раз)."
        Write-Host "Журнал: $printLog"
        Write-Host 'Снять службу: print-service-off.cmd.'
        if ($notReached.Count -gt 0) { Write-Host '' }
        foreach ($line in $notReached) { Write-Host $line -ForegroundColor Yellow }
        if ($noRule) {
            Fail ("$noRule`n" +
                "Что работает: служба запущена, программы ЭТОГО компьютера печатать могут ($printUrl).`n" +
                "Что не работает: с ДРУГИХ компьютеров печатать, скорее всего, нельзя - брандмауэр их не пропустит.`n" +
                'Устраните причину и запустите print-service-on.cmd ещё раз: он добавит правило.')
        }
    }

    'PrintServiceOff' {
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите print-service-off.cmd (он попросит их сам).' }
        if (Get-Service -Name $PrintServiceName -ErrorAction SilentlyContinue) {
            if (-not (Test-Path -LiteralPath $PrintExe)) { Fail "Нет $PrintExe — комплект неполный." }
            Step 'Остановка и снятие службы печати'
            & $PrintExe service uninstall --name $PrintServiceName | Out-Host
            if ($LASTEXITCODE -ne 0) { Fail "Не удалось снять службу печати (код $LASTEXITCODE; причина выше). Она оставлена как есть; ничего не удалено." }
            Write-Host "Служба печати снята. Настройки и журнал на месте: $PrintDir"
        }
        else { Write-Host 'Служба печати и не была установлена.' }
        if (Remove-PrintFirewallRule) { Write-Host "Правило брандмауэра Windows «$PrintFirewallRule» убрано." }
    }

    'AnswerServiceOn' {
        if (-not (Test-Path -LiteralPath $MirrorExe)) { Fail "Нет $MirrorExe — комплект неполный." }
        if (-not $DryRun -and -not (Test-Administrator)) { Fail 'Нужны права администратора: запустите webcheck-answer-service-on.cmd (он попросит их сам).' }
        $mapping = Get-RigMapping (Read-Settings)
        $problems = @(Test-RigMapping $mapping)
        if ($problems.Count -gt 0) { Fail ("Соответствия касс заданы с ошибками — исправьте в окне mapping.cmd:`n  " + ($problems -join "`n  ")) }
        if (Get-Service -Name $AnswerServiceName -ErrorAction SilentlyContinue) {
            Fail "Служба $AnswerServiceName уже установлена. Состояние - webcheck-answer-status.cmd; поставить с новыми соответствиями - сначала webcheck-answer-service-off.cmd."
        }

        Step 'Принтеры'
        $printUrl = Get-PrintServiceUrl $(if (Test-Path -LiteralPath $PrintConfigFile) { [System.IO.File]::ReadAllText($PrintConfigFile, $Utf8) } else { '' })
        $names = @()
        $printAnswers = $true
        try { $names = @((Invoke-RestMethod -Uri "$printUrl/v1/printers" -TimeoutSec 5).printers | ForEach-Object { [string]$_.name }) } catch { $printAnswers = $false }
        $printers = @{}
        if ($names.Count -eq 0) {
            if ($printAnswers) {
                Write-Host "Служба печати на $printUrl работает, но в её настройках не назван ни один принтер, а служба ответов" -ForegroundColor Yellow
                Write-Host "печатает только на принтер по имени оттуда: чеки печататься НЕ БУДУТ. Чтобы печатались, уберите # у" -ForegroundColor Yellow
                Write-Host "одного из примеров в $PrintConfigFile, впишите принтер и запустите print-service-on.cmd." -ForegroundColor Yellow
            }
            else { Write-Host "Служба печати на $printUrl не отвечает: чеки печататься НЕ БУДУТ. Чтобы печатались, сначала print-service-on.cmd." -ForegroundColor Yellow }
            if (-not $Yes -and -not $DryRun) {
                $raw = Read-Host 'Ставить службу ответов без печати? Введите yes'
                if ($null -eq $raw -or $raw.Trim() -ne 'yes') { Fail 'Отменено, ничего не изменено.' }
            }
        }
        foreach ($r in @($mapping.registers)) {
            if ($names.Count -eq 0) { break }
            $name = $names[0]
            if ($names.Count -gt 1) {
                $name = Ask "Принтер кассы $($r.webcheck) (есть: $($names -join ', '); Enter - не печатать)" ('^(' + (@($names | ForEach-Object { [regex]::Escape($_) }) -join '|') + ')?$') 'имя из списка, как написано'
            }
            if ($name) { $printers[$r.webcheck] = $name; Write-Host "  касса $($r.webcheck): принтер «$name»" }
            else { Write-Host "  касса $($r.webcheck): не печатается" }
        }
        $arguments = @(Get-AnswerServiceArguments $AnswerServiceName $mapping $printUrl $printers $CompanionsDir)
        if ($DryRun) {
            Step 'Что было бы сделано (-DryRun, ничего не меняется)'
            Write-Host "  $MirrorExe $($arguments -join ' ')"
            exit 0
        }

        Step 'Служба Windows'
        & $MirrorExe @arguments | Out-Host
        if ($LASTEXITCODE -ne 0) { Fail "Не удалось установить службу ответов (код $LASTEXITCODE; причина выше)." }

        Step 'Запуск'
        try { Start-Service -Name $AnswerServiceName }
        catch { Fail "Служба ответов установлена, но не запустилась: $($_.Exception.Message) Причина - в журнале: $(Join-Path $AnswerDir 'logs')" }
        $service = $null
        for ($i = 0; $i -lt 20; $i++) {
            $service = Get-AnswerServiceState
            if ($service.state) { break }
            Start-Sleep -Milliseconds 500
        }
        if (-not $service.state) { Fail "Служба ответов запущена, но не отвечает на $AnswerUrl. Журнал: $(Join-Path $AnswerDir 'logs')" }

        Step 'Готово'
        foreach ($line in @(Get-AnswerServiceLines $service $AnswerServiceName)) { Write-Host $line }
        Write-Host "Данные и журнал: $AnswerDir. В state.json - чеки, результат которых ещё не известен: пока такие есть, файл не удалять."
        Write-Host 'Читать эту папку может каждый пользователь компьютера (права %ProgramData% по умолчанию). На'
        Write-Host 'компьютере с несколькими пользователями закройте её один раз, от администратора:'
        Write-Host "    icacls `"$AnswerDir`" /inheritance:r /grant:r `"*S-1-5-18:(OI)(CI)F`" `"*S-1-5-32-544:(OI)(CI)F`" /T"
        Write-Host '1С пока работает по-прежнему. Включить ответы шлюза: webcheck-answer-on.cmd.'
        Write-Host 'Снять службу: webcheck-answer-service-off.cmd.'
    }

    'AnswerServiceOff' {
        if (-not (Test-Path -LiteralPath $MirrorExe)) { Fail "Нет $MirrorExe — комплект неполный." }
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите webcheck-answer-service-off.cmd (он попросит их сам).' }
        if (-not (Get-Service -Name $AnswerServiceName -ErrorAction SilentlyContinue)) { Write-Host 'Служба ответов и не была установлена.'; break }
        if ((Get-MachineCondition (Read-WebCheckFacts)).name -eq 'answer') {
            Fail 'Сейчас 1С отвечает шлюз, через эту службу: без неё 1С не ответит никто. Сначала webcheck-answer-off.cmd.'
        }
        foreach ($line in @(Get-AnswerServiceLines (Get-AnswerServiceState) $AnswerServiceName)) { Write-Host $line }
        Step 'Остановка и снятие службы ответов (вызов в работе заканчивается - до 3 минут)'
        & $MirrorExe service uninstall --name $AnswerServiceName --wait-seconds 180 | Out-Host
        if ($LASTEXITCODE -ne 0) { Fail "Не удалось снять службу ответов (код $LASTEXITCODE; причина выше). Она оставлена как есть; ничего не удалено." }
        Write-Host "Служба ответов снята. Её данные и журнал на месте: $AnswerDir"
    }

    'WebCheckAnswerOn' {
        if (-not $DryRun -and -not (Test-Administrator)) { Fail 'Нужны права администратора: запустите webcheck-answer-on.cmd (он попросит их сам).' }
        $mapping = Get-RigMapping (Read-Settings)
        $problems = @(Test-RigMapping $mapping)
        if ($problems.Count -gt 0) { Fail ("Соответствия касс заданы с ошибками — исправьте в окне mapping.cmd:`n  " + ($problems -join "`n  ")) }
        $facts = Read-WebCheckFacts
        Write-Host "Сейчас: $((Get-MachineCondition $facts).line)"

        Step 'Можно ли включать'
        $registers = @()
        foreach ($r in @($mapping.registers)) {
            $status = Get-GatewayStatus ([pscustomobject]@{ port = $r.port; fn_gateway = $r.gateway })
            $registers += [pscustomobject]@{ webcheck = $r.webcheck; gateway = $r.gateway; port = $r.port; answers = [bool]$status }
            Write-Host "  касса 1С $($r.webcheck) -> касса шлюза $($r.gateway): $(if ($status) { "шлюз отвечает, смена $($status.shift_state)" } else { 'шлюз НЕ отвечает' })"
        }
        $plan = Get-AnswerOnPlan $facts
        $refusals = @(Get-AnswerOnRefusals $registers (Get-AnswerServiceState))
        if ($plan.action -eq 'refuse') { $refusals += $plan.why }
        if ($refusals.Count -gt 0) { Fail ("Включать нельзя, ничего не изменено:`n  " + ($refusals -join "`n  ")) }

        Step 'Что будет'
        Write-Host 'Со следующего запуска 1С на вызовы компоненты AddIn.vk_WebCheck отвечает шлюз, не WebCheck.'
        Write-Host 'Каждый чек 1С становится документом кассы шлюза из списка выше. Кассы этого комплекта -' -ForegroundColor Yellow
        Write-Host 'ТЕСТОВЫЕ: пока это включено, продажи 1С в боевую налоговую НЕ попадают.' -ForegroundColor Yellow
        Write-Host 'Файлы и настройки самого WebCheck не трогаются.'
        if ($plan.action -eq 'install_without_webcheck') {
            Write-Host 'WebCheck на этом компьютере не зарегистрирован: наш класс регистрируется под его именем, за ним ничего нет.' -ForegroundColor Yellow
        }
        if ((Test-Path -LiteralPath $StartupEntry) -or @(Get-MirrorProcesses).Count -gt 0) {
            Write-Host 'Зеркало в этом режиме не нужно: закройте его окно; автозапуск - autostart-off.cmd.' -ForegroundColor Yellow
        }
        $arguments = @{ Mode = 'answer'; Url = $AnswerUrl }
        if ($plan.action -eq 'install_without_webcheck') { $arguments['WithoutWebCheck'] = $true }
        if ($DryRun) { $arguments['DryRun'] = $true } else { Confirm-Switch }

        Step 'Переключение'
        Invoke-TeeScript 'install.ps1' $arguments
        if ($DryRun) { exit 0 }
        $condition = Get-MachineCondition (Read-WebCheckFacts)
        if ($condition.name -ne 'answer') { Fail "Переключение не удалось. Сейчас: $($condition.line)" }

        Step 'Готово'
        Write-Host "Теперь: $($condition.line)" -ForegroundColor Green
        Write-Host 'Откройте 1С. Вернуть как было: webcheck-answer-off.cmd. Состояние: webcheck-answer-status.cmd.'
    }

    'WebCheckAnswerOff' {
        if (-not $DryRun -and -not (Test-Administrator)) { Fail 'Нужны права администратора: запустите webcheck-answer-off.cmd (он попросит их сам).' }
        $facts = Read-WebCheckFacts
        Write-Host "Сейчас: $((Get-MachineCondition $facts).line)"
        $plan = Get-AnswerOffPlan $facts
        if ($plan.action -eq 'nothing') { Write-Host 'Выключать нечего, ничего не изменено.'; break }

        Step 'Что будет'
        if ($plan.action -eq 'mode_tee') { Write-Host 'Отвечать 1С снова будет WebCheck, вызовы записывает прослойка - как было до включения.' }
        elseif ($facts.nothing_behind) { Write-Host 'WebCheck на этом компьютере нет: наш класс просто снимается, компоненту 1С больше не создаст.' -ForegroundColor Yellow }
        else { Write-Host 'Наш класс снимается, вход AddIn.vk_WebCheck возвращается WebCheck - как было до включения.' }
        Write-Host 'Файлы и настройки самого WebCheck не трогаются.'
        if ($DryRun) { Write-Host '-DryRun: ничего не изменено.'; exit 0 }
        Confirm-Switch

        Step 'Переключение'
        if ($plan.action -eq 'mode_tee') { Invoke-TeeScript 'mode.ps1' @{ Mode = 'tee' } } else { Invoke-TeeScript 'uninstall.ps1' @{} }
        $condition = Get-MachineCondition (Read-WebCheckFacts)
        if ($condition.name -eq 'answer') { Fail "Переключение не удалось. Сейчас: $($condition.line)" }

        Step 'Готово'
        Write-Host "Теперь: $($condition.line)" -ForegroundColor Green
        $service = Get-AnswerServiceState
        if ($service.installed) {
            foreach ($line in @(Get-AnswerServiceLines $service $AnswerServiceName)) { Write-Host $line }
            Write-Host 'Служба ответов оставлена установленной, 1С её больше не зовёт. Снять её: webcheck-answer-service-off.cmd.'
        }
    }

    'WebCheckAnswerStatus' {
        Write-Host "1С на этом компьютере: $((Get-MachineCondition (Read-WebCheckFacts)).line)"
        $service = Get-AnswerServiceState
        foreach ($line in @(Get-AnswerServiceLines $service $AnswerServiceName)) { Write-Host $line }
        if (-not (Test-Path -LiteralPath $SettingsFile)) { Write-Host 'Соответствий касс ещё нет (gateway-setup.cmd).'; break }
        $registers = @((Get-RigMapping (Read-Settings)).registers)
        Write-Host 'Кассы соответствий и ответ шлюза о каждой:'
        foreach ($r in $registers) {
            $probe = [pscustomobject]@{ port = $r.port; fn_gateway = $r.gateway }
            $status = Get-GatewayStatus $probe
            $said = if ($status) { "режим $($status.node_mode), смена $($status.shift_state)" } elseif (Get-GatewayNotYet $probe) { 'шлюз запускается или обновляется' } else { 'НЕ ОТВЕЧАЕТ' }
            Write-Host "  касса 1С $($r.webcheck) -> касса шлюза $($r.gateway) (порт $($r.port)): $said"
        }
        if ($service.state) { foreach ($line in @(Get-AnswerServiceMismatch $registers $service.state)) { Write-Host $line -ForegroundColor Yellow } }
    }

    'PrintSessionOn' {
        if (-not (Test-Path -LiteralPath $PrintExe)) { Fail "Нет $PrintExe — комплект неполный." }
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите print-session-on.cmd (он попросит их сам).' }
        if (-not (Test-Path -LiteralPath $PrintConfigFile)) {
            New-Item -ItemType Directory -Force -Path $PrintDir | Out-Null
            Copy-Item -LiteralPath (Join-Path $Kit 'print-service.toml') -Destination $PrintConfigFile
        }

        Step 'Запуск при входе в Windows, в сеансе каждого пользователя'
        $command = "`"$PrintExe`" session --config `"$PrintConfigFile`" --base-port $PrintBasePort"
        # Более длинную команду Windows в этом разделе не выполняет.
        if ($command.Length -gt 260) { Fail "Команда длиннее 260 знаков, Windows её не выполнит: $command" }
        $before = Get-PrintSessionCommand
        New-ItemProperty -LiteralPath $PrintRunKey -Name $PrintRunName -Value $command -PropertyType String -Force | Out-Null
        if ($before -and $before -ne $command) { Write-Host "  Было:  $before" }
        Write-Host "  Значение $PrintRunName в HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run:"
        Write-Host "  $command"

        Step 'Готово'
        Write-Host 'При следующем входе любого пользователя в его сеансе запустится служба печати: без окна, до выхода.'
        Write-Host "Порт сеанса N - $PrintBasePort + N (номера сеансов: query session). Программа, отвечающая 1С, должна"
        Write-Host "быть запущена с ключом --print-url-by-session $PrintBasePort."
        Write-Host 'В уже открытых сеансах - новый вход, или выполнить в самом сеансе (Win+R) одну команду:'
        Write-Host "    $command"
        Write-Host 'Где видно: диспетчер задач - «Автозагрузка» (print-service), или regedit - раздел выше.'
        Write-Host "Настройки, одни на все сеансы: $PrintConfigFile (новые читаются при следующем входе)."
        if ([System.IO.File]::ReadAllText($PrintConfigFile, $Utf8) -notmatch '(?m)^\s*\[\[printer\]\]') {
            Write-Host 'В них не назван ни один принтер. Программе, которая сама описывает принтер в запросе, этого и не' -ForegroundColor Yellow
            Write-Host 'нужно (принтер сеанса - "@default"); службе, отвечающей 1С, нужен принтер по имени: уберите # у' -ForegroundColor Yellow
            Write-Host 'примера 4 в этом файле (Блокнот от администратора) и войдите в сеанс заново.' -ForegroundColor Yellow
        }
        Write-Host 'Журнал - у каждого пользователя свой: %LOCALAPPDATA%\print-service\logs\print-service.<номер сеанса>.log (или log_file из настроек).'
        if (Get-Service -Name $PrintServiceName -ErrorAction SilentlyContinue) {
            Write-Host "Служба Windows $PrintServiceName тоже установлена и читает этот же файл настроек: с принтером @default в нём она не запустится." -ForegroundColor Yellow
        }
        Write-Host 'Отменить: print-session-off.cmd.'
    }

    'PrintSessionOff' {
        if (-not (Test-Administrator)) { Fail 'Нужны права администратора: запустите print-session-off.cmd (он попросит их сам).' }
        if ($null -eq (Get-PrintSessionCommand)) { Write-Host 'Запуск службы печати в сеансах и не был включён.' }
        else {
            Remove-ItemProperty -LiteralPath $PrintRunKey -Name $PrintRunName
            Write-Host 'При входе в Windows служба печати больше не запускается. Настройки и журналы на месте.'
        }
        # В сеансе 0 работает служба Windows; её снимает print-service-off.cmd.
        $running = @(Get-Process -Name 'print-service' -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -ne 0 })
        if ($running.Count -gt 0) {
            Write-Host "Ещё работает в сеансах: $(@($running | ForEach-Object { $_.SessionId } | Sort-Object) -join ', '). Принудительно не остановлено: закончит работу с выходом пользователя"
            Write-Host '(или снимите print-service.exe в диспетчере задач; его ещё не напечатанные задания пропадут).'
        }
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
        foreach ($line in @(Get-GatewayDirAccessLines $GatewayDir (Get-DirAccess $GatewayDir) (Get-GatewayDirAclSpec))) { Write-Host $line }
        foreach ($r in @((Get-RigMapping $settings).registers)) {
            Write-Host "Касса WebCheck $($r.webcheck) -> касса шлюза $($r.gateway) (тестовая), порт $($r.port)"
            $probe = [pscustomobject]@{ port = $r.port; fn_gateway = $r.gateway }
            $status = Get-GatewayStatus $probe
            $notYet = if ($status) { $null } else { Get-GatewayNotYet $probe }
            if ($notYet) {
                Write-Host ("  Шлюз: работает, но ещё не обслуживает - " + $(if ($notYet -eq 'GATEWAY_UPDATING') { 'ставит обновление' } else { 'запускается' }) + '. Повторите rehearsal-status.cmd через минуту.')
                continue
            }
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
        $mirror = @(Get-MirrorProcesses)
        Write-Host ("Зеркало: " + $(if ($mirror.Count) { 'работает' } else { 'не запущено (mirror-start.cmd)' }))
        Write-Host ("Автозапуск: " + $(if (Test-Path -LiteralPath $StartupEntry) { 'включён' } else { 'выключен' }))
        if (Test-Path -LiteralPath $JournalFile) {
            Write-Host "Журнал сравнения: $JournalFile ($(@([System.IO.File]::ReadLines($JournalFile)).Count) строк; счётчики - journal.cmd)"
        }
    }
}
