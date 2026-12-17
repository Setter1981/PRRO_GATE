# Что настройка шлюза репетиции берёт из WebCheck и из файла ответов разработчика. Только
# функции — ничего не делает при загрузке. Подключается из rehearsal.ps1.
#
# ПРАВИЛО (решение оператора 2026-12-15). В папке WebCheck — %ProgramData%\WebCheck
# (PRRO_WEBCHECK_DIR задаёт другую папку, только для проверки комплекта) — скрипты комплекта
# открывают ТОЛЬКО эти три файла:
#
#     settings.ini    ospus.ini    Logo\ChekFooterSection.ini
#
# Никогда не открывают и не просматривают DB\, Keys\, Lic\, Backup\ и вообще ничего другого в
# этой папке; никогда не читают пароли ключей. В ospus.ini (и в любом из трёх файлов) значение,
# в имени которого есть «pass», отбрасывается при разборе и дальше не передаётся. Держит это
# одна функция — Resolve-WebCheckFile: каждое чтение из папки WebCheck идёт через неё, и любой
# другой путь она отказывает.
#
# Кассиров, их ключи и пароли из базы WebCheck берёт отдельная программа комплекта
# prro-webcheck-import.exe (только для выбранных касс) и заводит их через шлюз (prro.exe admin
# add-operator, пароль — на его стандартный ввод): скрипт передаёт ей путь к папке WebCheck и
# номер кассы и сам из базы ничего не видит. Сам шлюз чужих баз не читает.
#
# Файл ответов gateway-answers.json (рядом со скриптом; в репозиторий не кладётся — образец
# gateway-answers.example.json) — своя сторона шлюза, не WebCheck:
#
#   { "schema_version": 1,
#     "registers": [ { "webcheck_fn": "...",  касса WebCheck, чьи вызовы повторять (выбрана)
#                      "gateway_fn":  "...",  ТЕСТОВАЯ касса шлюза
#                      "tax_number":  "...",  необязательно; по умолчанию — TIN этой кассы в WebCheck
#                      "port":        18080 } ] }   необязательно; по умолчанию 18080, 18081, ...

# Папка WebCheck.
function Get-WebCheckDir {
    if ($env:PRRO_WEBCHECK_DIR) { return $env:PRRO_WEBCHECK_DIR }
    return (Join-Path $env:ProgramData 'WebCheck')
}

# Единственные файлы папки WebCheck, которые можно открыть.
function Get-WebCheckAllowedFiles { return @('settings.ini', 'ospus.ini', 'Logo\ChekFooterSection.ini') }

# Сторож: полный путь к файлу папки WebCheck, если это один из трёх разрешённых; иначе — отказ
# (исключение). Пути вида DB\x, Keys\x, ..\x, Logo\..\Lic\x, абсолютные пути и прочее не проходят.
function Resolve-WebCheckFile([string]$webCheckDir, [string]$name) {
    $refusal = "Отказано: из папки WebCheck комплект читает только settings.ini, ospus.ini и Logo\ChekFooterSection.ini, а не «$name»."
    if ([string]::IsNullOrWhiteSpace($webCheckDir)) { throw 'Папка WebCheck не задана.' }
    if ([string]::IsNullOrWhiteSpace($name)) { throw $refusal }
    try {
        $root = [System.IO.Path]::GetFullPath($webCheckDir)
        $full = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($root, $name))
    }
    catch { throw $refusal }
    foreach ($allowed in Get-WebCheckAllowedFiles) {
        if ($full -ieq [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($root, $allowed))) { return $full }
    }
    throw $refusal
}

# Разобрать INI-файл WebCheck (cp1251; с меткой UTF-8 — как UTF-8): разделы -> ключи -> значения,
# без учёта регистра. Ключи с «pass» в имени отбрасываются. Файл открывается только на чтение и
# не мешает WebCheck писать в него.
function Read-WebCheckIni([string]$webCheckDir, [string]$name) {
    $path = Resolve-WebCheckFile $webCheckDir $name
    $stream = [System.IO.File]::Open($path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
    try {
        $buffer = New-Object System.IO.MemoryStream
        $stream.CopyTo($buffer)
        $bytes = $buffer.ToArray()
    }
    finally { $stream.Dispose() }
    $encoding = [System.Text.Encoding]::GetEncoding(1251)
    $start = 0
    if ($bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF) {
        $encoding = New-Object System.Text.UTF8Encoding $false
        $start = 3
    }
    $text = $encoding.GetString($bytes, $start, $bytes.Length - $start)
    $sections = @{}
    $current = $null
    foreach ($raw in ($text -split "`r`n|`n|`r")) {
        $line = $raw.Trim()
        if (-not $line -or $line.StartsWith(';') -or $line.StartsWith('#')) { continue }
        if ($line -match '^\[(.*)\]$') {
            $section = $Matches[1].Trim()
            if (-not $sections.ContainsKey($section)) { $sections[$section] = @{} }
            $current = $sections[$section]
            continue
        }
        if ($null -eq $current) { continue }
        $eq = $line.IndexOf('=')
        if ($eq -lt 1) { continue }
        $key = $line.Substring(0, $eq).Trim()
        if ($key -match 'pass') { continue }
        $value = $line.Substring($eq + 1).Trim()
        if ($value.Length -ge 2 -and $value.StartsWith('"') -and $value.EndsWith('"')) { $value = $value.Substring(1, $value.Length - 2) }
        # Как Windows: из двух одинаковых ключей раздела действует первый.
        if (-not $current.ContainsKey($key)) { $current[$key] = $value }
    }
    return $sections
}

function Get-IniValue($section, [string]$key) {
    if ($null -ne $section -and $section.ContainsKey($key)) { return [string]$section[$key] }
    return ''
}

# Кассы WebCheck из settings.ini: [Fns] 1=, 2=, ... и при каждой раздел [F1], [F2], ...
# Возвращает { dir, file, problem, registers }; problem — по-русски, если прочитать не вышло.
function Get-WebCheckRegisters([string]$webCheckDir) {
    $result = [pscustomobject]@{ dir = $webCheckDir; file = ''; problem = ''; registers = @() }
    if (-not (Test-Path -LiteralPath $webCheckDir -PathType Container)) {
        $result.problem = "WebCheck на этом компьютере не найден (нет папки $webCheckDir)"
        return $result
    }
    $result.file = Resolve-WebCheckFile $webCheckDir 'settings.ini'
    if (-not (Test-Path -LiteralPath $result.file -PathType Leaf)) {
        $result.problem = "нет файла настроек WebCheck $($result.file)"
        return $result
    }
    try { $ini = Read-WebCheckIni $webCheckDir 'settings.ini' }
    catch {
        $result.problem = "файл настроек WebCheck $($result.file) не читается: $($_.Exception.Message)"
        return $result
    }
    if (-not $ini.ContainsKey('Fns')) {
        $result.problem = "в $($result.file) нет раздела [Fns] (список касс WebCheck)"
        return $result
    }
    $fns = $ini['Fns']
    $registers = @()
    $seen = @{}
    foreach ($index in @($fns.Keys | Where-Object { $_ -match '^\d+$' } | Sort-Object { [int]$_ })) {
        $fn = ([string]$fns[$index]).Trim()
        if ($fn -notmatch '^\d{10}$' -or $seen.ContainsKey($fn)) { continue }
        $seen[$fn] = $true
        $section = $null
        if ($ini.ContainsKey("F$index")) { $section = $ini["F$index"] }
        $mode = Get-IniValue $section 'FiscalMode'
        $registers += [pscustomobject]@{
            index         = [int]$index
            fn            = $fn
            tin           = Get-IniValue $section 'TIN'
            fiscal_mode   = $mode
            # 1 — боевой, 0 — тестовый; не указано или что-то другое — считается боевым.
            production    = ($mode -ne '0')
            printer_width = Get-IniValue $section 'PrinterWidth'
            offline_min   = Get-IniValue $section 'OfflineMin'
            offline_max   = Get-IniValue $section 'OfflineMax'
        }
    }
    if ($registers.Count -eq 0) {
        $result.problem = "в разделе [Fns] файла $($result.file) нет ни одного номера кассы (10 цифр)"
        return $result
    }
    $result.registers = @($registers)
    return $result
}

function Get-WebCheckModeText($register) {
    switch ($register.fiscal_mode) {
        '1' { return 'БОЕВОЙ' }
        '0' { return 'тестовый' }
        default { return 'не указан (считается боевым)' }
    }
}

# Налоговый номер для экрана: только последние 4 цифры.
function Format-TaxNumber([string]$number) {
    $number = ([string]$number).Trim()
    if (-not $number) { return '(не указан)' }
    if ($number.Length -le 4) { return '****' }
    return '****' + $number.Substring($number.Length - 4)
}

# Офлайн-коды кассы WebCheck (OfflineMin / OfflineMax), если их можно записать в шлюз
# (admin add-fn --min-offline-codes / --max-offline-codes: 0 <= мин <= макс <= 2000); иначе $null.
function Get-WebCheckOfflineCodes($register) {
    if ($null -eq $register) { return $null }
    $min = 0
    $max = 0
    if (-not [int]::TryParse([string]$register.offline_min, [ref]$min)) { return $null }
    if (-not [int]::TryParse([string]$register.offline_max, [ref]$max)) { return $null }
    if ($min -lt 0 -or $max -lt $min -or $max -gt 2000) { return $null }
    return [pscustomobject]@{ min = $min; max = $max }
}

function Get-JsonField($object, [string]$name) {
    if ($null -eq $object) { return $null }
    $property = $object.PSObject.Properties[$name]
    if ($null -eq $property) { return $null }
    return $property.Value
}

# Адреса отчётов разработчику и обновлений из файла ответов ($json; $null — файла нет): нет ответа —
# адрес по умолчанию, пустая строка — раздел не пишется. Ключ сборщика (telemetry_enrollment_key) —
# секрет: ни в одном сообщении нет его значения, в отказе — только имя ответа.
function Get-SiteSettings($json) {
    $problems = @()
    $urls = @{}
    foreach ($pair in @(@('telemetry_url', 'https://telemetry.omela.pp.ua'), @('updates_manifest_url', 'https://updates.omela.pp.ua/gateway/windows-x64/manifest.json'))) {
        $value = Get-JsonField $json $pair[0]
        if ($null -eq $value) { $value = $pair[1] }
        if ($value -isnot [string] -or ($value -ne '' -and $value -notmatch '^https://[^/\s"\\@]+(/[^\s"\\]*)?\z')) {
            $problems += "$($pair[0]) — адрес https://... (без пробелов, кавычек и имени пользователя) или пустая строка (тогда раздел не пишется)."
            $value = ''
        }
        $urls[$pair[0]] = [string]$value
    }
    $key = Get-JsonField $json 'telemetry_enrollment_key'
    if ($null -eq $key) { $key = '' }
    if ($key -isnot [string] -or ($key -ne '' -and $key -notmatch '^[A-Za-z0-9_-]+\z')) {
        $problems += 'telemetry_enrollment_key — ключ, выданный сборщиком: только латинские буквы, цифры, «_» и «-» (значение не показывается).'
        $key = ''
    }
    # Согласие на отчёты: 0 (по умолчанию) — настройка его не даёт; 1 / 2 — даёт через prro.exe admin telemetry.
    $consent = Get-JsonField $json 'telemetry_consent'
    if ($null -eq $consent) { $consent = 0 }
    # Целое из JSON — [int] в Windows PowerShell 5.1 и [long] в PowerShell 7; строка, дробь и true/false — не ответ.
    if (($consent -isnot [int] -and $consent -isnot [long]) -or $consent -lt 0 -or $consent -gt 2) {
        $problems += 'telemetry_consent — 0, 1 или 2 (0 — согласие даётся вручную на странице «Шлюз»; 1 — статистика и ошибки; 2 — и расширенная диагностика).'
        $consent = 0
    }
    elseif ($consent -gt 0 -and -not $urls['telemetry_url']) { $problems += 'telemetry_consent 1 или 2 — только с адресом telemetry_url.' }
    return [pscustomobject]@{ telemetry_url = $urls['telemetry_url']; enrollment_key = [string]$key; manifest_url = $urls['updates_manifest_url']; consent = [int]$consent; problems = @($problems) }
}

# Прочитать файл ответов. Возвращает { registers = [{ webcheck_fn, gateway_fn, tax_number, port }],
# problems, emergency_regime, site (Get-SiteSettings) }; пустой список касс — ничего не выбрано.
function Read-GatewayAnswers([string]$path, [int]$basePort = 18080) {
    $problems = @()
    $registers = @()
    $text = ''
    try {
        $text = [System.IO.File]::ReadAllText($path, (New-Object System.Text.UTF8Encoding $false))
        $json = $text | ConvertFrom-Json
    }
    catch {
        # Текст ошибки разбора может повторить кусок файла — а в нём может быть ключ сборщика.
        $why = if ($text.Contains('enrollment_key')) { 'текст ошибки не показывается: в файле есть ключ сборщика' } else { $_.Exception.Message }
        return [pscustomobject]@{ registers = @(); problems = @("файл не читается как JSON: $why"); emergency_regime = $false; site = (Get-SiteSettings $null) }
    }
    if ([string](Get-JsonField $json 'schema_version') -ne '1') { $problems += 'schema_version должен быть 1.' }
    # Наличие списка — по свойству, не по значению: пустой массив из функции превращается в $null.
    $list = @()
    if ($null -eq $json -or $null -eq $json.PSObject.Properties['registers']) {
        $problems += 'нет списка registers (кассы WebCheck, которые повторять, и тестовые кассы шлюза).'
    }
    else { $list = @($json.registers) }
    $row = 0
    foreach ($entry in $list) {
        if ($null -eq $entry) { continue }
        $row++
        $webCheckFn = ([string](Get-JsonField $entry 'webcheck_fn')).Trim()
        $gatewayFn = ([string](Get-JsonField $entry 'gateway_fn')).Trim()
        $taxNumber = ([string](Get-JsonField $entry 'tax_number')).Trim()
        $portValue = Get-JsonField $entry 'port'
        if ($webCheckFn -notmatch '^\d{10}$') { $problems += "registers, строка $($row): webcheck_fn — номер кассы WebCheck, ровно 10 цифр." }
        if ($gatewayFn -notmatch '^\d{10}$') { $problems += "registers, строка $($row): gateway_fn — номер ТЕСТОВОЙ кассы шлюза, ровно 10 цифр." }
        if ($taxNumber -and $taxNumber -notmatch '^\d{8,12}$') { $problems += "registers, строка $($row): tax_number — от 8 до 12 цифр (или не указывать: тогда как в WebCheck)." }
        $port = $basePort + $row - 1
        if ($null -ne $portValue -and [string]$portValue -ne '') {
            if ([string]$portValue -notmatch '^\d{1,5}$' -or [int]$portValue -lt 1 -or [int]$portValue -gt 65535) {
                $problems += "registers, строка $($row): port — число от 1 до 65535."
            }
            else { $port = [int]$portValue }
        }
        $registers += [pscustomobject]@{ webcheck_fn = $webCheckFn; gateway_fn = $gatewayFn; tax_number = $taxNumber; port = $port }
    }
    # Военное или чрезвычайное положение: снять лимиты офлайна 36 ч / 168 ч (true / false; нет
    # ключа — false, лимиты действуют).
    $regime = $false
    $regimeValue = Get-JsonField $json 'emergency_regime'
    if ($null -ne $regimeValue) {
        if ($regimeValue -is [bool]) { $regime = $regimeValue }
        else { $problems += 'emergency_regime — true или false (военное или чрезвычайное положение: снять лимиты офлайна 36 ч / 168 ч).' }
    }
    $site = Get-SiteSettings $json
    $problems += @($site.problems)
    return [pscustomobject]@{ registers = @($registers); problems = @($problems); emergency_regime = $regime; site = $site }
}

# Одна касса настройки: что повторять, где, с каким налоговым номером и офлайн-кодами.
# Налоговый номер не задан — берётся TIN этой кассы в WebCheck.
function New-PlanRegister($webCheck, [string]$webCheckFn, [string]$gatewayFn, [string]$taxNumber, [int]$port) {
    $source = $null
    foreach ($w in @($webCheck.registers)) { if ($w.fn -eq $webCheckFn) { $source = $w } }
    $fromWebCheck = $false
    if (-not $taxNumber -and $null -ne $source -and $source.tin -match '^\d{8,12}$') {
        $taxNumber = $source.tin
        $fromWebCheck = $true
    }
    return [pscustomobject]@{
        webcheck_fn       = $webCheckFn
        gateway_fn        = $gatewayFn
        tax_number        = $taxNumber
        tax_from_webcheck = $fromWebCheck
        port              = $port
        webcheck          = $source
        offline           = Get-WebCheckOfflineCodes $source
        cashier           = $null
        preview           = @()
    }
}

# Касса шлюза — только своя ТЕСТОВАЯ: касса из списка WebCheck (тем более боевая) ею быть не
# может, её вызовы только повторяются. Возвращает отказы (пустой список — можно).
function Test-GatewayRegisterNotWebCheck($webCheckRegisters, [string]$gatewayFn) {
    $problems = @()
    foreach ($w in @($webCheckRegisters)) {
        if ($w.fn -ne $gatewayFn) { continue }
        if ($w.production) {
            $problems += "Касса $gatewayFn — БОЕВАЯ касса WebCheck: её вызовы можно только повторять. Кассой шлюза может быть только своя ТЕСТОВАЯ касса."
        }
        else {
            $problems += "Касса $gatewayFn работает в WebCheck. Кассой шлюза может быть только своя ТЕСТОВАЯ касса, не касса WebCheck."
        }
    }
    return @($problems)
}

# Строка о кассе WebCheck для экрана: номер, режим, налоговый номер (4 цифры), бумага, офлайн-коды.
function Format-WebCheckRegister($w) {
    $line = "касса $($w.fn): режим $(Get-WebCheckModeText $w), налоговый номер $(Format-TaxNumber $w.tin)"
    if ($w.printer_width) { $line += ", ширина бумаги $($w.printer_width)" }
    if ($w.offline_min -or $w.offline_max) { $line += ", офлайн-коды: мин $($w.offline_min), макс $($w.offline_max)" }
    return $line
}

# Строка сводки о лимитах офлайна: сняты ли они на время военного / чрезвычайного положения.
function Get-EmergencyRegimeText([bool]$regime) {
    if ($regime) {
        return 'Военное / чрезвычайное положение: лимиты офлайна 36 ч подряд и 168 ч в месяц СНЯТЫ (emergency_regime = true, Закон 265/95-ВР, разд. II, п. 13). Офлайн-коды остаются обязательными: без кода от ДПС офлайн-чек не выдаётся.'
    }
    return 'Лимиты офлайна 36 ч подряд и 168 ч в месяц действуют (emergency_regime = false).'
}

# Свободен ли сейчас порт на 127.0.0.1: занять его так же, как займёт шлюз, и сразу отпустить.
function Test-LoopbackPortFree([int]$port) {
    $listener = New-Object System.Net.Sockets.TcpListener ([System.Net.IPAddress]::Loopback, $port)
    try { $listener.Start(); return $true }
    catch { return $false }
    finally { try { $listener.Stop() } catch { } }
}

# Порт страницы администрирования: 8443, если он свободен, иначе следующий свободный до 8452,
# не порт кассы ($taken); ни одного — 0. $isFree подменяется только при проверке комплекта.
function Select-AdminPort([int[]]$taken = @(), [scriptblock]$isFree = { param($p) Test-LoopbackPortFree $p }) {
    foreach ($port in 8443..8452) {
        if ($taken -contains $port) { continue }
        if (& $isFree $port) { return $port }
    }
    return 0
}

# Порты касс, которые сейчас заняты другой программой: по строке на порт (порт, касса шлюза,
# касса WebCheck); пустой список — все свободны. rows: [ { webcheck, gateway, port } ]. Порт кассы —
# тот, куда обращается программа кассы, поэтому сам он не переносится (в отличие от порта страницы
# администрирования): занят — отказ. PRRO_RIG_FREE_PORTS (через запятую) — порты, которые считаются
# свободными без проверки; только для проверки комплекта. $isFree подменяется там же.
function Get-BusyListenerPorts($rows, [scriptblock]$isFree = { param($p) Test-LoopbackPortFree $p }) {
    $assumedFree = @("$env:PRRO_RIG_FREE_PORTS" -split ',' | ForEach-Object { $_.Trim() } | Where-Object { $_ })
    if ($assumedFree.Count -gt 0) {
        Write-Host "ВНИМАНИЕ: проверка портов касс ПРОПУЩЕНА для $($assumedFree -join ', ') - задана переменная PRRO_RIG_FREE_PORTS. Она только для проверки самого комплекта; на рабочем компьютере удалите её." -ForegroundColor Yellow
    }
    $busy = @()
    foreach ($r in @($rows)) {
        if ($assumedFree -contains [string]$r.port) { continue }
        if (-not (& $isFree ([int]$r.port))) { $busy += "порт 127.0.0.1:$($r.port) — касса шлюза $($r.gateway) (касса WebCheck $($r.webcheck))" }
    }
    return @($busy)
}

# Сводка перед записью: что прочитано из WebCheck (выбранные и невыбранные кассы), что из файла
# ответов, кто кассиры, что и куда будет записано. Налоговые номера — последними 4 цифрами.
#   $setup: { source, registers (New-PlanRegister), cashier_mode = import | ask | none,
#             cashier_reason, writes }
function Get-GatewaySetupSummary($webCheck, $setup) {
    $lines = @()
    $chosen = @($setup.registers | ForEach-Object { $_.webcheck_fn })
    if ($webCheck.problem) {
        $lines += "Из WebCheck: ничего — $($webCheck.problem)."
    }
    else {
        $lines += "Из WebCheck ($($webCheck.file)):"
        $lines += '  обрані — повторюємо на шлюзі:'
        foreach ($w in @($webCheck.registers | Where-Object { $chosen -contains $_.fn })) { $lines += "    $(Format-WebCheckRegister $w)" }
        $others = @($webCheck.registers | Where-Object { $chosen -notcontains $_.fn })
        if ($others.Count -gt 0) {
            $lines += '  не обрані — не чіпаємо:'
            foreach ($w in $others) { $lines += "    $(Format-WebCheckRegister $w)" }
        }
    }
    $lines += ''
    $lines += "Касса шлюза — $($setup.source):"
    foreach ($r in @($setup.registers)) {
        $taxFrom = if ($r.tax_from_webcheck) { "как у кассы $($r.webcheck_fn) в WebCheck" } else { 'указан для шлюза' }
        $lines += "  касса WebCheck $($r.webcheck_fn) -> ТЕСТОВАЯ касса шлюза $($r.gateway_fn) (демо-сервер ДПС), порт $($r.port), налоговый номер $(Format-TaxNumber $r.tax_number) ($taxFrom)"
        if ($null -eq $r.webcheck -and -not $webCheck.problem) {
            $lines += "    ВНИМАНИЕ: кассы $($r.webcheck_fn) нет в настройках WebCheck — её вызовов в записи не будет."
        }
        if ($r.offline) { $lines += "    офлайн-коды: мин $($r.offline.min), запрос $($r.offline.max) — как у кассы $($r.webcheck_fn) в WebCheck (записывается в шлюз)" }
        else { $lines += '    офлайн-коды: по умолчанию шлюза' }
        if ($null -ne $r.webcheck -and $r.webcheck.printer_width) {
            $lines += "    ширина бумаги $($r.webcheck.printer_width) — для сведения: в шлюзе она задаётся в его окне настроек и здесь не записывается"
        }
    }
    $lines += ''
    $lines += 'Офлайн-коды касса шлюза запрашивает у ДПС сама, пока она онлайн и смена открыта, когда свободных остаётся не больше минимума (auto_replenish_codes = true).'
    if ($null -ne $setup.PSObject.Properties['emergency_regime']) {
        $lines += Get-EmergencyRegimeText ([bool]$setup.emergency_regime)
    }
    if ($null -ne $setup.PSObject.Properties['admin_port']) {
        $lines += ''
        $lines += "Страница администрирования шлюза: http://127.0.0.1:$($setup.admin_port)/ (в браузере на этом компьютере)."
        $lines += 'PIN для первого входа — заводской 2101; страница сразу попросит сменить его на свой.'
    }
    if ($null -ne $setup.PSObject.Properties['site']) {
        $site = $setup.site
        $lines += ''
        if ($site.telemetry_url) {
            $lines += "Отчёты разработчику: адрес $($site.telemetry_url); отчёты уходят только после согласия на странице «Шлюз» админки («Надсилання розробнику»)."
            if ($site.enrollment_key) { $lines += 'Ключ сборщика ([telemetry] enrollment_key): задан (значение не показывается).' }
            else { $lines += 'Ключ сборщика ([telemetry] enrollment_key): не задан — сборщик не примет отчёты этой установки, пока он не записан в prro.toml.' }
            if ($null -ne $site.PSObject.Properties['consent'] -and $site.consent -gt 0) { $lines += "Согласие на отчёты: уровень $($site.consent) — настройка даст его сама (prro.exe admin telemetry, как на странице «Шлюз», с записью в журнал шлюза)." }
        }
        else { $lines += 'Отчёты разработчику: адрес не записывается (telemetry_url пуст) — отправка невозможна.' }
        if ($site.manifest_url) { $lines += "Обновления: адрес $($site.manifest_url); обновления ВЫКЛЮЧЕНЫ (enabled = false), пока их не включат в prro.toml." }
        else { $lines += 'Обновления: адрес не записывается (updates_manifest_url пуст).' }
    }
    $lines += ''
    switch ($setup.cashier_mode) {
        'import' {
            $lines += 'Касири та ключі — з WebCheck (ті самі, що на бойовій касі); паролі на екран не виводяться.'
            foreach ($r in @($setup.registers)) {
                $lines += "  касса шлюза $($r.gateway_fn) <- кассиры кассы $($r.webcheck_fn) в WebCheck (проверка шлюза, ничего не записано):"
                foreach ($p in @($r.preview)) { $lines += "    $p" }
            }
        }
        'ask' {
            $lines += "Кассиры из WebCheck не берутся: $($setup.cashier_reason)."
            $lines += 'Кассир и ключ — как раньше; пароль ключа спросит шлюз после подтверждения:'
            foreach ($r in @($setup.registers)) {
                if ($null -eq $r.cashier) { continue }
                $id = if ($r.cashier.webcheck_id -eq $r.cashier.inn) { 'тот же номер' } else { Format-TaxNumber $r.cashier.webcheck_id }
                $lines += "  касса шлюза $($r.gateway_fn): кассир $($r.cashier.name), РНОКПП $(Format-TaxNumber $r.cashier.inn), ключ $($r.cashier.key_path); в вызовах 1С — $id"
            }
        }
        default { $lines += 'Кассир не заводится (-SkipOperator): подписывать шлюзу будет нечем.' }
    }
    if ($null -ne $setup.PSObject.Properties['checks']) {
        $lines += ''
        foreach ($check in @($setup.checks)) { $lines += $check }
    }
    $lines += ''
    $lines += 'Будет записано:'
    foreach ($w in @($setup.writes)) { $lines += "  $w" }
    return $lines
}
