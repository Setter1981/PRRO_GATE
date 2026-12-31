<#
.SYNOPSIS
  Кроки встановлювача «ПРРО шлюз» (setup.nsi): перевірка, зупинка, копія баз, запуск, видалення.

.DESCRIPTION
  Сам нічого не налаштовує: шлюз і служби ставлять і знімають скрипти комплекту (rehearsal.ps1,
  setup.ps1) у папці програми. Тут - лише порядок кроків навколо них, відмови до будь-яких змін і
  копія баз перед заміною файлів. Кожен крок - окремий запуск; нічого не питає.

    Check    нічого не змінює. Відмовляє: немає прав адміністратора, Windows не запустить
             непідписані програми (Smart App Control), уже стоїть НОВІША версія, оновлення шлюзу не
             завершене (prro.exe.update-state.json), служби шлюзу стоять з іншої папки, відкрита 1С
             тримає наш компонент, тут стоїть шлюз іншого режиму - тестовий чи бойовий
             (rig-mode.ps1; режим встановлювача - kit-mode.txt поруч). Пише installed.txt - версію, що вже стоїть, і existing.txt, якщо
             налаштування шлюзу вже є (тоді оновлення і звіти не питають і не змінюють).
    Stop     зупиняє те, що працює з папки програми: службу шлюзу знімає дією комплекту
             GatewayServiceOff, службу відповідей і службу друку лише зупиняє (їхня реєстрація з
             принтерами й адресами лишається). Не вийшло - запускає зупинене назад і відмовляє.
    Backup   копія обох баз шлюзу (з -wal / -shm), prro.toml і попереднього prro.exe у
             <дані>\gateway\installer-backup\<час>. Служба вже зупинена; база, яку хтось тримає, -
             відмова.
    Trust    виключення Defender для папок комплекту (rig-trust.ps1 - ті самі, що ставить setup.cmd).
    Gateway  дія комплекту GatewayInstall (служба, сторінка налаштувань відповідає), потім служби,
             які зупинив Stop. Пише page.txt - адресу сторінки.
    Restore  повернути зупинене після невдачі (файли не замінено або замінено частково).
    Remove   видалення: дії комплекту «off», потім setup.ps1 -Uninstall (те, що робить
             uninstall.cmd). Бази, ключі, налаштування і журнали не чіпає.

  Код виходу 0 - зроблено; 1 - відмова або невдача, причина словами - у файлі reason.txt папки -Out
  (UTF-16) і в журналі -Log.
#>
[CmdletBinding()]
param(
    # None - лише функції (для перевірок: tests/installer-tests.ps1).
    [ValidateSet('None', 'Check', 'Stop', 'Backup', 'Trust', 'Gateway', 'Restore', 'Remove')]
    [string]$Step = 'None',
    [string]$InstallDir = '',
    [string]$NewVersion = '',
    [string]$Log = '',
    [string]$Out = '',
    # Gateway, лише нове встановлення: вибір зі сторінки «Оновлення і звіти» (-1 - не задано).
    [ValidateRange(-1, 2)]
    [int]$Reports = -1,
    [switch]$UpdatesByButton
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

$Data = if ($env:PRRO_RIG_DATA) { $env:PRRO_RIG_DATA } else { Join-Path $env:ProgramData 'PrroWebCheckRig' }
$GatewayDir = Join-Path $Data 'gateway'
$ConfigFile = Join-Path $GatewayDir 'prro.toml'
# Служби, які зупинив Stop і має запустити Gateway / Restore. У папці даних, не в тимчасовій:
# перерване встановлення наступний запуск доводить до кінця.
$StoppedFile = Join-Path $Data 'installer-stopped.json'
# Імена - ті самі, що в rehearsal.ps1.
$GatewayService = if ($env:PRRO_RIG_SERVICE_NAME) { $env:PRRO_RIG_SERVICE_NAME } else { 'PrroRehearsalGateway' }
$PrintService = 'PrroPrintService'
$AnswerService = 'PrroWebCheckAnswer'
$Unicode = [System.Text.Encoding]::Unicode
$Utf8 = New-Object System.Text.UTF8Encoding($false)

# ---- чисті рішення ----------------------------------------------------------

# Номер версії з рядка `prro 0.2.4+16706dfe (x86_64-pc-windows-msvc)`; $null - рядок не такий.
function Get-VersionNumber([string]$line) {
    if ($line -match '^\s*prro\s+(\d+)\.(\d+)\.(\d+)') {
        return (New-Object System.Version ([int]$Matches[1]), ([int]$Matches[2]), ([int]$Matches[3]))
    }
    return $null
}

# Чи можна ставити $new поверх $installed: '' - так, інакше причина. Рівна версія - так (ремонт).
function Get-VersionRefusal($installed, [string]$new) {
    if ($null -eq $installed) { return 'Не вдалося дізнатися версію встановленої програми prro.exe (вона не відповідає на запит версії). Нічого не змінено.' }
    $candidate = Get-VersionNumber "prro $new"
    if ($null -eq $candidate) { return "Незрозумілий номер версії встановлювача: $new. Нічого не змінено." }
    if ($installed -gt $candidate) {
        return "На цьому комп'ютері вже стоїть новіша версія $installed, а цей встановлювач - $candidate. Старішу версію поверх новішої не ставлять: бази вже переведені на новішу. Нічого не змінено."
    }
    return ''
}

# Чи завершене самооновлення шлюзу, за його файлом стану (rust/prro/src/update/state.rs): '' -
# завершене або його не було. Завершені лише три стани; невідомий або нечитаний - незавершений.
function Get-UpdateRefusal([string]$stateFile) {
    if (-not (Test-Path -LiteralPath $stateFile)) { return '' }
    $phase = ''
    try { $phase = [string](([System.IO.File]::ReadAllText($stateFile, $Utf8) | ConvertFrom-Json).phase) } catch { $phase = '' }
    if (@('confirmed', 'rolled_back', 'not_installed') -ccontains $phase) { return '' }
    $said = if ($phase) { "стан «$phase»" } else { 'файл стану не читається' }
    return "Оновлення шлюзу, яке він почав сам, не завершене ($said; $stateFile). Запустіть службу шлюзу - вона завершить оновлення або поверне попередню версію; якщо ні - зверніться до підтримки. Файли програми не змінено."
}

# Чи лежить файл у папці (або глибше).
function Test-PathInside([string]$path, [string]$folder) {
    if (-not $path -or -not $folder) { return $false }
    return $path.StartsWith($folder.TrimEnd('\') + '\', [System.StringComparison]::OrdinalIgnoreCase)
}

# Програма служби з її командного рядка (PathName): у лапках або до першого «.exe».
function Get-CommandExe([string]$command) {
    if ($command -match '^\s*"([^"]+)"') { return $Matches[1] }
    if ($command -match '^\s*(.+?\.exe)(\s|$)') { return $Matches[1] }
    return ''
}

# Процес $id і ті, що його запустили, за таблицею { id, parent, started } (started - рядок WMI, за ним
# порівнюється час). Номер, який після виходу батька дістався іншій програмі, - не батько: той
# запущений пізніше за дитину.
function Get-ProcessLine([int]$id, $table) {
    $line = @($id)
    $child = @($table | Where-Object { $_.id -eq $id })
    while ($child.Count -eq 1) {
        $parent = @($table | Where-Object { $_.id -eq $child[0].parent -and $line -notcontains $_.id -and [string]::CompareOrdinal($_.started, $child[0].started) -le 0 })
        if ($parent.Count -ne 1) { break }
        $line += [int]$parent[0].id
        $child = $parent
    }
    return $line
}

# Файли баз з prro.toml ([database] db_path / secure_db_path; відносні - від папки шлюзу).
function Get-DatabaseFiles([string]$toml, [string]$gatewayDir) {
    $section = [regex]::Match($toml, '(?ms)^\[database\][ \t]*\r?$(.*?)(?=^\[|\z)').Groups[1].Value
    $files = @()
    foreach ($pair in @(@('db_path', 'var/prro.sqlite3'), @('secure_db_path', 'var/prro_secure.sqlite3'))) {
        $value = $pair[1]
        if ($section -match ('(?m)^[ \t]*' + $pair[0] + '[ \t]*=[ \t]*"([^"]+)"')) { $value = $Matches[1].Replace('\\', '\') }
        elseif ($section -match ('(?m)^[ \t]*' + $pair[0] + "[ \t]*=[ \t]*'([^']+)'")) { $value = $Matches[1] }
        $files += [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($gatewayDir, $value))
    }
    return $files
}

# Що показати людині з виводу скрипту: від останнього рядка «ОШИБКА» до кінця, інакше - хвіст.
function Get-FailureTail([string[]]$lines) {
    $said = @($lines | Where-Object { $_ -and $_.Trim() })
    $from = -1
    for ($i = 0; $i -lt $said.Count; $i++) { if ($said[$i] -match '^\s*ОШИБКА') { $from = $i } }
    if ($from -lt 0) { $from = [Math]::Max(0, $said.Count - 6) }
    if ($said.Count -eq 0) { return '(скрипт нічого не сказав)' }
    return (@($said[$from..($said.Count - 1)]) -join "`r`n")
}

# ---- журнал і відмова -------------------------------------------------------

function Write-Log([string]$text) {
    if ($Log) { [System.IO.File]::AppendAllText($Log, $text + "`r`n", $Unicode) }
}

# Причина словами - установнику (не довша, ніж уміщає рядок NSIS) і журналу; код 1.
function Stop-Step([string]$reason) {
    Write-Log "НЕ ВИЙШЛО: $reason"
    $shown = if ($reason.Length -gt 850) { $reason.Substring(0, 850) + ' ...' } else { $reason }
    if ($Out) { [System.IO.File]::WriteAllText((Join-Path $Out 'reason.txt'), $shown, $Unicode) }
    exit 1
}

function Write-Answer([string]$name, [string]$text) {
    if ($Out) { [System.IO.File]::WriteAllText((Join-Path $Out $name), $text, $Unicode) }
}

# ---- комп'ютер --------------------------------------------------------------

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    return ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Скрипт комплекту окремим процесом (його exit - це його код); -NonInteractive: питання, на яке
# нікому відповісти, - помилка, а не вічне очікування. Весь вивід іде в журнал.
function Invoke-KitScript([string]$script, [string[]]$arguments) {
    $ErrorActionPreference = 'Continue'
    Write-Log ">> $(Split-Path -Leaf $script) $($arguments -join ' ')"
    try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { }
    $lines = @(& (Join-Path $PSHOME 'powershell.exe') -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $script @arguments 2>&1 | ForEach-Object { "$_" })
    $code = $LASTEXITCODE
    foreach ($line in $lines) { Write-Log "   $line" }
    Write-Log "<< код $code"
    return [pscustomobject]@{ code = $code; lines = $lines }
}

function Invoke-KitAction([string]$action, [string[]]$more = @()) {
    return (Invoke-KitScript (Join-Path $InstallDir 'rehearsal.ps1') (@('-Action', $action) + $more))
}

# Версія prro.exe від неї самої; $null - не відповіла.
function Get-InstalledVersion([string]$exe) {
    $ErrorActionPreference = 'Continue'
    foreach ($question in @('version', '--version')) {
        try { $lines = @(& $exe $question 2>$null | ForEach-Object { "$_" }) } catch { $lines = @() }
        foreach ($line in $lines) {
            $version = Get-VersionNumber $line
            if ($null -ne $version) { Write-Log "Встановлено: $($line.Trim())"; return $version }
        }
    }
    return $null
}

# Служба та її програма; $null - такої служби немає.
function Get-ServiceFacts([string]$name) {
    $service = Get-WmiObject -Class Win32_Service -Filter "Name='$name'" -ErrorAction SilentlyContinue
    if (-not $service) { return $null }
    return [pscustomobject]@{ name = $name; exe = (Get-CommandExe ([string]$service.PathName)); running = ([string]$service.State -ne 'Stopped') }
}

# Відкрита 1С тримає наш компонент (PrroWebCheckTee.dll), якщо він є в папці програми.
function Get-OpenOneCRefusal {
    if (-not (Test-Path -LiteralPath (Join-Path $InstallDir 'PrroWebCheckTee.dll'))) { return '' }
    $running = @(Get-Process -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -like '1cv8*' })
    if ($running.Count -eq 0) { return '' }
    return "Відкрита 1С: $(@($running | ForEach-Object { "$($_.ProcessName) (PID $($_.Id))" }) -join ', '). Вона може тримати файли шлюзу. Закрийте всі вікна 1С і запустіть ще раз. Нічого не змінено."
}

# Програми, що ще працюють з папки програми (після зупинки служб - чужі сеанси, вікно шлюзу). Без
# нас самих: запущений з «_?=» uninstall-prro.exe працює просто з цієї папки і чекає на цей скрипт.
function Get-RunningFromFolder {
    $table = @(Get-WmiObject -Class Win32_Process -ErrorAction SilentlyContinue | ForEach-Object {
            [pscustomobject]@{ id = [int]$_.ProcessId; parent = [int]$_.ParentProcessId; started = [string]$_.CreationDate }
        })
    $own = @(Get-ProcessLine $PID $table)
    return @(Get-Process -ErrorAction SilentlyContinue | Where-Object {
            $path = ''
            try { $path = [string]$_.Path } catch { }
            ($own -notcontains $_.Id) -and (Test-PathInside $path $InstallDir)
        })
}

function Read-Stopped {
    if (-not (Test-Path -LiteralPath $StoppedFile)) { return @() }
    try { return @(([System.IO.File]::ReadAllText($StoppedFile, $Utf8) | ConvertFrom-Json).services | ForEach-Object { [string]$_ }) }
    catch { return @() }
}

function Write-Stopped([string[]]$names) {
    New-Item -ItemType Directory -Force -Path $Data | Out-Null
    [System.IO.File]::WriteAllText($StoppedFile, (ConvertTo-Json @{ services = @($names) }), $Utf8)
}

# Запустити зупинене: шлюз - дією комплекту (його службу знято), решту - просто запустити.
# Повертає невдачі словами. Те, що запустилося, зі списку зникає; порожній список - файл видалено.
function Start-Stopped([switch]$ExceptGateway) {
    $failures = @()
    $left = @()
    $names = @(Read-Stopped)
    # Служба відповідей звертається до шлюзу і до служби друку: вона остання.
    foreach ($name in @(@($GatewayService, $PrintService, $AnswerService) | Where-Object { $names -contains $_ })) {
        if ($name -eq $GatewayService) {
            if ($ExceptGateway) { continue }
            # У комплекті, що стояв раніше, дії GatewayInstall може ще не бути.
            $script = Join-Path $InstallDir 'rehearsal.ps1'
            $action = if ([System.IO.File]::ReadAllText($script, $Utf8).Contains("'GatewayInstall'")) { 'GatewayInstall' } else { 'GatewayServiceOn' }
            $run = Invoke-KitAction $action
            if ($run.code -ne 0) { $failures += "служба шлюзу: $(Get-FailureTail $run.lines)"; $left += $name }
            continue
        }
        try { Start-Service -Name $name; Write-Log "Запущено службу $name." }
        catch { $failures += "служба $($name): $($_.Exception.Message)"; $left += $name }
    }
    if ($left.Count -gt 0) { Write-Stopped $left }
    elseif (Test-Path -LiteralPath $StoppedFile) { Remove-Item -LiteralPath $StoppedFile -Force }
    return $failures
}

# Невдача після зупинки: повернути зупинене і сказати, що з цього вийшло.
function Stop-StepAndRestore([string]$reason) {
    $failures = @(Start-Stopped)
    if ($failures.Count -gt 0) { Stop-Step "$reason`r`nПовернути зупинене не вдалося: $($failures -join '; ')" }
    Stop-Step "$reason`r`nЗупинені служби запущено знову."
}

if ($Step -eq 'None') { return }

Write-Log ''
Write-Log "== $Step $((Get-Date).ToString('yyyy-MM-dd HH:mm:ss'))"
trap { Stop-Step "$($_.Exception.Message) ($Step, рядок $($_.InvocationInfo.ScriptLineNumber))" }

$Exe = Join-Path $InstallDir 'prro.exe'
$StateFile = "$Exe.update-state.json"

switch ($Step) {

    'Check' {
        . (Join-Path $PSScriptRoot 'rig-trust.ps1')
        . (Join-Path $PSScriptRoot 'rig-mode.ps1')
        if (-not (Test-Administrator)) { Stop-Step 'Потрібні права адміністратора. Нічого не змінено.' }
        $mode = Get-KitMode $PSScriptRoot
        Write-Log "   Режим встановлювача: $mode"
        # І дані, і програма, що вже стоїть: дані могли перенести, а шлюз не видалити.
        $modes = @(Get-InstalledModes $GatewayDir)
        if (Test-Path -LiteralPath $Exe) { $modes += Get-KitMode $InstallDir }
        $refusal = Get-ModeRefusal $mode $modes $GatewayDir
        if ($refusal) { Stop-Step $refusal }
        $refusal = Get-ProductionRunRefusal $mode @(Get-ChildItem -Path Env: | ForEach-Object { $_.Name })
        if ($refusal) { Stop-Step $refusal }
        # Те саме перевіряє GatewayInstall, але після заміни файлів: відмовити треба, поки все працює.
        $me = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
        $refusal = Get-DataOwnerRefusal @(@($Data, $GatewayDir, $ConfigFile) | ForEach-Object { Get-PathOwner $_ }) $me
        if ($refusal) { Stop-Step $refusal }
        $readings = Get-KitReadings
        $preflight = Get-KitPreflight $readings.sac $readings.defender 0 0
        foreach ($line in @($preflight.lines | Select-Object -First 2)) { Write-Log "   $line" }
        if ($preflight.stop) { Stop-Step $preflight.lines[0] }

        if (Test-Path -LiteralPath $Exe) {
            $installed = Get-InstalledVersion $Exe
            $refusal = Get-VersionRefusal $installed $NewVersion
            if ($refusal) { Stop-Step $refusal }
            Write-Answer 'installed.txt' "$installed"
        }
        $refusal = Get-UpdateRefusal $StateFile
        if ($refusal) { Stop-Step $refusal }
        foreach ($name in @($GatewayService, $PrintService, $AnswerService)) {
            $service = Get-ServiceFacts $name
            if ($service -and -not (Test-PathInside $service.exe $InstallDir)) {
                Stop-Step "Служба $name вже стоїть на цьому комп'ютері з іншої папки: $($service.exe). Зніміть її скриптом «...-off.cmd» з тієї папки і запустіть встановлення ще раз. Нічого не змінено."
            }
        }
        $refusal = Get-OpenOneCRefusal
        if ($refusal) { Stop-Step $refusal }
        if (Test-Path -LiteralPath $ConfigFile) { Write-Answer 'existing.txt' $ConfigFile }
    }

    'Stop' {
        $refusal = Get-OpenOneCRefusal
        if ($refusal) { Stop-Step $refusal }
        $stopped = @(Read-Stopped)
        foreach ($name in @($AnswerService, $PrintService)) {
            $service = Get-ServiceFacts $name
            if (-not $service -or -not $service.running) { continue }
            # Записати ДО зупинки: перерване тут встановлення знатиме, що запускати.
            $stopped = @(@($stopped) + $name | Select-Object -Unique)
            Write-Stopped $stopped
            try {
                $controller = Get-Service -Name $name
                if ($controller.Status -ne 'StopPending') { $controller.Stop() }
                # Виклик 1С, що в роботі, служба відповідей доводить до кінця - до 3 хвилин.
                $controller.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(190))
                Write-Log "Зупинено службу $name."
            }
            catch { Stop-StepAndRestore "Служба $name не зупинилася: $($_.Exception.Message) Файли програми не змінено." }
        }
        if (Get-ServiceFacts $GatewayService) {
            Write-Stopped @(@($stopped) + $GatewayService | Select-Object -Unique)
            $run = Invoke-KitAction 'GatewayServiceOff'
            if ($run.code -ne 0) {
                # Дія «off» у разі відмови лишає службу як була: повертати треба лише решту.
                if (@($stopped).Count -gt 0) { Write-Stopped $stopped } else { Remove-Item -LiteralPath $StoppedFile -Force }
                Stop-StepAndRestore "Служба шлюзу не зупинилася. Файли програми не змінено.`r`n$(Get-FailureTail $run.lines)"
            }
        }
        $running = @(Get-RunningFromFolder)
        for ($i = 0; $i -lt 20 -and $running.Count -gt 0; $i++) { Start-Sleep -Milliseconds 500; $running = @(Get-RunningFromFolder) }
        if ($running.Count -gt 0) {
            $names = @($running | ForEach-Object { "$($_.ProcessName) (PID $($_.Id), сеанс $($_.SessionId))" }) -join ', '
            Stop-StepAndRestore "З папки програми ще працює: $names. Закрийте ці програми (друк у сеансах закінчується з виходом користувача) і запустіть ще раз. Файли програми не змінено."
        }
        # Служба могла почати оновлення вже після перевірки.
        $refusal = Get-UpdateRefusal $StateFile
        if ($refusal) { Stop-StepAndRestore $refusal }
    }

    'Backup' {
        if (-not (Test-Path -LiteralPath $ConfigFile)) { Write-Log 'Баз ще немає, копіювати нічого.'; break }
        $databases = @()
        foreach ($database in @(Get-DatabaseFiles ([System.IO.File]::ReadAllText($ConfigFile, $Utf8)) $GatewayDir)) {
            foreach ($suffix in @('', '-wal', '-shm')) { if (Test-Path -LiteralPath "$database$suffix") { $databases += "$database$suffix" } }
        }
        $files = @($databases) + @(@($ConfigFile, $Exe) | Where-Object { Test-Path -LiteralPath $_ })
        $folder = Join-Path $GatewayDir ('installer-backup\' + (Get-Date).ToString('yyyyMMdd-HHmmss'))
        try {
            # База, яку хтось тримає, - ще жива: її копія файлами могла б бути негодящою.
            foreach ($file in $databases) { ([System.IO.File]::Open($file, 'Open', 'Read', 'None')).Close() }
            New-Item -ItemType Directory -Force -Path $folder | Out-Null
            foreach ($file in $files) {
                $copy = Join-Path $folder (Split-Path -Leaf $file)
                Copy-Item -LiteralPath $file -Destination $copy
                if ((Get-Item -LiteralPath $copy).Length -ne (Get-Item -LiteralPath $file).Length) { throw "копія $copy не тієї ж довжини" }
                Write-Log "   $file -> $copy"
            }
        }
        catch { Stop-StepAndRestore "Копію баз перед заміною файлів не зроблено: $($_.Exception.Message) Файли програми не змінено." }
        Write-Answer 'backup.txt' $folder
    }

    'Trust' {
        . (Join-Path $PSScriptRoot 'rig-trust.ps1')
        $readings = Get-KitReadings
        $preflight = Get-KitPreflight $readings.sac $readings.defender 0 0
        if (-not $preflight.defender_active) { Write-Log $preflight.lines[1]; break }
        $folders = @(Get-KitExclusionFolders $InstallDir $Data (Join-Path $env:ProgramData 'PrroWebCheckTee'))
        $exclusions = Invoke-KitExclusionsInstall $preflight $folders (Join-Path $Data 'defender-exclusions.json') (Get-DefenderOps)
        foreach ($folder in $exclusions.added) { Write-Log "Додано виключення Defender: $folder" }
        foreach ($warning in $exclusions.warnings) { Write-Log "УВАГА: $warning" }
    }

    'Gateway' {
        $choices = @()
        if ($Reports -ge 0) { $choices += @('-Reports', [string]$Reports) }
        if ($UpdatesByButton) { $choices += '-UpdatesByButton' }
        $run = Invoke-KitAction 'GatewayInstall' $choices
        $others = @(Start-Stopped -ExceptGateway)
        if ($run.code -ne 0) {
            $backup = Join-Path $GatewayDir 'installer-backup'
            $where = if (Test-Path -LiteralPath $backup) { "`r`nКопії баз і попередньої програми: $backup" } else { '' }
            Stop-Step "Файли встановлено, але запуск шлюзу не завершено.`r`n$(Get-FailureTail $run.lines)$where"
        }
        foreach ($line in $run.lines) { if ($line -match '(http://127\.0\.0\.1:\d+/)') { Write-Answer 'page.txt' $Matches[1] } }
        if ($others.Count -gt 0) { Stop-Step "Шлюз працює, але не запустилося те, що працювало до встановлення: $($others -join '; ')" }
    }

    'Restore' {
        $failures = @(Start-Stopped)
        if ($failures.Count -gt 0) { Stop-Step "Повернути зупинене не вдалося: $($failures -join '; ')" }
    }

    'Remove' {
        if (-not (Test-Administrator)) { Stop-Step 'Потрібні права адміністратора. Нічого не змінено.' }
        $refusal = Get-UpdateRefusal $StateFile
        if ($refusal) { Stop-Step $refusal }
        $refusal = Get-OpenOneCRefusal
        if ($refusal) { Stop-Step $refusal }
        # Першою - служба відповідей: поки 1С відповідає шлюз, її дія відмовляє, і нічого ще не знято.
        foreach ($pair in @(@($AnswerService, 'AnswerServiceOff'), @($PrintService, 'PrintServiceOff'), @($GatewayService, 'GatewayServiceOff'))) {
            $service = Get-ServiceFacts $pair[0]
            if (-not $service) { continue }
            if (-not (Test-PathInside $service.exe $InstallDir)) { Write-Log "Служба $($pair[0]) - з іншої папки ($($service.exe)), не чіпаємо."; continue }
            $run = Invoke-KitAction $pair[1]
            if ($run.code -ne 0) { Stop-Step "Не вдалося зняти службу $($pair[0]). Файли програми не видалено.`r`n$(Get-FailureTail $run.lines)" }
        }
        # Запуск друку в сеансах: лише якщо він указує на програму з цієї папки.
        $run = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run' -ErrorAction SilentlyContinue
        if ($run -and @($run.PSObject.Properties | ForEach-Object { $_.Name }) -contains 'PrroPrintSession' -and (Test-PathInside (Get-CommandExe ([string]$run.PrroPrintSession)) $InstallDir)) {
            $off = Invoke-KitAction 'PrintSessionOff'
            if ($off.code -ne 0) { Stop-Step "Не вдалося скасувати запуск друку в сеансах.`r`n$(Get-FailureTail $off.lines)" }
        }
        # Те, що робить uninstall.cmd: вхід 1С повертається WebCheck, виключення Defender знімаються.
        $uninstall = Invoke-KitScript (Join-Path $InstallDir 'setup.ps1') @('-Uninstall')
        if ($uninstall.code -ne 0) { Stop-Step "Служби знято, але вхід 1С не повернуто. Файли програми не видалено.`r`n$(Get-FailureTail $uninstall.lines)" }
        $running = @(Get-RunningFromFolder)
        for ($i = 0; $i -lt 20 -and $running.Count -gt 0; $i++) { Start-Sleep -Milliseconds 500; $running = @(Get-RunningFromFolder) }
        if ($running.Count -gt 0) {
            Stop-Step "З папки програми ще працює: $(@($running | ForEach-Object { "$($_.ProcessName) (PID $($_.Id), сеанс $($_.SessionId))" }) -join ', '). Закрийте це і запустіть видалення ще раз. Служби вже знято, файли програми не видалено."
        }
    }
}
exit 0
