<#
.SYNOPSIS
  Установка комплекта параллельного прогона: прослойка для 1С (запись вызовов в WebCheck)
  и зеркало (перевод записанных вызовов в команды шлюза).

.DESCRIPTION
  Что делает, по порядку, и останавливается на первой же ошибке:
    0. Проверка Windows, ничего не меняя и без прав администратора (rig-trust.ps1): Smart App
       Control (включён — установка останавливается до любых изменений), Defender, пометка
       «из Интернета» на файлах комплекта. Программы комплекта не подписаны.
    1. Проверяет, что 1С закрыта.
    2. Проверяет DLL прослойки, ничего не меняя (smoke.ps1).
    3. Если Defender — действующий антивирус: исключения Defender только для папок комплекта
       (папка установки, %ProgramData%\PrroWebCheckRig, %ProgramData%\PrroWebCheckTee),
       записанные в %ProgramData%\PrroWebCheckRig\defender-exclusions.json. Копирует комплект в
       постоянную папку (по умолчанию %ProgramFiles%\PrroWebCheckRig) — регистрация прослойки
       ссылается на DLL там, где она лежит — и снимает с файлов там пометку «из Интернета».
    4. Запускает install.ps1 прослойки: запоминает настоящие классы WebCheck и переключает
       на прослойку входы WebCheck.ClassFiscal, AddIn.vk_WebCheck и, если они есть на этом
       ПК, WebCheckServer.ClassFiscal, AddIn.vk_WebCheckServer.
    5. Показывает состояние (status.ps1).

  WebCheck продолжает работать как раньше: прослойка передаёт ему каждый вызов без изменений
  и только дописывает строку в файл записи %ProgramData%\PrroWebCheckTee\spool.

  С -FilesOnly (setup-files-only.cmd) шаги 4 и 5 не выполняются: комплект только копируется, входы
  WebCheck остаются как есть. Так — на компьютере без WebCheck и там, где 1С сразу переводится на
  ответы шлюза (webcheck-answer-on.cmd), без прослойки.

  Откат — uninstall.cmd (setup.ps1 -Uninstall: uninstall.ps1 прослойки, затем ровно те
  исключения Defender, что записаны при установке, и, если шлюз уже не служба, его правила
  брандмауэра Windows «PRRO Gateway <порт>»).

  Запускать от администратора; setup.cmd делает это сам.

.PARAMETER DryRun
  Только посмотреть: ничего не копировать и не менять. Права администратора не нужны.

.PARAMETER FilesOnly
  setup-files-only.cmd: положить комплект в постоянную папку и не ставить прослойку.

.PARAMETER InstallDir
  Куда положить комплект. По умолчанию %ProgramFiles%\PrroWebCheckRig.

.PARAMETER Status
  status.cmd: состояние прослойки (status.ps1), проверка Windows и исключения Defender,
  добавленные комплектом. Ничего не меняет.

.PARAMETER Uninstall
  uninstall.cmd: снять прослойку (uninstall.ps1), затем исключения Defender, добавленные
  комплектом. Нужны права администратора.
#>
[CmdletBinding()]
param(
    [switch]$DryRun,
    [switch]$FilesOnly,
    [string]$InstallDir = '',
    [switch]$Status,
    [switch]$Uninstall
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Source = $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    # В 32-битном процессе %ProgramFiles% — это "Program Files (x86)"; нужна настоящая.
    $programFiles = if ($env:ProgramW6432) { $env:ProgramW6432 } else { $env:ProgramFiles }
    $InstallDir = Join-Path $programFiles 'PrroWebCheckRig'
}

# Что входит в комплект. Без любого из этих файлов установка не начинается.
$Files = @(
    'PrroWebCheckTee.dll',
    'install.ps1', 'uninstall.ps1', 'status.ps1', 'smoke.ps1', 'mode.ps1',
    'prro-webcheck-mirror.exe',
    'setup.ps1', 'setup.cmd', 'uninstall.cmd', 'status.cmd', 'summary.cmd',
    'prro.exe', 'rehearsal.ps1', 'rig-mapping.ps1', 'rig-webcheck.ps1', 'mapping.ps1', 'mapping.cmd',
    'gateway-setup.cmd', 'gateway-install.cmd', 'gateway-add-register.cmd', 'gateway-start.cmd', 'mirror-start.cmd',
    'gateway-service-on.cmd', 'gateway-service-off.cmd',
    'autostart-on.cmd', 'autostart-off.cmd', 'journal.cmd', 'reconcile.cmd', 'rehearsal-status.cmd',
    'rig-trust.ps1', 'rig-mode.ps1', 'README.txt',
    'rig-answer.ps1', 'rig-print.ps1', 'webcheck-answer-service-on.cmd', 'webcheck-answer-service-off.cmd',
    'webcheck-answer-on.cmd', 'webcheck-answer-off.cmd', 'webcheck-answer-status.cmd',
    'webcheck-answer-trial.ps1', 'webcheck-answer-trial.cmd', 'setup-files-only.cmd',
    'webcheck-replacement.txt'
)
# Файл ответов разработчика (тестовые кассы шлюза репетиции) — копируется, если он есть в комплекте.
$Files += @(@('gateway-answers.json') | Where-Object { Test-Path -LiteralPath (Join-Path $Source $_) })
# Служба печати - отдельная программа и отдельный шаг (print-service-on.cmd, на сервере терминалов
# print-session-on.cmd): копируется, если она есть в комплекте.
$Files += @(@('print-service.exe', 'print-service.toml', 'print-service-on.cmd', 'print-service-off.cmd',
        'print-session-on.cmd', 'print-session-off.cmd', 'print-service-fonts-license.txt') |
    Where-Object { Test-Path -LiteralPath (Join-Path $Source $_) })

# Папки данных комплекта и запись об исключениях Defender, добавленных при установке.
$RigData = if ($env:PRRO_RIG_DATA) { $env:PRRO_RIG_DATA } else { Join-Path $env:ProgramData 'PrroWebCheckRig' }
$TeeData = Join-Path $env:ProgramData 'PrroWebCheckTee'
$ExclusionRecord = Join-Path $RigData 'defender-exclusions.json'

function Step([string]$text) { Write-Host ''; Write-Host "== $text" -ForegroundColor Cyan }
function Fail([string]$text) { Write-Host ''; Write-Host "ОШИБКА: $text" -ForegroundColor Red; exit 1 }

# Запуск PowerShell-скрипта комплекта отдельным процессом (Windows PowerShell); возвращает код выхода.
function Invoke-Script([string]$path, [string[]]$arguments = @()) {
    $all = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$path`"") + $arguments
    $engine = Join-Path $PSHOME 'powershell.exe'
    if (-not (Test-Path -LiteralPath $engine)) { $engine = 'powershell.exe' }
    $p = Start-Process -FilePath $engine -ArgumentList $all -NoNewWindow -Wait -PassThru
    return $p.ExitCode
}

$trustScript = Join-Path $Source 'rig-trust.ps1'
if (-not (Test-Path -LiteralPath $trustScript)) { Fail 'в комплекте нет файла rig-trust.ps1' }
. $trustScript

# Проверка Windows: три строки; ничего не меняет, права администратора не нужны.
function Show-Preflight {
    $readings = Get-KitReadings
    $paths = @($Files | ForEach-Object { Join-Path $Source $_ } | Where-Object { Test-Path -LiteralPath $_ })
    $preflight = Get-KitPreflight $readings.sac $readings.defender (Get-MotwCount $paths) $paths.Count
    $colors = @($(if ($preflight.stop) { 'Red' } elseif ($preflight.warn) { 'Yellow' } else { 'Gray' }), 'Gray', 'Gray')
    for ($i = 0; $i -lt 3; $i++) { Write-Host "  $($preflight.lines[$i])" -ForegroundColor $colors[$i] }
    return $preflight
}

if ($Status) {
    $code = Invoke-Script (Join-Path $Source 'status.ps1')
    Step 'Проверка Windows (Smart App Control, Defender, пометка «из Интернета»)'
    $readings = Get-KitReadings
    $paths = @($Files | ForEach-Object { Join-Path $Source $_ } | Where-Object { Test-Path -LiteralPath $_ })
    $preflight = Get-KitPreflight $readings.sac $readings.defender (Get-MotwCount $paths) $paths.Count
    $current = $null
    if ($preflight.defender_active) { $current = Get-CurrentExclusions (Get-DefenderOps) }
    foreach ($line in @(Get-KitTrustStatusLines $preflight $ExclusionRecord $current)) { Write-Host "  $line" }
    $gatewayDir = Join-Path $RigData 'gateway'
    foreach ($line in @(Get-GatewayDirAccessLines $gatewayDir (Get-DirAccess $gatewayDir) (Get-GatewayDirAclSpec))) { Write-Host "  $line" }
    exit $code
}

if ($Uninstall) {
    $identity  = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        Fail 'нужны права администратора. Запустите uninstall.cmd — он запросит их сам.'
    }
    Step '1. Прослойка: оба входа WebCheck возвращаются WebCheck'
    $code = Invoke-Script (Join-Path $Source 'uninstall.ps1')
    if ($code -ne 0) {
        Fail "прослойка не снята (см. сообщение выше). Исключения Defender, добавленные комплектом, оставлены: $ExclusionRecord"
    }
    Step '2. Исключения Defender, добавленные комплектом'
    $removal = Invoke-KitTrustRemove $ExclusionRecord (Get-DefenderOps)
    if ($removal.removed.Count -eq 0 -and $removal.failed.Count -eq 0) { Write-Host '  комплект исключений не добавлял.' }
    foreach ($path in $removal.removed) { Write-Host "  снято исключение: $path" }
    foreach ($warning in $removal.warnings) { Write-Host "  ВНИМАНИЕ: $warning" -ForegroundColor Yellow }
    Step '3. Правила брандмауэра Windows, добавленные шлюзом («PRRO Gateway <порт>»)'
    # Пока шлюз стоит службой, они ему нужны: установщик и gateway-service-off.cmd снимают её раньше.
    $gatewayService = if ($env:PRRO_RIG_SERVICE_NAME) { $env:PRRO_RIG_SERVICE_NAME } else { 'PrroRehearsalGateway' }
    if (Get-Service -Name $gatewayService -ErrorAction SilentlyContinue) {
        Write-Host '  оставлены: шлюз ещё установлен службой (снять её — gateway-service-off.cmd, затем uninstall.cmd ещё раз).'
    }
    else {
        $rules = Invoke-GatewayRulesRemove (Get-FirewallOps)
        if ($rules.removed.Count -eq 0 -and $rules.warnings.Count -eq 0) { Write-Host '  таких правил нет.' }
        foreach ($name in $rules.removed) { Write-Host "  снято правило: $name" }
        foreach ($warning in $rules.warnings) { Write-Host "  ВНИМАНИЕ: $warning" -ForegroundColor Yellow }
    }
    Write-Host ''
    Write-Host 'Готово. Запись вызовов и резервные копии реестра остаются в %ProgramData%\PrroWebCheckTee.' -ForegroundColor Green
    Write-Host "Данные репетиции ($($RigData) - базы шлюза, настройки, журналы) и права на них оставлены как есть."
    exit 0
}

Write-Host 'Комплект параллельного прогона: прослойка для 1С + зеркало'
Write-Host "Откуда: $Source"
Write-Host "Куда:   $InstallDir"
if ($DryRun) { Write-Host 'Режим: только просмотр, ничего не меняется.' -ForegroundColor Yellow }

foreach ($f in $Files) {
    if (-not (Test-Path -LiteralPath (Join-Path $Source $f))) { Fail "в комплекте нет файла $f" }
}

Step '0. Проверка Windows (ничего не меняется)'
$preflight = Show-Preflight
if ($preflight.stop) { Write-Host ''; exit 1 }
$exclusionFolders = @(Get-KitExclusionFolders $InstallDir $RigData $TeeData)

if (-not $DryRun) {
    $identity  = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        Fail 'нужны права администратора. Запустите setup.cmd — он запросит их сам.'
    }
}

Step '1. 1С должна быть закрыта'
$running = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -like '1cv8*' })
if ($running.Count -gt 0) {
    $names = ($running | ForEach-Object { "$($_.ProcessName) (PID $($_.Id))" }) -join ', '
    if ($DryRun) {
        Write-Host "  сейчас запущено: $names — перед настоящей установкой закройте." -ForegroundColor Yellow
    } else {
        Fail "1С запущена: $names. Закройте все окна 1С и запустите установку снова."
    }
} else {
    Write-Host '  1С не запущена.'
}

Step '2. Проверка прослойки без установки'
$code = Invoke-Script (Join-Path $Source 'smoke.ps1') @('-TeeDll', "`"$(Join-Path $Source 'PrroWebCheckTee.dll')`"")
if ($code -ne 0) { Fail 'проверка прослойки не прошла. Ничего не изменено.' }

if ($DryRun) {
    Step '3–4. Что было бы сделано'
    if ($preflight.defender_active) {
        foreach ($folder in $exclusionFolders) { Write-Host "  добавить исключение Defender (только эта папка): $folder" }
    }
    else { Write-Host '  исключений Defender не добавлять (Defender не действующий антивирус)' }
    Write-Host "  скопировать $($Files.Count) файлов в $InstallDir"
    if ($preflight.motw_count -gt 0) { Write-Host "  снять пометку «из Интернета» с файлов комплекта ($($preflight.motw_count)) в $InstallDir" }
    if ($FilesOnly) { Write-Host '  прослойку не ставить: входы WebCheck остаются как есть (-FilesOnly)'; $code = 0 }
    else { $code = Invoke-Script (Join-Path $Source 'install.ps1') @('-TeeDll', "`"$(Join-Path $Source 'PrroWebCheckTee.dll')`"", '-DryRun') }
    if ($code -ne 0) { Fail 'пробный прогон установки не прошёл (см. сообщение выше).' }
    Write-Host ''
    Write-Host 'Просмотр окончен. Ничего не изменено.' -ForegroundColor Green
    exit 0
}

Step '2а. Исключения Defender для папок комплекта'
$ops = Get-DefenderOps
if ($preflight.defender_active) {
    $exclusions = Invoke-KitExclusionsInstall $preflight $exclusionFolders $ExclusionRecord $ops
    foreach ($folder in $exclusions.added) { Write-Host "  добавлено исключение: $folder" }
    foreach ($folder in $exclusions.kept) { Write-Host "  исключение уже есть (добавлено комплектом раньше): $folder" }
    foreach ($warning in $exclusions.warnings) { Write-Host "  ВНИМАНИЕ: $warning" -ForegroundColor Yellow }
    if (@($exclusions.added).Count -gt 0 -or @($exclusions.kept).Count -gt 0) { Write-Host "  записано: $ExclusionRecord (uninstall.cmd снимет ровно их)" }
}
else { Write-Host '  не добавляются: Defender не действующий антивирус.' }

Step "3. Копирование в $InstallDir"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
if ((Resolve-Path -LiteralPath $Source).Path -ine (Resolve-Path -LiteralPath $InstallDir).Path) {
    foreach ($f in $Files) {
        Copy-Item -LiteralPath (Join-Path $Source $f) -Destination (Join-Path $InstallDir $f) -Force
    }
    Write-Host "  скопировано файлов: $($Files.Count)"
} else {
    Write-Host '  комплект уже лежит в этой папке.'
}
$unblock = Invoke-KitUnblock $preflight @($Files | ForEach-Object { Join-Path $InstallDir $_ }) $ops
if ($unblock.unblocked -gt 0) { Write-Host "  снята пометка «из Интернета»: файлов $($unblock.unblocked)" }
foreach ($warning in $unblock.warnings) { Write-Host "  ВНИМАНИЕ: $warning" -ForegroundColor Yellow }

if ($FilesOnly) {
    Write-Host ''
    Write-Host 'Готово: комплект на месте, входы WebCheck не тронуты.' -ForegroundColor Green
    Write-Host "Дальше всё запускается из $InstallDir (README.txt, раздел «Шлюз отвечает 1С вместо WebCheck»)."
    exit 0
}

Step '4. Установка прослойки'
$code = Invoke-Script (Join-Path $InstallDir 'install.ps1')
if ($code -ne 0) {
    Fail 'установка прослойки не прошла (см. сообщение выше). 1С продолжает работать с WebCheck напрямую.'
}

Step '5. Состояние'
[void](Invoke-Script (Join-Path $InstallDir 'status.ps1'))

Write-Host ''
Write-Host 'Готово.' -ForegroundColor Green
Write-Host 'Дальше: откройте 1С и сделайте одно действие с кассой (например, запрос статуса).'
Write-Host "Затем запустите  $InstallDir\status.cmd  — в записи должен появиться хотя бы один вызов."
Write-Host "Сводка по записи (без содержимого чеков):  $InstallDir\summary.cmd"
Write-Host "Проверка Windows и исключения Defender:  $InstallDir\status.cmd"
Write-Host "Откат:  $InstallDir\uninstall.cmd"
