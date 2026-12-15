<#
.SYNOPSIS
  Установка комплекта параллельного прогона: прослойка для 1С (запись вызовов в WebCheck)
  и зеркало (перевод записанных вызовов в команды шлюза).

.DESCRIPTION
  Что делает, по порядку, и останавливается на первой же ошибке:
    1. Проверяет, что 1С закрыта.
    2. Проверяет DLL прослойки, ничего не меняя (smoke.ps1).
    3. Копирует комплект в постоянную папку (по умолчанию %ProgramFiles%\PrroWebCheckRig) —
       регистрация прослойки ссылается на DLL там, где она лежит.
    4. Запускает install.ps1 прослойки: запоминает настоящие классы WebCheck и переключает
       на прослойку оба входа — WebCheck.ClassFiscal и AddIn.vk_WebCheck.
    5. Показывает состояние (status.ps1).

  WebCheck продолжает работать как раньше: прослойка передаёт ему каждый вызов без изменений
  и только дописывает строку в файл записи %ProgramData%\PrroWebCheckTee\spool.

  Откат — uninstall.cmd (или «Удалить» из этой же папки).

  Запускать от администратора; setup.cmd делает это сам.

.PARAMETER DryRun
  Только посмотреть: ничего не копировать и не менять. Права администратора не нужны.

.PARAMETER InstallDir
  Куда положить комплект. По умолчанию %ProgramFiles%\PrroWebCheckRig.
#>
[CmdletBinding()]
param(
    [switch]$DryRun,
    [string]$InstallDir = ''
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
    'install.ps1', 'uninstall.ps1', 'status.ps1', 'smoke.ps1',
    'prro-webcheck-mirror.exe',
    'setup.ps1', 'setup.cmd', 'uninstall.cmd', 'status.cmd', 'summary.cmd',
    'prro.exe', 'rehearsal.ps1',
    'gateway-setup.cmd', 'gateway-start.cmd', 'mirror-start.cmd',
    'autostart-on.cmd', 'autostart-off.cmd', 'journal.cmd', 'reconcile.cmd', 'rehearsal-status.cmd',
    'README.txt'
)

function Step([string]$text) { Write-Host ''; Write-Host "== $text" -ForegroundColor Cyan }
function Fail([string]$text) { Write-Host ''; Write-Host "ОШИБКА: $text" -ForegroundColor Red; exit 1 }

# Запуск PowerShell-скрипта комплекта отдельным процессом; возвращает код выхода.
function Invoke-Script([string]$path, [string[]]$arguments = @()) {
    $all = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$path`"") + $arguments
    $p = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -ArgumentList $all -NoNewWindow -Wait -PassThru
    return $p.ExitCode
}

Write-Host 'Комплект параллельного прогона: прослойка для 1С + зеркало'
Write-Host "Откуда: $Source"
Write-Host "Куда:   $InstallDir"
if ($DryRun) { Write-Host 'Режим: только просмотр, ничего не меняется.' -ForegroundColor Yellow }

foreach ($f in $Files) {
    if (-not (Test-Path -LiteralPath (Join-Path $Source $f))) { Fail "в комплекте нет файла $f" }
}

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
    Write-Host "  скопировать $($Files.Count) файлов в $InstallDir"
    $code = Invoke-Script (Join-Path $Source 'install.ps1') @('-TeeDll', "`"$(Join-Path $Source 'PrroWebCheckTee.dll')`"", '-DryRun')
    if ($code -ne 0) { Fail 'пробный прогон установки не прошёл (см. сообщение выше).' }
    Write-Host ''
    Write-Host 'Просмотр окончен. Ничего не изменено.' -ForegroundColor Green
    exit 0
}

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
Write-Host "Откат:  $InstallDir\uninstall.cmd"
