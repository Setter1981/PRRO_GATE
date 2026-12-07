<#
.SYNOPSIS
  Окно настройки соответствий параллельного прогона: какая касса WebCheck повторяется на
  какой тестовой кассе шлюза, какой кассир и какая форма оплаты чему соответствуют.

.DESCRIPTION
  Запускается mapping.cmd. Сохраняет в %ProgramData%\PrroWebCheckRig\rehearsal.settings.json;
  зеркало читает оттуда при следующем запуске (mirror-start.cmd).

  Кнопка «Найти в записи» просматривает запись прослойки и добавляет строки для номеров
  касс, кассиров и форм оплаты, которые там встречаются, — остаётся вписать правый столбец.

  Ничего не меняет в 1С, WebCheck, шлюзе и реестре Windows: только файл настроек.

  -SelfTest — проверка без показа окна (для сборки комплекта): заполняет таблицы, сохраняет,
  читает обратно.
#>
[CmdletBinding()]
param(
    [string]$SettingsFile = '',
    [string]$Spool = '',
    [switch]$SelfTest,
    # Вместе с -SelfTest: сохранить снимок окна в этот файл (PNG).
    [string]$Screenshot = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2

. (Join-Path $PSScriptRoot 'rig-mapping.ps1')

$Data = if ($env:PRRO_RIG_DATA) { $env:PRRO_RIG_DATA } else { Join-Path $env:ProgramData 'PrroWebCheckRig' }
if (-not $SettingsFile) { $SettingsFile = Join-Path $Data 'rehearsal.settings.json' }
if (-not $Spool) {
    $Spool = if ($env:PRRO_WEBCHECK_TEE_SPOOL) { $env:PRRO_WEBCHECK_TEE_SPOOL } else { Join-Path $env:ProgramData 'PrroWebCheckTee\spool' }
}
$Utf8 = New-Object System.Text.UTF8Encoding $false

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

# ── таблицы ──────────────────────────────────────────────────────────────────

function New-Grid([string[]]$headers) {
    $grid = New-Object System.Windows.Forms.DataGridView
    $grid.Dock = 'Fill'
    $grid.AllowUserToAddRows = $true
    $grid.AllowUserToDeleteRows = $true
    $grid.RowHeadersWidth = 28
    $grid.ColumnHeadersHeightSizeMode = 'DisableResizing'
    $grid.ColumnHeadersHeight = 32
    $grid.AutoSizeColumnsMode = 'Fill'
    $grid.SelectionMode = 'CellSelect'
    $grid.BackgroundColor = [System.Drawing.SystemColors]::Window
    foreach ($header in $headers) {
        $column = New-Object System.Windows.Forms.DataGridViewTextBoxColumn
        $column.HeaderText = $header
        $column.SortMode = 'NotSortable'
        [void]$grid.Columns.Add($column)
    }
    return $grid
}

function Add-GridRow($grid, [object[]]$values) {
    [void]$grid.Rows.Add($values)
}

# Строки таблицы без пустых; каждая — массив обрезанных строк.
function Get-GridRows($grid) {
    $rows = @()
    foreach ($row in $grid.Rows) {
        if ($row.IsNewRow) { continue }
        $cells = @()
        foreach ($cell in $row.Cells) {
            $cells += ([string]$cell.Value).Trim()
        }
        if (($cells -join '') -ne '') { $rows += , $cells }
    }
    return , $rows
}

# Есть ли в первом столбце таблицы такое значение.
function Test-GridHas($grid, [string]$value) {
    foreach ($row in $grid.Rows) {
        if (-not $row.IsNewRow -and ([string]$row.Cells[0].Value).Trim() -eq $value) { return $true }
    }
    return $false
}

# ── окно ─────────────────────────────────────────────────────────────────────

$form = New-Object System.Windows.Forms.Form
$form.Text = 'Параллельный прогон: соответствие касс'
$form.StartPosition = 'CenterScreen'
$form.ClientSize = New-Object System.Drawing.Size 760, 520
$form.MinimumSize = New-Object System.Drawing.Size 620, 420
$form.Font = New-Object System.Drawing.Font 'Segoe UI', 10

$tabs = New-Object System.Windows.Forms.TabControl
$tabs.Dock = 'Fill'

$registersGrid = New-Grid @('Касса WebCheck', 'ТЕСТОВАЯ касса шлюза', 'Порт шлюза')
$cashiersGrid = New-Grid @('Кассир в вызовах 1С', 'РНОКПП кассира в шлюзе')
$payFormsGrid = New-Grid @('Форма оплаты WebCheck (номер)', 'Форма оплаты шлюза (номер)')

$hints = @(
    'Слева — номер кассы, с которым 1С обращается к WebCheck. Справа — ТЕСТОВАЯ касса шлюза (не боевая) и порт, на котором шлюз её обслуживает. Вызовы касс, которых здесь нет, шлюзу не отправляются.',
    'Если 1С называет кассира не тем номером, под которым он заведён в шлюзе. Кассир, которого здесь нет, передаётся как есть.',
    'Формы 1–4 совпадают без настройки: 1 наличные, 2 карта, 3 кредит, 4 сертификат. Сюда вписывают формы, добавленные сверх четырёх, или если номера на двух сторонах разные.'
)
$index = 0
foreach ($pair in @(@('Кассы', $registersGrid), @('Кассиры', $cashiersGrid), @('Формы оплаты', $payFormsGrid))) {
    $page = New-Object System.Windows.Forms.TabPage
    $page.Text = $pair[0]
    $page.Padding = New-Object System.Windows.Forms.Padding 8
    $hint = New-Object System.Windows.Forms.Label
    $hint.Dock = 'Top'
    $hint.Height = 58
    $hint.Text = $hints[$index]
    $page.Controls.Add($pair[1])
    $page.Controls.Add($hint)
    [void]$tabs.TabPages.Add($page)
    $index++
}

$buttons = New-Object System.Windows.Forms.FlowLayoutPanel
$buttons.Dock = 'Bottom'
$buttons.Height = 48
$buttons.FlowDirection = 'RightToLeft'
$buttons.Padding = New-Object System.Windows.Forms.Padding 8

function New-Button([string]$text, [int]$width) {
    $button = New-Object System.Windows.Forms.Button
    $button.Text = $text
    $button.Width = $width
    $button.Height = 30
    return $button
}
$cancelButton = New-Button 'Отмена' 100
$saveButton = New-Button 'Сохранить' 120
$findButton = New-Button 'Найти в записи' 150
$buttons.Controls.AddRange(@($cancelButton, $saveButton, $findButton))

$status = New-Object System.Windows.Forms.Label
$status.Dock = 'Bottom'
$status.Height = 24
$status.Padding = New-Object System.Windows.Forms.Padding 8, 0, 8, 0
$status.Text = "Файл настроек: $SettingsFile"

$form.Controls.Add($tabs)
$form.Controls.Add($status)
$form.Controls.Add($buttons)
$form.AcceptButton = $saveButton
$form.CancelButton = $cancelButton

# ── чтение и запись ──────────────────────────────────────────────────────────

function Show-Mapping($mapping, [int]$defaultPort) {
    foreach ($grid in @($registersGrid, $cashiersGrid, $payFormsGrid)) { $grid.Rows.Clear() }
    foreach ($r in @($mapping.registers)) { Add-GridRow $registersGrid @($r.webcheck, $r.gateway, [string]$r.port) }
    foreach ($c in @($mapping.cashiers)) { Add-GridRow $cashiersGrid @($c.webcheck, $c.gateway) }
    foreach ($p in @($mapping.pay_forms)) { Add-GridRow $payFormsGrid @([string]$p.webcheck, [string]$p.gateway) }
}

# Что сейчас в таблицах; нечисловое там, где нужно число, даёт 0 — это поймает проверка.
function Read-Mapping {
    $number = { param($text) $n = 0; if ([int]::TryParse($text, [ref]$n)) { $n } else { 0 } }
    $registers = @(); $cashiers = @(); $payForms = @()
    foreach ($cells in (Get-GridRows $registersGrid)) {
        $registers += [pscustomobject]@{ webcheck = $cells[0]; gateway = $cells[1]; port = (& $number $cells[2]) }
    }
    foreach ($cells in (Get-GridRows $cashiersGrid)) {
        $cashiers += [pscustomobject]@{ webcheck = $cells[0]; gateway = $cells[1] }
    }
    foreach ($cells in (Get-GridRows $payFormsGrid)) {
        $payForms += [pscustomobject]@{ webcheck = (& $number $cells[0]); gateway = (& $number $cells[1]) }
    }
    return [pscustomobject]@{ registers = @($registers); cashiers = @($cashiers); pay_forms = @($payForms) }
}

# Добавить строки для того, что встречается в записи и чего в таблицах ещё нет.
function Add-FromSpool {
    $found = Find-SpoolValues $Spool
    $added = 0
    foreach ($fn in $found.registers) {
        if (-not (Test-GridHas $registersGrid $fn)) { Add-GridRow $registersGrid @($fn, '', ''); $added++ }
    }
    foreach ($cashier in $found.cashiers) {
        if (-not (Test-GridHas $cashiersGrid $cashier)) { Add-GridRow $cashiersGrid @($cashier, ''); $added++ }
    }
    foreach ($payForm in $found.pay_forms) {
        # Четыре постоянные формы совпадают сами.
        if ($payForm -gt 4 -and -not (Test-GridHas $payFormsGrid ([string]$payForm))) {
            Add-GridRow $payFormsGrid @([string]$payForm, ''); $added++
        }
    }
    return [pscustomobject]@{ added = $added; found = $found }
}

# Проверить и сохранить; возвращает список ошибок (пустой — сохранено).
function Save-FromForm {
    # Незавершённое редактирование ячейки должно попасть в таблицу.
    foreach ($grid in @($registersGrid, $cashiersGrid, $payFormsGrid)) { [void]$grid.EndEdit() }
    $mapping = Read-Mapping
    $errors = @(Test-RigMapping $mapping)
    if ($errors.Count -eq 0) { Save-RigMapping $SettingsFile $mapping }
    return , $errors
}

$settings = $null
if (Test-Path -LiteralPath $SettingsFile) {
    $settings = [System.IO.File]::ReadAllText($SettingsFile, $Utf8) | ConvertFrom-Json
}
Show-Mapping (Get-RigMapping $settings) 0

$findButton.Add_Click({
        if (-not (Test-Path -LiteralPath $Spool)) {
            [void][System.Windows.Forms.MessageBox]::Show("Папки записи прослойки нет:`n$Spool`n`nПрослойка установлена (setup.cmd)? 1С уже работала с кассой после установки?", $form.Text, 'OK', 'Warning')
            return
        }
        $result = Add-FromSpool
        $status.Text = "В записи: касс $($result.found.registers.Count), кассиров $($result.found.cashiers.Count), форм оплаты $($result.found.pay_forms.Count). Добавлено строк: $($result.added)."
    })

$saveButton.Add_Click({
        $errors = Save-FromForm
        if ($errors.Count -gt 0) {
            [void][System.Windows.Forms.MessageBox]::Show(($errors -join "`n"), 'Не сохранено', 'OK', 'Warning')
            return
        }
        [void][System.Windows.Forms.MessageBox]::Show("Сохранено.`n`nЗеркало возьмёт новые соответствия при следующем запуске: остановите его (Ctrl+C) и запустите mirror-start.cmd.`n`nТестовые кассы, добавленные здесь, должны быть заведены в шлюзе.", $form.Text, 'OK', 'Information')
        $form.Close()
    })
$cancelButton.Add_Click({ $form.Close() })

if ($SelfTest) {
    # Без показа окна: таблицы строятся, запись находится, сохранение читается обратно.
    $registersGrid.Rows.Clear(); $cashiersGrid.Rows.Clear(); $payFormsGrid.Rows.Clear()
    $fromSpool = Add-FromSpool
    Add-GridRow $registersGrid @('4000000001', '4000000101', '18080')
    Add-GridRow $registersGrid @(' 4000000002 ', '4000000102', '18081')
    Add-GridRow $cashiersGrid @('7', '3000000001')
    Add-GridRow $payFormsGrid @('5', '5')
    Add-GridRow $payFormsGrid @('', '')
    $bad = Read-Mapping
    $bad.registers += [pscustomobject]@{ webcheck = '4000000001'; gateway = '4000000101'; port = 18080 }
    $badErrors = @(Test-RigMapping $bad)
    # Строки, найденные в записи, без правого столбца сохранить нельзя — убрать их для успешного сохранения.
    $pending = 0
    foreach ($cells in (Get-GridRows $registersGrid)) { if ($cells[1] -eq '') { $pending++ } }
    for ($i = $registersGrid.Rows.Count - 1; $i -ge 0; $i--) {
        $row = $registersGrid.Rows[$i]
        if (-not $row.IsNewRow -and ([string]$row.Cells[1].Value).Trim() -eq '') { $registersGrid.Rows.RemoveAt($i) }
    }
    for ($i = $cashiersGrid.Rows.Count - 1; $i -ge 0; $i--) {
        $row = $cashiersGrid.Rows[$i]
        if (-not $row.IsNewRow -and ([string]$row.Cells[1].Value).Trim() -eq '') { $cashiersGrid.Rows.RemoveAt($i) }
    }
    for ($i = $payFormsGrid.Rows.Count - 1; $i -ge 0; $i--) {
        $row = $payFormsGrid.Rows[$i]
        if (-not $row.IsNewRow -and ([string]$row.Cells[1].Value).Trim() -eq '') { $payFormsGrid.Rows.RemoveAt($i) }
    }
    if ($Screenshot) {
        $form.Show()
        [System.Windows.Forms.Application]::DoEvents()
        $bitmap = New-Object System.Drawing.Bitmap $form.Width, $form.Height
        $form.DrawToBitmap($bitmap, (New-Object System.Drawing.Rectangle 0, 0, $form.Width, $form.Height))
        $bitmap.Save($Screenshot, [System.Drawing.Imaging.ImageFormat]::Png)
        $bitmap.Dispose()
        $form.Hide()
    }
    $errors = Save-FromForm
    $back = Get-RigMapping ([System.IO.File]::ReadAllText($SettingsFile, $Utf8) | ConvertFrom-Json)
    [pscustomobject]@{
        tabs              = $tabs.TabPages.Count
        spool_registers   = @($fromSpool.found.registers)
        spool_cashiers    = @($fromSpool.found.cashiers)
        spool_pay_forms   = @($fromSpool.found.pay_forms)
        spool_rows_added  = $fromSpool.added
        pending_registers = $pending
        duplicate_errors  = $badErrors.Count
        save_errors       = @($errors)
        saved_registers   = @($back.registers | ForEach-Object { "$($_.webcheck)=$($_.gateway)@$($_.port)" })
        saved_cashiers    = @($back.cashiers | ForEach-Object { "$($_.webcheck)=$($_.gateway)" })
        saved_pay_forms   = @($back.pay_forms | ForEach-Object { "$($_.webcheck)=$($_.gateway)" })
        mirror_arguments  = @(Get-MirrorMapArguments $back)
    } | ConvertTo-Json -Depth 4
    $form.Dispose()
    exit 0
}

[void]$form.ShowDialog()
$form.Dispose()
