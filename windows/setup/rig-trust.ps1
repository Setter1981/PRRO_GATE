# Програми комплекту не підписані (підпис коду відкладено), і Windows на комп'ютері магазину може
# їх зупинити. Тут — перевірка перед встановленням і те, що встановлення додає. Тільки функції —
# нічого не робить при завантаженні. Підключається з setup.ps1 (setup.cmd, status.cmd,
# uninstall.cmd).
#
# Перевірка (pre-flight) нічого не змінює і не потребує прав адміністратора — три рядки:
#   Smart App Control  HKLM\SYSTEM\CurrentControlSet\Control\CI\Policy, VerifiedAndReputablePolicyState:
#                      0 вимкнено, 1 увімкнено (встановлення зупиняється до будь-яких змін),
#                      2 оцінка (попередження), немає значення — Windows 10;
#   Defender           Get-MpComputerStatus (може не бути, або працює інший антивірус);
#   Mark of the Web    скільки файлів комплекту мають потік Zone.Identifier («з Інтернету»).
#
# Встановлення (адміністратор): якщо Defender — активний антивірус, до копіювання
# Add-MpPreference -ExclusionPath ТІЛЬКИ для трьох папок комплекту: папки встановлення,
# %ProgramData%\PrroWebCheckRig і %ProgramData%\PrroWebCheckTee; після копіювання — Unblock-File
# на файлах комплекту в папці встановлення. Папок WebCheck не виключаємо; виключень для процесів
# чи розширень не додаємо. Що саме додано — у файлі defender-exclusions.json у папці даних;
# uninstall знімає рівно ці виключення.
#
# Читання (Read-*) викликаються лише з Get-KitReadings; рішення (Get-*Verdict, Get-KitPreflight) і
# дії (Invoke-KitExclusionsInstall / Invoke-KitUnblock / Invoke-KitTrustRemove з підставними
# операціями) — від переданих значень, тож перевіряються без реєстру й без Defender.
# PRRO_KIT_FAKE_READINGS — JSON з підставними показниками ({"sac": 1, "defender": null}) —
# тільки для перевірки самого комплекту.

# ── показники ────────────────────────────────────────────────────────────────

function Read-SmartAppControlState {
    try {
        $value = Get-ItemProperty -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Control\CI\Policy' -Name 'VerifiedAndReputablePolicyState' -ErrorAction Stop
        return [int]$value.VerifiedAndReputablePolicyState
    }
    catch { return $null }
}

function Read-DefenderStatus {
    if (-not (Get-Command -Name 'Get-MpComputerStatus' -ErrorAction SilentlyContinue)) { return $null }
    try { return (Get-MpComputerStatus -ErrorAction Stop) }
    catch { return $null }
}

# Чи має файл потік Zone.Identifier (позначка «завантажено з Інтернету»).
function Test-ZoneIdentifier([string]$path) {
    try { return ($null -ne (Get-Item -LiteralPath $path -Stream 'Zone.Identifier' -ErrorAction Stop)) }
    catch { return $false }
}

function Get-MotwCount([string[]]$paths) {
    $count = 0
    foreach ($path in @($paths)) { if (Test-ZoneIdentifier $path) { $count++ } }
    return $count
}

# Показники Smart App Control і Defender: справжні або (тільки для перевірки комплекту) підставні.
function Get-KitReadings {
    if ($env:PRRO_KIT_FAKE_READINGS) {
        $fake = $env:PRRO_KIT_FAKE_READINGS | ConvertFrom-Json
        $sac = $null
        if ($null -ne $fake.PSObject.Properties['sac'] -and $null -ne $fake.sac) { $sac = [int]$fake.sac }
        $defender = $null
        if ($null -ne $fake.PSObject.Properties['defender']) { $defender = $fake.defender }
        return [pscustomobject]@{ sac = $sac; defender = $defender }
    }
    return [pscustomobject]@{ sac = (Read-SmartAppControlState); defender = (Read-DefenderStatus) }
}

# ── рішення ──────────────────────────────────────────────────────────────────

function Get-SacVerdict($state) {
    if ($null -eq $state) { return [pscustomobject]@{ level = 'ok'; line = 'Smart App Control: немає (Windows 10) — ok' } }
    switch ([int]$state) {
        0 { return [pscustomobject]@{ level = 'ok'; line = 'Smart App Control: вимкнено — ok' } }
        1 { return [pscustomobject]@{ level = 'stop'; line = 'Smart App Control увімкнено — непідписані програми комплекту Windows не запустить. Встановлення зупинено, нічого не змінено.' } }
        2 { return [pscustomobject]@{ level = 'warn'; line = 'Smart App Control: режим оцінки — УВАГА: Windows може сама його увімкнути, і тоді непідписані програми комплекту не запустяться.' } }
        default { return [pscustomobject]@{ level = 'warn'; line = "Smart App Control: невідомий стан ($state) — УВАГА: непідписані програми комплекту можуть не запуститися." } }
    }
}

function Get-StatusField($status, [string]$name) {
    if ($null -eq $status) { return $null }
    $property = $status.PSObject.Properties[$name]
    if ($null -eq $property) { return $null }
    return $property.Value
}

# Defender — активний антивірус, якщо він відповідає, увімкнений і не в пасивному режимі (у
# пасивному режимі працює інший антивірус).
function Get-DefenderVerdict($status) {
    $other = 'Defender: інший антивірус або Defender недоступний — виключення не додаємо'
    if ($null -eq $status) { return [pscustomobject]@{ active = $false; line = $other } }
    $mode = [string](Get-StatusField $status 'AMRunningMode')
    $enabled = Get-StatusField $status 'AntivirusEnabled'
    if (($mode -and $mode -ne 'Normal') -or $enabled -eq $false) {
        $how = if ($mode) { " (режим: $mode)" } else { '' }
        return [pscustomobject]@{ active = $false; line = "$other$how" }
    }
    $realtime = if ((Get-StatusField $status 'RealTimeProtectionEnabled') -eq $true) { 'увімкнено' } else { 'вимкнено' }
    return [pscustomobject]@{ active = $true; line = "Defender: активний, захист у реальному часі $realtime — під час встановлення додаємо виключення для папок комплекту" }
}

function Get-MotwVerdict([int]$count, [int]$total) {
    if ($count -le 0) { return [pscustomobject]@{ line = 'Позначка «з Інтернету» (Zone.Identifier): немає — ok' } }
    return [pscustomobject]@{ line = "Позначка «з Інтернету» (Zone.Identifier): $count з $total файлів комплекту — під час встановлення знімаємо (Unblock-File)" }
}

# Три рядки перевірки і що з них випливає: stop — зупинитися до будь-яких змін.
function Get-KitPreflight($sacState, $defenderStatus, [int]$motwCount, [int]$fileCount) {
    $sac = Get-SacVerdict $sacState
    $defender = Get-DefenderVerdict $defenderStatus
    $motw = Get-MotwVerdict $motwCount $fileCount
    return [pscustomobject]@{
        stop            = ($sac.level -eq 'stop')
        warn            = ($sac.level -eq 'warn')
        defender_active = $defender.active
        motw_count      = $motwCount
        lines           = @($sac.line, $defender.line, $motw.line)
    }
}

# ── виключення ───────────────────────────────────────────────────────────────

function Get-NormalPath([string]$path) { return ([System.IO.Path]::GetFullPath($path)).TrimEnd('\') }

# Папку можна виключити, лише якщо це не корінь диска, не загальна папка Windows і не WebCheck.
function Test-SafeExclusionFolder([string]$path) {
    if ([string]::IsNullOrWhiteSpace($path)) { return $false }
    try { $full = Get-NormalPath $path } catch { return $false }
    if ($full -match '^[A-Za-z]:$' -or $full -match '^\\\\[^\\]+\\[^\\]+$' -or $full.Contains('*') -or $full.Contains('?')) { return $false }
    $broad = @($env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:ProgramW6432, $env:ProgramData, $env:windir, $env:SystemRoot,
        $env:USERPROFILE, $env:PUBLIC, $env:TEMP, $env:TMP, $env:APPDATA, $env:LOCALAPPDATA) | Where-Object { $_ }
    foreach ($b in $broad) { if ($full -ieq (Get-NormalPath $b)) { return $false } }
    foreach ($base in @($env:ProgramData, $env:ProgramFiles, ${env:ProgramFiles(x86)}, $env:ProgramW6432) | Where-Object { $_ }) {
        $webCheck = Get-NormalPath (Join-Path $base 'WebCheck')
        if ($full -ieq $webCheck -or $full.StartsWith($webCheck + '\', [System.StringComparison]::OrdinalIgnoreCase)) { return $false }
    }
    return $true
}

# Папки комплекту для виключення: папка встановлення і дві папки даних. Більше нічого.
function Get-KitExclusionFolders([string]$installDir, [string]$rigData, [string]$teeData) {
    return @(@($installDir, $rigData, $teeData) | Where-Object { $_ } | ForEach-Object { Get-NormalPath $_ } | Select-Object -Unique)
}

function Read-ExclusionRecord([string]$recordFile) {
    if (-not (Test-Path -LiteralPath $recordFile)) { return @() }
    try {
        $record = [System.IO.File]::ReadAllText($recordFile, (New-Object System.Text.UTF8Encoding $false)) | ConvertFrom-Json
        return @($record.exclusion_paths | Where-Object { $_ } | ForEach-Object { [string]$_ })
    }
    catch { return @() }
}

function Write-ExclusionRecord([string]$recordFile, [string[]]$paths) {
    $directory = Split-Path -Parent $recordFile
    if ($directory) { New-Item -ItemType Directory -Force -Path $directory | Out-Null }
    $record = [ordered]@{
        schema_version  = 1
        written_by      = 'setup.ps1 (PrroWebCheckRig)'
        written_at      = (Get-Date).ToString('yyyy-MM-ddTHH:mm:sszzz')
        note            = 'Defender exclusions this kit added; uninstall.cmd removes exactly these.'
        exclusion_paths = @($paths)
    }
    [System.IO.File]::WriteAllText($recordFile, ($record | ConvertTo-Json -Depth 3), (New-Object System.Text.UTF8Encoding $false))
}

# Справжні операції; у перевірках комплекту підставляються свої.
function Get-DefenderOps {
    return [pscustomobject]@{
        Unblock         = { param($path) Unblock-File -LiteralPath $path -ErrorAction Stop }
        GetExclusions   = { @((Get-MpPreference -ErrorAction Stop).ExclusionPath | Where-Object { $_ }) }
        AddExclusion    = { param($path) Add-MpPreference -ExclusionPath $path -ErrorAction Stop }
        RemoveExclusion = { param($path) Remove-MpPreference -ExclusionPath $path -ErrorAction Stop }
    }
}

function Test-PathIn([string]$path, $list) {
    foreach ($item in @($list)) { if ($item -and ((Get-NormalPath ([string]$item)) -ieq (Get-NormalPath $path))) { return $true } }
    return $false
}

# Під час встановлення (до копіювання): додати виключення, якщо Defender активний, і записати, що
# додано. Виключення, які вже були і додані не нами, не чіпаємо й не записуємо. Невдача —
# попередження, встановлення йде далі. При stop нічого не робиться.
function Invoke-KitExclusionsInstall($preflight, [string[]]$folders, [string]$recordFile, $ops) {
    $result = [pscustomobject]@{ done = $false; added = @(); kept = @(); warnings = @() }
    if ($preflight.stop) { return $result }
    $recorded = @(Read-ExclusionRecord $recordFile)
    if ($preflight.defender_active) {
        $existing = @()
        try { $existing = @(& $ops.GetExclusions) } catch { $existing = @() }
        foreach ($folder in @($folders)) {
            if (-not (Test-SafeExclusionFolder $folder)) {
                $result.warnings += "Папку $folder не виключаємо: це корінь диска, загальна папка Windows або WebCheck."
                continue
            }
            if (Test-PathIn $folder $existing) {
                if (Test-PathIn $folder $recorded) { $result.kept += $folder }
                continue
            }
            try {
                & $ops.AddExclusion $folder
                $result.added += $folder
            }
            catch {
                $result.warnings += "Не вдалося додати виключення Defender для $($folder): $($_.Exception.Message). Можливо, Defender керується політикою — встановлення продовжується."
            }
        }
        if ($result.added.Count -gt 0) {
            $after = @()
            try { $after = @(& $ops.GetExclusions) } catch { $after = @() }
            foreach ($folder in $result.added) {
                if (-not (Test-PathIn $folder $after)) {
                    $result.warnings += "Виключення для $folder прийнято, але Defender його не показує — можливо, діє політика."
                }
            }
        }
    }
    $all = @(@($recorded) + @($result.added) | Where-Object { $_ } | Select-Object -Unique)
    if ($all.Count -gt 0) { Write-ExclusionRecord $recordFile $all }
    $result.done = $true
    return $result
}

# Під час встановлення (після копіювання): зняти позначку «з Інтернету» з файлів комплекту в
# папці встановлення. При stop нічого не робиться.
function Invoke-KitUnblock($preflight, [string[]]$files, $ops) {
    $result = [pscustomobject]@{ unblocked = 0; warnings = @() }
    if ($preflight.stop) { return $result }
    foreach ($file in @($files)) {
        if (-not (Test-ZoneIdentifier $file)) { continue }
        try {
            & $ops.Unblock $file
            $result.unblocked++
        }
        catch { $result.warnings += "Не вдалося зняти позначку з $($file): $($_.Exception.Message)" }
    }
    return $result
}

# Виключення, які показує Defender, або $null, якщо не показує (немає прав адміністратора — тоді
# Defender відповідає «N/A: ...», — або Defender недоступний).
function Get-CurrentExclusions($ops) {
    try { $current = @(& $ops.GetExclusions) } catch { return $null }
    if (@($current | Where-Object { [string]$_ -like 'N/A*' }).Count -gt 0) { return $null }
    return $current
}

# Під час видалення: зняти рівно ті виключення, що записані. Те, що зняти не вдалося, лишається
# у записі.
function Invoke-KitTrustRemove([string]$recordFile, $ops) {
    $result = [pscustomobject]@{ removed = @(); failed = @(); warnings = @() }
    foreach ($path in @(Read-ExclusionRecord $recordFile)) {
        try {
            & $ops.RemoveExclusion $path
            $result.removed += $path
        }
        catch {
            $result.failed += $path
            $result.warnings += "Не вдалося зняти виключення Defender для $($path): $($_.Exception.Message)"
        }
    }
    if ($result.failed.Count -gt 0) { Write-ExclusionRecord $recordFile $result.failed }
    elseif (Test-Path -LiteralPath $recordFile) { Remove-Item -LiteralPath $recordFile -Force }
    return $result
}

# Рядки для status.cmd: три рядки перевірки і виключення, додані комплектом.
#   $current — виключення, які показує Defender, або $null (не показує без прав адміністратора).
function Get-KitTrustStatusLines($preflight, [string]$recordFile, $current) {
    $lines = @($preflight.lines)
    $recorded = @(Read-ExclusionRecord $recordFile)
    if ($recorded.Count -eq 0) {
        $lines += 'Виключення Defender, додані комплектом: немає.'
        return $lines
    }
    $lines += "Виключення Defender, додані комплектом ($recordFile):"
    foreach ($path in $recorded) {
        $state = if ($null -eq $current) { 'Defender не показує виключень (без прав адміністратора або недоступний)' } elseif (Test-PathIn $path $current) { 'є в Defender' } else { 'у Defender його НЕМАЄ' }
        $lines += "  $path — $state"
    }
    return $lines
}

# ── правила брандмауера ──────────────────────────────────────────────────────
#
# Коли каса відповідає на запити з мережі, шлюз сам додає в брандмауер Windows правило
# «PRRO Gateway <порт>» (rust/prro/src/runtime/ingress/firewall.rs). Під час видалення вони
# знімаються — рівно з такими іменами. Підписи у виводі netsh залежать від мови Windows, тому ім'я
# шукається за самим значенням. Правило служби друку («PrroPrintService») сюди не підходить.

function Get-GatewayRuleNames([string[]]$lines) {
    return @(@($lines) | ForEach-Object { if ($_ -cmatch ':\s*(PRRO Gateway \d{1,5})\s*$') { $Matches[1] } } | Select-Object -Unique)
}

# Справжні операції; у перевірках комплекту підставляються свої. Код 1 від show — правил немає.
function Get-FirewallOps {
    $netsh = Join-Path $env:SystemRoot 'System32\netsh.exe'
    return [pscustomobject]@{
        List   = { @(& $netsh advfirewall firewall show rule name=all | ForEach-Object { "$_" }) }.GetNewClosure()
        Delete = { param($name) [void]@(& $netsh advfirewall firewall delete rule "name=$name"); $LASTEXITCODE }.GetNewClosure()
    }
}

# Невдача — попередження, видалення йде далі.
function Invoke-GatewayRulesRemove($ops) {
    $result = [pscustomobject]@{ removed = @(); warnings = @() }
    try { $names = @(Get-GatewayRuleNames @(& $ops.List)) }
    catch {
        $result.warnings += "Не вдалося переглянути правила брандмауера Windows: $($_.Exception.Message)"
        return $result
    }
    foreach ($name in $names) {
        try { $code = & $ops.Delete $name } catch { $code = $_.Exception.Message }
        if ($code -eq 0) { $result.removed += $name }
        else { $result.warnings += "Не вдалося зняти правило брандмауера «$name» ($code). Команда від імені адміністратора: netsh advfirewall firewall delete rule name=`"$name`"" }
    }
    return $result
}

# ── права на папку шлюза ─────────────────────────────────────────────────────
#
# %ProgramData%\PrroWebCheckRig\gateway — база шлюза, защищённое хранилище с паролями ключей
# кассиров, журналы. По умолчанию она наследует права ProgramData, и читать её может любой
# пользователь компьютера. Когда шлюз ставится службой (gateway-service-on.cmd; служба работает
# как LocalSystem), папка и всё в ней закрываются: наследование выключено, полный доступ только у
# SYSTEM (S-1-5-18) и локальной группы Администраторы (S-1-5-32-544), владелец — Администраторы.
# SID-ы, а не имена: имена групп на русской или украинской Windows другие.
#
# Не трогаются: %ProgramData%\PrroWebCheckTee (туда пишет 1С, обычный пользователь) и
# остальное в %ProgramData%\PrroWebCheckRig — rehearsal.settings.json и mirror\ (зеркало
# работает от вошедшего пользователя: читает настройки и запись прослойки, пишет mirror\, со
# шлюзом говорит по HTTP; в gateway\ ему ничего не нужно).
#
# Описание прав — чистая функция (Get-GatewayDirAclSpec), из него — команды icacls
# (Get-GatewayDirAclCommands); применяет их тонкая Set-GatewayDirAcl.

function Get-GatewayDirAclSpec {
    return [pscustomobject]@{
        owner_sid = 'S-1-5-32-544'
        protected = $true
        rules     = @(
            [pscustomobject]@{ sid = 'S-1-5-18'; name = 'SYSTEM'; rights = 'FullControl'; type = 'Allow'; inheritance = 'ContainerInherit, ObjectInherit' }
            [pscustomobject]@{ sid = 'S-1-5-32-544'; name = 'Администраторы'; rights = 'FullControl'; type = 'Allow'; inheritance = 'ContainerInherit, ObjectInherit' }
        )
    }
}

# Команды icacls (аргументы), по порядку: владелец — Администраторы (у владельца всегда есть
# право менять права, поэтому первым); у всего внутри — только унаследованные права (снять
# чьи-то явные); у самой папки — без наследования, только правила описания, наследуемые вниз.
function Get-GatewayDirAclCommands([string]$dir, $spec) {
    $grants = @($spec.rules | ForEach-Object { "*$($_.sid):(OI)(CI)F" })
    return @(
        , @($dir, '/setowner', "*$($spec.owner_sid)", '/T', '/C', '/Q')
        , @($dir, '/reset', '/T', '/C', '/Q')
        , (@($dir, '/inheritance:r', '/grant:r') + $grants + @('/C', '/Q'))
    )
}

function Format-IcaclsCommand([string[]]$arguments) {
    return 'icacls ' + ((@($arguments) | ForEach-Object { if ($_ -match '\s') { "`"$_`"" } else { $_ } }) -join ' ')
}

# Применить: вернуть список неудач (пустой — всё применено).
function Set-GatewayDirAcl([string]$dir, $spec) {
    # Вывод icacls в stderr — не исключение (Windows PowerShell 5.1 превращает его в ошибку).
    $ErrorActionPreference = 'Continue'
    $failures = @()
    foreach ($arguments in @(Get-GatewayDirAclCommands $dir $spec)) {
        $output = @(& icacls.exe @arguments 2>&1 | ForEach-Object { "$_" })
        if ($LASTEXITCODE -ne 0) { $failures += "$(Format-IcaclsCommand $arguments): код $LASTEXITCODE $($output -join ' ')" }
    }
    return @($failures)
}

# Кто имеет доступ к папке (настоящая папка): { exists, readable, protected, owner_sid, entries }.
function Get-DirAccess([string]$dir) {
    $result = [pscustomobject]@{ exists = $false; readable = $false; protected = $false; owner_sid = ''; entries = @() }
    if (-not (Test-Path -LiteralPath $dir -PathType Container)) { return $result }
    $result.exists = $true
    try { $acl = Get-Acl -LiteralPath $dir -ErrorAction Stop }
    catch { return $result }
    $result.readable = $true
    $result.protected = $acl.AreAccessRulesProtected
    try { $result.owner_sid = [string]$acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value } catch { $result.owner_sid = '' }
    $entries = @()
    foreach ($rule in $acl.GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier])) {
        $name = $rule.IdentityReference.Value
        try { $name = $rule.IdentityReference.Translate([System.Security.Principal.NTAccount]).Value } catch { }
        $entries += [pscustomobject]@{
            sid         = $rule.IdentityReference.Value
            name        = $name
            rights      = [string]$rule.FileSystemRights
            type        = [string]$rule.AccessControlType
            inherited   = [bool]$rule.IsInherited
            inheritance = [string]$rule.InheritanceFlags
        }
    }
    $result.entries = @($entries)
    return $result
}

# Совпадают ли права папки с описанием: защищена от наследования, только правила описания.
function Test-DirAccessMatchesSpec($access, $spec) {
    if (-not $access.readable -or -not $access.protected) { return $false }
    $expected = @($spec.rules | ForEach-Object { "$($_.sid)|$($_.rights)|$($_.type)|False|$($_.inheritance)" } | Sort-Object)
    $actual = @($access.entries | ForEach-Object { "$($_.sid)|$($_.rights)|$($_.type)|$($_.inherited)|$($_.inheritance)" } | Sort-Object)
    return (($expected -join ';') -eq ($actual -join ';'))
}

# Где лежит программа, которую будет запускать система (служба) или сеанс каждого пользователя:
# только в Program Files, где менять файлы может лишь администратор. '' — место годится.
function Get-ProgramFolders { return @(@($env:ProgramFiles, $env:ProgramW6432, ${env:ProgramFiles(x86)}) | Where-Object { $_ } | Select-Object -Unique) }

function Get-KitPlaceRefusal([string]$folder, [string[]]$programFolders) {
    $full = Get-NormalPath $folder
    foreach ($place in $programFolders) {
        if ($full.StartsWith((Get-NormalPath $place) + '\', [System.StringComparison]::OrdinalIgnoreCase)) { return '' }
    }
    return "Програма лежить не в Program Files: $folder. Її запускатиме система або сеанс кожного користувача, тож змінити її файли не повинен могти ніхто, крім адміністратора. Спершу встановіть комплект (setup.cmd), потім запустіть це з установленої папки. Нічого не змінено."
}

# Владелец папки или файла: { path, exists, sid, name }; sid '' — не прочитался.
function Get-PathOwner([string]$path) {
    $result = [pscustomobject]@{ path = $path; exists = (Test-Path -LiteralPath $path); sid = ''; name = '?' }
    if (-not $result.exists) { return $result }
    try {
        $sid = (Get-Acl -LiteralPath $path -ErrorAction Stop).GetOwner([System.Security.Principal.SecurityIdentifier])
        $result.sid = [string]$sid.Value
        $result.name = $result.sid
        $result.name = [string]$sid.Translate([System.Security.Principal.NTAccount]).Value
    }
    catch { }
    return $result
}

# Папку данных в ProgramData может заранее создать любой пользователь, со своим prro.toml внутри.
# Поэтому то, что уже есть, принимается только от SYSTEM, Администраторов и того администратора,
# который ставит сейчас ($installerSid: владелец того, что создал он сам, — не всегда группа).
function Get-DataOwnerRefusal($owners, [string]$installerSid) {
    $trusted = @(@('S-1-5-18', 'S-1-5-32-544', $installerSid) | Where-Object { $_ })
    $foreign = @(@($owners) | Where-Object { $_.exists -and $trusted -notcontains $_.sid })
    if ($foreign.Count -eq 0) { return '' }
    $list = @($foreign | ForEach-Object { "$($_.path): власник $($_.name)" }) -join "`n  "
    $commands = @($foreign | ForEach-Object { "icacls `"$($_.path)`" /setowner *S-1-5-32-544" }) -join "`n  "
    return "Дані шлюзу вже є, але створив їх не адміністратор:`n  $list`nВласник може підмінити налаштування і бази. Якщо це ваш шлюз, перевірте prro.toml і віддайте їх адміністраторам (у вікні адміністратора), потім повторіть:`n  $commands`nЯкщо папка вам невідома, перейменуйте її. Нічого не змінено."
}

# Строки для состояния: кто имеет доступ к папке шлюза.
function Get-GatewayDirAccessLines([string]$dir, $access, $spec) {
    if (-not $access.exists) { return @("Папка шлюза $($dir): ещё не создана (gateway-setup.cmd).") }
    if (-not $access.readable) {
        return @("Папка шлюза $($dir): права не видно без прав администратора — для этого пользователя папка закрыта (шлюз служба: только SYSTEM и Администраторы).")
    }
    $lines = @()
    if (Test-DirAccessMatchesSpec $access $spec) {
        $lines += "Папка шлюза $($dir): закрыта — полный доступ только у SYSTEM и Администраторов."
    }
    else {
        $how = if ($access.protected) { 'наследование выключено' } else { 'права наследуются от ProgramData' }
        $lines += "Папка шлюза $($dir): доступ ($how; закрывается при установке шлюза службой — gateway-service-on.cmd):"
    }
    foreach ($e in @($access.entries)) {
        $inherited = if ($e.inherited) { ', унаследовано' } else { '' }
        $lines += "  $($e.name) ($($e.sid)): $($e.rights), $($e.type)$inherited"
    }
    return $lines
}
