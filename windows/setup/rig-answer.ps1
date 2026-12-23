# Шлюз отвечает 1С вместо WebCheck: в каком из трёх состояний этот компьютер, можно ли включать,
# что делать при включении и выключении, что показать. Подключается из rehearsal.ps1.
#
# Только функции — ничего не делает при загрузке. Всё, кроме Read-WebCheckFacts (читает реестр),
# решает по переданным данным и ничего не трогает: так это и проверяется
# (tests/answer-mode-tests.ps1).
#
# Три состояния компьютера:
#   webcheck  WebCheck сам: нашего на входах 1С ничего нет
#   tee       отвечает WebCheck, прослойка записывает вызовы
#   answer    отвечает шлюз (через службу ответов), WebCheck не участвует
# и два, в которых 1С не ответит никто: none (нет ни WebCheck, ни нашего) и broken.

# Четыре входа 1С в WebCheck и наш класс на каждом — как в скриптах прослойки (install.ps1).
$AnswerEntries = @(
    @{ ProgId = 'WebCheck.ClassFiscal';       OurClsid = '{7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013}' },
    @{ ProgId = 'AddIn.vk_WebCheck';          OurClsid = '{C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14}' },
    @{ ProgId = 'WebCheckServer.ClassFiscal'; OurClsid = '{BC537C5E-6C47-4F49-9F0D-CDC1F78B3BC1}' },
    @{ ProgId = 'AddIn.vk_WebCheckServer';    OurClsid = '{3B462E66-CAAE-4886-9587-579FA15C31AF}' }
)

# Что записано в реестре: { classes: ProgID -> CLSID ('' — не зарегистрирован), mode, url,
# installed_for, nothing_behind }. Только чтение; значение — из первого вида реестра, где оно есть,
# как читает его сам класс.
function Read-WebCheckFacts {
    $classes = @{}
    foreach ($entry in $AnswerEntries) { $classes[$entry.ProgId] = '' }
    $settings = @{ AddInMode = ''; AnswerUrl = ''; InstalledFor = ''; AddInNothingBehind = '' }
    $viewNames = if ([Environment]::Is64BitOperatingSystem) { @('Registry64', 'Registry32') } else { @('Registry32') }
    foreach ($view in $viewNames) {
        $hklm = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, $view)
        try {
            foreach ($entry in $AnswerEntries) {
                $key = $hklm.OpenSubKey("SOFTWARE\Classes\$($entry.ProgId)\CLSID")
                if ($null -ne $key) {
                    try { if (-not $classes[$entry.ProgId]) { $classes[$entry.ProgId] = [string]$key.GetValue('') } } finally { $key.Close() }
                }
            }
            $key = $hklm.OpenSubKey('SOFTWARE\PrroWebCheckTee')
            if ($null -ne $key) {
                try {
                    foreach ($name in @($settings.Keys)) { if (-not $settings[$name]) { $settings[$name] = [string]$key.GetValue($name) } }
                }
                finally { $key.Close() }
            }
        }
        finally { $hklm.Close() }
    }
    return New-WebCheckFacts $classes $settings['AddInMode'] $settings['AnswerUrl'] $settings['InstalledFor'] ($settings['AddInNothingBehind'] -eq '1')
}

function New-WebCheckFacts($classes, [string]$mode = '', [string]$url = '', [string]$installedFor = '', [bool]$nothingBehind = $false) {
    return [pscustomobject]@{
        classes = $classes; mode = $mode.Trim().ToLowerInvariant(); url = $url.Trim()
        installed_for = $installedFor; nothing_behind = $nothingBehind
    }
}

# Наш ли класс на входе: 'ours', 'other' (WebCheck) или 'none' (вход не зарегистрирован).
function Get-EntryOwner($facts, [string]$progId) {
    $current = [string]$facts.classes[$progId]
    if (-not $current) { return 'none' }
    $ours = @($AnswerEntries | Where-Object { $_.ProgId -eq $progId })[0].OurClsid
    if ($current -ieq $ours) { return 'ours' }
    return 'other'
}

# Состояние компьютера: { name: webcheck | tee | answer | none | broken; line — одной строкой }.
function Get-MachineCondition($facts) {
    $owners = @{}
    foreach ($entry in $AnswerEntries) { $owners[$entry.ProgId] = Get-EntryOwner $facts $entry.ProgId }
    $name = ''; $line = ''
    if ($owners['AddIn.vk_WebCheck'] -eq 'ours') {
        if ($facts.mode -eq 'answer') {
            $url = if ($facts.url) { $facts.url } else { 'http://127.0.0.1:18090' }
            $name = 'answer'; $line = "ОТВЕЧАЕТ ШЛЮЗ (режим answer, через $url). WebCheck в продажах не участвует."
            if ($facts.nothing_behind) { $line += ' WebCheck на этом компьютере нет.' }
        }
        elseif ($facts.nothing_behind) {
            $name = 'broken'; $line = "НЕИСПРАВНО: WebCheck на этом компьютере нет, а режим — «$($facts.mode)»: 1С не ответит никто. Запустите webcheck-answer-on.cmd или webcheck-answer-off.cmd."
        }
        elseif ($facts.mode -eq '' -or $facts.mode -eq 'tee') {
            $name = 'tee'; $line = 'ОТВЕЧАЕТ WebCheck, прослойка записывает вызовы (режим tee).'
        }
        else {
            $name = 'broken'; $line = "НЕИСПРАВНО: режим «$($facts.mode)» неизвестен, 1С не сможет создать компоненту. Запустите webcheck-answer-on.cmd или webcheck-answer-off.cmd."
        }
    }
    elseif (@($owners.Values | Where-Object { $_ -eq 'ours' }).Count -gt 0) {
        $name = 'tee'; $line = 'ОТВЕЧАЕТ WebCheck, прослойка записывает вызовы (режим tee; вход подключаемого оборудования AddIn.vk_WebCheck — не наш).'
    }
    elseif (@($owners.Values | Where-Object { $_ -eq 'other' }).Count -gt 0) {
        $name = 'webcheck'; $line = 'ОТВЕЧАЕТ WebCheck, нашего на входах 1С ничего нет.'
        if ($facts.mode -eq 'answer') { $line += ' (Режим answer записан, но вход снова у WebCheck: его могла вернуть установка или обновление WebCheck.)' }
    }
    else {
        $name = 'none'; $line = 'Не зарегистрировано ничего: ни WebCheck, ни нашего. 1С компоненту не создаст.'
    }
    return [pscustomobject]@{ name = $name; line = $line }
}

# Как включить: { action: install | install_without_webcheck | refuse; why }. install.ps1 -Mode answer
# годится и поверх прослойки, и повторно (в том числе после замены DLL).
function Get-AnswerOnPlan($facts) {
    $addIn = Get-EntryOwner $facts 'AddIn.vk_WebCheck'
    if ($addIn -eq 'other') { return [pscustomobject]@{ action = 'install'; why = '' } }
    if ($addIn -eq 'ours') {
        $action = if ($facts.nothing_behind) { 'install_without_webcheck' } else { 'install' }
        return [pscustomobject]@{ action = $action; why = '' }
    }
    $others = @($AnswerEntries | Where-Object { (Get-EntryOwner $facts $_.ProgId) -ne 'none' } | ForEach-Object { $_.ProgId })
    if ($others.Count -gt 0) {
        return [pscustomobject]@{ action = 'refuse'; why = "WebCheck на этом компьютере есть ($($others -join ', ')), но его компонента для подключаемого оборудования AddIn.vk_WebCheck не зарегистрирована: 1С через неё и не работает." }
    }
    return [pscustomobject]@{ action = 'install_without_webcheck'; why = '' }
}

# Как выключить: { action: mode_tee | uninstall | nothing }. Прослойка, которая была до включения,
# остаётся прослойкой; где её не было — наш класс снимается, вход возвращается WebCheck (а если
# WebCheck на компьютере нет — просто исчезает).
function Get-AnswerOffPlan($facts) {
    $condition = (Get-MachineCondition $facts).name
    $onlyForAnswer = $facts.installed_for -eq 'answer' -or $facts.nothing_behind
    if ($condition -eq 'answer' -or $condition -eq 'broken') {
        return [pscustomobject]@{ action = $(if ($onlyForAnswer) { 'uninstall' } else { 'mode_tee' }) }
    }
    return [pscustomobject]@{ action = 'nothing' }
}

# Почему включать нельзя; пустой список — можно.
#   registers  строки соответствий с полем answers — ответил ли шлюз на GET /v1/status/<касса>
#   service    { installed, running, state (ответ GET /v1/addin/state или $null) }
function Get-AnswerOnRefusals($registers, $service) {
    $refusals = @()
    foreach ($r in @($registers)) {
        if (-not $r.answers) { $refusals += "Шлюз не отвечает о кассе $($r.gateway) (http://127.0.0.1:$($r.port)/v1/status/$($r.gateway)): запустите шлюз и посмотрите rehearsal-status.cmd." }
    }
    if (-not $service.installed) {
        $refusals += 'Служба ответов не установлена: сначала webcheck-answer-service-on.cmd.'
    }
    elseif ($null -eq $service.state) {
        $refusals += "Служба ответов $(if ($service.running) { 'запущена, но не отвечает' } else { 'установлена, но не работает' }): причина — в её журнале (папка logs)."
    }
    else { $refusals += @(Get-AnswerServiceMismatch $registers $service.state) }
    return @($refusals)
}

# Те ли кассы у службы, что в соответствиях комплекта: установлена она со своими параметрами, а
# соответствия с тех пор могли измениться.
function Get-AnswerServiceMismatch($registers, $state) {
    $key = { param($webcheck, $gateway, $address) "$webcheck -> $gateway ($(([string]$address).TrimEnd('/')))" }
    $expected = @($registers | ForEach-Object { & $key $_.webcheck $_.gateway "http://127.0.0.1:$($_.port)" } | Sort-Object)
    $actual = @(Get-Field $state 'registers' | ForEach-Object { & $key $_.register $_.gateway_register $_.gateway } | Sort-Object)
    if (($expected -join '; ') -eq ($actual -join '; ')) { return @() }
    return @("Служба ответов установлена с другими кассами: $($actual -join '; '). В соответствиях комплекта: $($expected -join '; '). Переустановите её: webcheck-answer-service-off.cmd, затем webcheck-answer-service-on.cmd.")
}

# Поле ответа, которого может и не быть (другая сборка): пустой список, а не ошибка.
function Get-Field($object, [string]$name) {
    if ($null -eq $object -or $null -eq $object.PSObject.Properties[$name]) { return @() }
    return @($object.$name | Where-Object { $null -ne $_ })
}

# Что показать о службе ответов: без содержимого чеков, без кассира.
function Get-AnswerServiceLines($service, [string]$serviceName) {
    if (-not $service.installed) { return @('Служба ответов: не установлена (webcheck-answer-service-on.cmd).') }
    $lines = @("Служба ответов ($serviceName): $(if ($service.running) { 'работает' } else { 'НЕ РАБОТАЕТ' }).")
    if ($null -eq $service.state) {
        if ($service.running) { $lines += '  На запрос состояния не отвечает.' }
        return $lines
    }
    foreach ($r in @(Get-Field $service.state 'registers')) {
        $printer = if ($r.printer) { "принтер «$($r.printer)»" } else { 'чеки не печатаются' }
        $lines += "  Касса 1С $($r.register) -> касса шлюза $($r.gateway_register), $printer"
    }
    $pending = @(Get-Field $service.state 'pending')
    $orphans = @(Get-Field $service.state 'orphans')
    $lines += "  Документов без известного результата: $($pending.Count); документов, о которых 1С не знает: $($orphans.Count)."
    if ($pending.Count + $orphans.Count -gt 0) {
        $lines += '    ТРЕБУЕТ ВНИМАНИЯ: prro-webcheck-mirror.exe answer-pending list (что делать — webcheck-replacement.txt в папке комплекта).'
    }
    $notPrinted = @(Get-Field $service.state 'not_printed' | Sort-Object { [string]$_.at })
    if ($notPrinted.Count -gt 0) {
        $last = $notPrinted[$notPrinted.Count - 1]
        $lines += "  НЕ НАПЕЧАТАНО документов: $($notPrinted.Count); последний: касса $($last.register), $($last.at), причина $($last.code)."
    }
    else { $lines += '  Все документы напечатаны (или печать не включена).' }
    return $lines
}

# Адрес службы печати из её настроек (строка listen); по умолчанию — её обычный.
function Get-PrintServiceUrl([string]$toml) {
    foreach ($line in ($toml -split "`r?`n")) {
        if ($line -match '^\s*listen\s*=\s*"([^"]+)"') { return "http://$($Matches[1])" }
        if ($line -match '^\s*\[') { break }
    }
    return 'http://127.0.0.1:9120'
}

# Параметры установки службы ответов. printers: касса 1С -> имя принтера; пусто — без печати.
function Get-AnswerServiceArguments([string]$serviceName, $mapping, [string]$printUrl, $printers, [string]$heartbeatDir) {
    $arguments = @('service', 'install', '--answer', '--name', $serviceName, '--')
    $arguments += Get-MirrorMapArguments $mapping
    $mapped = @(@($mapping.registers) | Where-Object { $printers.ContainsKey($_.webcheck) })
    if ($mapped.Count -gt 0) {
        $arguments += @('--print-url', $printUrl)
        foreach ($r in $mapped) { $arguments += @('--printer-map', "$($r.webcheck)=$($printers[$r.webcheck])") }
    }
    $arguments += @('--heartbeat-dir', $heartbeatDir)
    return @($arguments)
}
