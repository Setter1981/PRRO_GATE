# Reference vectors for the gateway's tax rounding: WebCheck's own arithmetic, re-run as is.
#
# Reproduces two decompiled WebCheck routines on the REAL .NET Framework (run it with Windows
# PowerShell 5.1, not PowerShell 7 — .NET Core formats doubles differently):
#   All.TaxAmountBig(amount, rate)   All.cs:1094   rate * (amount / (100 + rate))
#   All.Bablo(double)                All.cs:1251   ToString(), then Strings.FormatNumber at 9, 8, ... 2 decimals
# Output lines: rate;sum_kopecks;tax_kopecks. rust/prro/tests/goldens/webcheck_tax_rounding.tsv is a sample.
#
#   powershell.exe -NoProfile -ExecutionPolicy Bypass -File tax_rounding_vectors.ps1 -Out vectors.txt [-Sums sums.txt]
param([Parameter(Mandatory = $true)][string]$Out, [string]$Sums = '')

Add-Type -AssemblyName Microsoft.VisualBasic
$sep = [System.Globalization.CultureInfo]::CurrentCulture.NumberFormat.NumberDecimalSeparator
$inv = [System.Globalization.CultureInfo]::InvariantCulture

function Bablo([double]$v) {
  $e = $v.ToString()
  if ($sep -eq '.') { $e = $e.Replace(',', '.') } else { $e = $e.Replace('.', ',') }
  if ([Microsoft.VisualBasic.Information]::IsNumeric($e)) {
    foreach ($n in 9, 8, 7, 6, 5, 4, 3, 2) { $e = [Microsoft.VisualBasic.Strings]::FormatNumber($e, $n) }
    $e = $e.Replace(',', '.')
  } else { $e = '0.00' }
  return ($e -replace '[\s ]', '')
}
function TaxAmountBig([double]$amount, [double]$pr) { $num = 100.0 + $pr; $num = $amount / $num; return $pr * $num }

$sumList = if ($Sums) { [System.IO.File]::ReadAllLines($Sums) | Where-Object { $_.Length -gt 0 } } else { 1..12000 | ForEach-Object { $_.ToString() } }
$text = New-Object System.Text.StringBuilder
[void]$text.AppendLine('# clr=' + [Environment]::Version + ' decimal_separator=' + $sep)
foreach ($line in $sumList) {
  $amount = [double]([decimal]::Parse($line, $inv) / 100)
  foreach ($pr in 20.0, 7.0, 14.0, 5.0, 7.5) {
    $t = Bablo (TaxAmountBig $amount $pr)
    [void]$text.AppendLine($pr.ToString($inv) + ';' + $line + ';' + $t.Replace('.', ''))
  }
}
[System.IO.File]::WriteAllText($Out, $text.ToString())
