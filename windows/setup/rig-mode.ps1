# Тестовый или боевой комплект — и какой шлюз здесь уже стоит. Общее для rehearsal.ps1
# (GatewayInstall) и установщика (windows/installer/installer.ps1, шаг Check).
#
# Режим комплекта — файл kit-mode.txt рядом со скриптами: одно слово, test или production. Его кладёт
# сборка установщика (windows/installer/build.sh --mode). Файла нет — комплект тестовый: так собраны
# все комплекты репетиции. Перевода из режима в режим нет: у боевого шлюза своя, чистая база.

# Боевой адрес податковой — из её собственного документа (docs/dps_protocol/252407.md:6 и
# «262576_(1).md»:98). В самом шлюзе боевой адрес нарочно не записан (environment_guard.rs).
$ProductionDps = 'https://prro.tax.gov.ua:443'

# Режим из файла: 'test' / 'production'; 'unknown' — в файле что-то другое.
function Read-ModeFile([string]$file) {
    $word = [System.IO.File]::ReadAllText($file).Trim()
    if (@('test', 'production') -ccontains $word) { return $word }
    return 'unknown'
}

function Get-KitMode([string]$kit) {
    $file = Join-Path $kit 'kit-mode.txt'
    if (-not (Test-Path -LiteralPath $file)) { return 'test' }
    return (Read-ModeFile $file)
}

# Режим по адресу податковой в prro.toml ([supervisor.dps] endpoint): тестовый — демо-сервер или этот
# же компьютер, любой другой — боевой (то же правило, что в шлюзе: environment_guard.rs).
# '' — адреса нет.
function Get-TomlMode([string]$toml) {
    $section = [regex]::Match($toml, '(?ms)^\[supervisor\.dps\][ \t]*\r?$(.*?)(?=^\[|\z)').Groups[1].Value
    if ($section -notmatch '(?m)^[ \t]*endpoint[ \t]*=[ \t]*["'']([^"'']*)["'']') { return '' }
    $uri = $null
    if (-not [System.Uri]::TryCreate($Matches[1].Trim(), [System.UriKind]::Absolute, [ref]$uri) -or -not $uri.Host) { return 'unknown' }
    if ($uri.IsLoopback -or ($uri.Host -eq 'cabinet.tax.gov.ua' -and $uri.Port -eq 9443)) { return 'test' }
    return 'production'
}

# Всё, что говорит о режиме шлюза, чьи данные лежат в $gatewayDir: запись первой установки и адрес в
# prro.toml. Пусто — шлюза здесь не было; 'unrecorded' — базы есть, а режим не узнать.
function Get-InstalledModes([string]$gatewayDir) {
    $found = @()
    $record = Join-Path $gatewayDir 'installed-mode.txt'
    if (Test-Path -LiteralPath $record) { $found += Read-ModeFile $record }
    $config = Join-Path $gatewayDir 'prro.toml'
    if (Test-Path -LiteralPath $config) { $found += @(Get-TomlMode ([System.IO.File]::ReadAllText($config)) | Where-Object { $_ }) }
    if ($found.Count -eq 0 -and @(Get-ChildItem -Path (Join-Path $gatewayDir 'var') -Filter '*.sqlite3' -ErrorAction SilentlyContinue).Count -gt 0) { $found += 'unrecorded' }
    return @($found | Select-Object -Unique)
}

# Можно ли ставить комплект $kitMode туда, где найдено $found: '' — да, иначе причина. Ничего не меняет.
function Get-ModeRefusal([string]$kitMode, [string[]]$found, [string]$gatewayDir) {
    if (@('test', 'production') -cnotcontains $kitMode) { return 'Незрозумілий режим комплекту (файл kit-mode.txt): має бути test або production. Нічого не змінено.' }
    foreach ($mode in @($found | Where-Object { $_ -and $_ -ne $kitMode })) {
        # Тестовый комплект поверх баз без настроек — как было всегда; боевой — никогда.
        if ($mode -eq 'unrecorded' -and $kitMode -eq 'test') { continue }
        $said = "Тут уже є дані шлюзу, але з них не зрозуміло, тестовий він чи бойовий. $(if ($kitMode -eq 'production') { 'Бойовий ставиться окремо, на чисту базу.' } else { 'Зверніться до підтримки.' })"
        if ($mode -eq 'test') { $said = 'Тут встановлено тестовий шлюз. Бойовий ставиться окремо, на чисту базу.' }
        if ($mode -eq 'production') { $said = 'Тут встановлено бойовий шлюз. Тестовий ставиться окремо, на чисту базу.' }
        return "$said Нічого не змінено. Дані шлюзу: $gatewayDir"
    }
    return ''
}

# Боевой шлюз не запускается там, где комплект проверяют: на сборочном сервере (CI) или с подменами
# PRRO_RIG_* (они есть только у проверок). Запущенный, он может обратиться к боевой податковой и без
# касс. $names — имена переменных окружения.
function Get-ProductionRunRefusal([string]$kitMode, [string[]]$names) {
    if ($kitMode -ne 'production') { return '' }
    $signs = @($names | Where-Object { $_ -eq 'CI' -or $_ -like 'PRRO_RIG_*' })
    if ($signs.Count -eq 0) { return '' }
    return "Бойовий шлюз не запускають під час перевірок (змінні середовища: $($signs -join ', ')). Нічого не змінено."
}
