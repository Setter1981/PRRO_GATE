# Соответствия параллельного прогона: какая касса WebCheck повторяется на какой тестовой кассе
# шлюза, какой кассир и какая форма оплаты чему соответствуют. Только функции — ничего не
# делает при загрузке. Подключается из rehearsal.ps1 и из окна настройки (mapping.ps1).
#
# Хранится в rehearsal.settings.json, рядом с прежними полями (они остаются — это первая
# касса и первый кассир, чтобы старые версии комплекта читали тот же файл):
#
#   registers: [ { webcheck, gateway, port } ]   касса WebCheck -> тестовая касса шлюза и её порт
#   cashiers:  [ { webcheck, gateway } ]         номер кассира в вызовах 1С -> РНОКПП кассира шлюза
#   pay_forms: [ { webcheck, gateway } ]         номер формы оплаты WebCheck -> номер формы шлюза

# Соответствия из настроек; без списков — из прежних одиночных полей.
function Get-RigMapping($settings) {
    $names = @()
    if ($settings) { $names = @($settings.PSObject.Properties | ForEach-Object { $_.Name }) }
    $has = { param($name) $names -contains $name }

    $registers = @()
    if ((& $has 'registers') -and $settings.registers) {
        foreach ($r in @($settings.registers)) {
            $registers += [pscustomobject]@{ webcheck = [string]$r.webcheck; gateway = [string]$r.gateway; port = [int]$r.port }
        }
    }
    elseif ((& $has 'fn_webcheck') -and $settings.fn_webcheck) {
        $registers += [pscustomobject]@{
            webcheck = [string]$settings.fn_webcheck; gateway = [string]$settings.fn_gateway; port = [int]$settings.port
        }
    }

    $cashiers = @()
    if ((& $has 'cashiers') -and $settings.cashiers) {
        foreach ($c in @($settings.cashiers)) {
            $cashiers += [pscustomobject]@{ webcheck = [string]$c.webcheck; gateway = [string]$c.gateway }
        }
    }
    elseif ((& $has 'cashier_webcheck') -and $settings.cashier_webcheck -and $settings.cashier_gateway) {
        $cashiers += [pscustomobject]@{ webcheck = [string]$settings.cashier_webcheck; gateway = [string]$settings.cashier_gateway }
    }

    $payForms = @()
    if ((& $has 'pay_forms') -and $settings.pay_forms) {
        foreach ($p in @($settings.pay_forms)) {
            $payForms += [pscustomobject]@{ webcheck = [int]$p.webcheck; gateway = [int]$p.gateway }
        }
    }

    return [pscustomobject]@{ registers = @($registers); cashiers = @($cashiers); pay_forms = @($payForms) }
}

# Каждая касса — один раз на одном шлюзе. rows: [ { webcheck, gateway, port } ]. Возвращает
# отказы (по-украински, с номерами); пустой список — всё в порядке. Те же правила — в
# gateway-setup (файл ответов и выбор), gateway-add-register и окне mapping.cmd при сохранении.
function Test-RegisterUniqueness($rows) {
    $rows = @($rows)
    $errors = @()
    # 1. Одна касса WebCheck — один раз.
    foreach ($group in @($rows | Group-Object { [string]$_.webcheck } | Where-Object { $_.Count -gt 1 })) {
        $errors += "каса WebCheck $($group.Name) вказана двічі."
    }
    foreach ($group in @($rows | Group-Object { [string]$_.gateway } | Where-Object { $_.Count -gt 1 })) {
        $webChecks = @($group.Group | ForEach-Object { [string]$_.webcheck } | Select-Object -Unique)
        if ($webChecks.Count -ge 2) {
            # 2. Две кассы WebCheck на одну кассу шлюза: их документы смешались бы в одной цепочке и смене.
            $how = if ($webChecks.Count -eq 2) { 'дві каси' } else { 'кілька кас' }
            $errors += "$how WebCheck ($($webChecks -join ', ')) на одну касу шлюзу $($group.Name): їхні документи змішалися б в одному ланцюжку й одній зміні."
        }
        else {
            # 3. Касса шлюза указана дважды иначе (та же строка ещё раз).
            $errors += "каса шлюзу $($group.Name) вказана двічі."
        }
    }
    # 4. Порт — у одной кассы шлюза.
    foreach ($group in @($rows | Group-Object { [string]$_.port } | Where-Object { $_.Count -gt 1 })) {
        $gateways = @($group.Group | ForEach-Object { [string]$_.gateway } | Select-Object -Unique)
        if ($gateways.Count -ge 2) {
            $errors += "порт $($group.Name) вказано для кількох кас шлюзу ($($gateways -join ', ')): у кожної каси шлюзу свій порт."
        }
    }
    return @($errors)
}

# Против того, что уже настроено на этом шлюзе (rehearsal.settings.json): касса шлюза, которая уже
# повторяет одну кассу WebCheck, не может повторять другую. Возвращает отказы (по-украински).
function Test-RegistersAgainstRecorded($rows, $recorded) {
    $errors = @()
    foreach ($r in @($rows)) {
        foreach ($old in @($recorded)) {
            if ([string]$old.gateway -eq [string]$r.gateway -and [string]$old.webcheck -ne [string]$r.webcheck) {
                $errors += "каса шлюзу $($r.gateway) вже налаштована на цьому шлюзі для каси WebCheck $($old.webcheck), а тут — для каси WebCheck $($r.webcheck)."
            }
        }
    }
    return @($errors)
}

# Те же ли это кассы, что уже записаны (касса WebCheck, касса шлюза, порт), без учёта порядка.
function Test-SameRegisters($rows, $recorded) {
    $key = { param($r) "$([string]$r.webcheck)|$([string]$r.gateway)|$([int]$r.port)" }
    $a = @(@($rows) | ForEach-Object { & $key $_ } | Sort-Object)
    $b = @(@($recorded) | ForEach-Object { & $key $_ } | Sort-Object)
    return ($a.Count -gt 0 -and ($a -join ';') -eq ($b -join ';'))
}

# Что не так с соответствиями: список строк для человека; пустой — всё в порядке.
function Test-RigMapping($mapping) {
    $errors = @()
    if (@($mapping.registers).Count -eq 0) { $errors += 'Не задано ни одной кассы.' }
    $row = 0
    foreach ($r in @($mapping.registers)) {
        $row++
        if ($r.webcheck -notmatch '^\d{10}$') { $errors += "Кассы, строка $($row): номер кассы WebCheck — ровно 10 цифр." }
        if ($r.gateway -notmatch '^\d{10}$') { $errors += "Кассы, строка $($row): номер тестовой кассы шлюза — ровно 10 цифр." }
        if ($r.port -lt 1 -or $r.port -gt 65535) { $errors += "Кассы, строка $($row): порт — число от 1 до 65535." }
    }
    $errors += @(Test-RegisterUniqueness $mapping.registers | ForEach-Object { "Каси: $_" })
    $seen = @{}; $row = 0
    foreach ($c in @($mapping.cashiers)) {
        $row++
        if ($c.webcheck -notmatch '^\d+$') { $errors += "Кассиры, строка $($row): номер кассира в 1С — только цифры." }
        if ($c.gateway -notmatch '^\d{10}$') { $errors += "Кассиры, строка $($row): РНОКПП кассира шлюза — ровно 10 цифр." }
        if ($seen.ContainsKey($c.webcheck)) { $errors += "Кассиры: кассир $($c.webcheck) указан дважды." }
        $seen[$c.webcheck] = $true
    }
    $seen = @{}; $row = 0
    foreach ($p in @($mapping.pay_forms)) {
        $row++
        if ($p.webcheck -lt 1 -or $p.webcheck -gt 99) { $errors += "Формы оплаты, строка $($row): номер формы WebCheck — от 1 до 99." }
        if ($p.gateway -lt 1 -or $p.gateway -gt 99) { $errors += "Формы оплаты, строка $($row): номер формы шлюза — от 1 до 99." }
        if ($seen.ContainsKey($p.webcheck)) { $errors += "Формы оплаты: форма WebCheck $($p.webcheck) указана дважды." }
        $seen[$p.webcheck] = $true
    }
    return @($errors)
}

# Как зеркалу назвать форму оплаты шлюза с этим номером: 1 — наличные, 2..4 — три постоянные
# безналичные, дальше — по номеру.
function Get-GatewayPayType([int]$form) {
    switch ($form) {
        1 { return 'CASH' }
        2 { return 'CASHLESS_1' }
        3 { return 'CASHLESS_2' }
        4 { return 'CASHLESS_3' }
        default { return "FORM:$form" }
    }
}

# Параметры зеркала из соответствий: адрес шлюза первой кассы, остальные кассы — своим адресом.
function Get-MirrorMapArguments($mapping) {
    $registers = @($mapping.registers)
    $arguments = @('--gateway', "http://127.0.0.1:$($registers[0].port)")
    foreach ($r in $registers) {
        $arguments += @('--fn-map', "$($r.webcheck)=$($r.gateway)")
        if ($r.port -ne $registers[0].port) {
            $arguments += @('--gateway-map', "$($r.gateway)=http://127.0.0.1:$($r.port)")
        }
    }
    foreach ($c in @($mapping.cashiers)) { $arguments += @('--cashier-map', "$($c.webcheck)=$($c.gateway)") }
    foreach ($p in @($mapping.pay_forms)) { $arguments += @('--pay-map', "$($p.webcheck)=$(Get-GatewayPayType $p.gateway)") }
    return @($arguments)
}

# Записать соответствия в файл настроек, не трогая остальные его поля.
function Save-RigMapping([string]$settingsFile, $mapping) {
    $utf8 = New-Object System.Text.UTF8Encoding $false
    $settings = [ordered]@{}
    if (Test-Path -LiteralPath $settingsFile) {
        $old = [System.IO.File]::ReadAllText($settingsFile, $utf8) | ConvertFrom-Json
        foreach ($property in $old.PSObject.Properties) { $settings[$property.Name] = $property.Value }
    }
    $registers = @($mapping.registers)
    $cashiers = @($mapping.cashiers)
    # Прежние одиночные поля — первая касса и первый кассир.
    $settings['fn_webcheck'] = $registers[0].webcheck
    $settings['fn_gateway'] = $registers[0].gateway
    $settings['port'] = [int]$registers[0].port
    if ($cashiers.Count -gt 0) {
        $settings['cashier_webcheck'] = $cashiers[0].webcheck
        $settings['cashier_gateway'] = $cashiers[0].gateway
    }
    $settings['registers'] = @($registers | ForEach-Object { [ordered]@{ webcheck = $_.webcheck; gateway = $_.gateway; port = [int]$_.port } })
    $settings['cashiers'] = @($cashiers | ForEach-Object { [ordered]@{ webcheck = $_.webcheck; gateway = $_.gateway } })
    $settings['pay_forms'] = @(@($mapping.pay_forms) | ForEach-Object { [ordered]@{ webcheck = [int]$_.webcheck; gateway = [int]$_.gateway } })
    $directory = Split-Path -Parent $settingsFile
    if ($directory) { New-Item -ItemType Directory -Force -Path $directory | Out-Null }
    [System.IO.File]::WriteAllText($settingsFile, ($settings | ConvertTo-Json -Depth 5), $utf8)
}

# Что встречается в записи прослойки: номера касс, кассиров и форм оплаты из вызовов 1С.
# Читает только эти три вида значений; содержимое чеков не разбирает и никуда не выводит.
function Find-SpoolValues([string]$spoolDir) {
    $registers = @{}; $cashiers = @{}; $payForms = @{}
    if (Test-Path -LiteralPath $spoolDir) {
        $quote = '\\?["'']'
        foreach ($file in Get-ChildItem -LiteralPath $spoolDir -Filter 'calls-*.jsonl' -File) {
            foreach ($line in [System.IO.File]::ReadLines($file.FullName)) {
                foreach ($m in [regex]::Matches($line, "(?i)\bfn\s*=\s*$quote(\d{10})$quote")) { $registers[$m.Groups[1].Value] = $true }
                foreach ($m in [regex]::Matches($line, "(?i)\boperatorid\s*=\s*$quote(\d+)$quote")) { $cashiers[$m.Groups[1].Value] = $true }
                foreach ($m in [regex]::Matches($line, "(?i)<payment\b[^>]*?\bid\s*=\s*$quote(\d{1,2})$quote[^>]*?\bsum\s*=\s*$quote([^""'\\]*)")) {
                    # 1С перечисляет все формы, неиспользованные — с нулевой суммой.
                    if ($m.Groups[2].Value -notmatch '^\s*0*([.,]0*)?\s*$') { $payForms[[int]$m.Groups[1].Value] = $true }
                }
            }
        }
    }
    return [pscustomobject]@{
        registers = @($registers.Keys | Sort-Object)
        cashiers  = @($cashiers.Keys | Sort-Object)
        pay_forms = @($payForms.Keys | Sort-Object)
    }
}
