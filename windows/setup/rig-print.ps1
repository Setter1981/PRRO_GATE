# Служба печати: на каком адресе она слушает, как к ней обратиться с этого компьютера и какое
# правило брандмауэра Windows ей нужно. Подключается из rehearsal.ps1.
#
# Только функции — ничего не делает при загрузке и ничего не трогает: решает по переданным данным.
# Так это и проверяется (tests/answer-mode-tests.ps1).

# Имя правила брандмауэра: по нему его находят, заменяют и убирают. Другого правила с этим именем
# быть не должно — netsh убирает все сразу.
$PrintFirewallRule = 'PrroPrintService'

# Адрес службы печати из её настроек (строка listen, «адрес:порт»); по умолчанию — её обычный.
function Get-PrintListen([string]$toml) {
    foreach ($line in ($toml -split "`r?`n")) {
        if ($line -match '^\s*listen\s*=\s*["'']([^"'']+)["'']') { return $Matches[1] }
        if ($line -match '^\s*\[') { break }
    }
    return '127.0.0.1:9120'
}

# «адрес:порт» по частям: { ip, port }; не адрес с портом — $null (служба с таким не запустится).
function Split-PrintListen([string]$listen) {
    if (-not ($listen -match '^\[?([0-9A-Fa-f:.%]+?)\]?:([0-9]{1,5})$')) { return $null }
    $address = $Matches[1]
    $port = [int]$Matches[2]
    $ip = $null
    if (-not [Net.IPAddress]::TryParse($address, [ref]$ip) -or $port -gt 65535) { return $null }
    return [pscustomobject]@{ ip = $ip; port = $port }
}

# Только ли этот компьютер достаёт до адреса (127.0.0.1, ::1).
function Test-PrintLoopback([string]$listen) {
    $parts = Split-PrintListen $listen
    return ($null -ne $parts -and [Net.IPAddress]::IsLoopback($parts.ip))
}

# Адрес службы печати для программ этого компьютера. «Все адреса» (0.0.0.0, ::) — это где
# слушать; обратиться по такому адресу нельзя, поэтому для них — 127.0.0.1 и ::1.
function Get-PrintServiceUrl([string]$toml) {
    $listen = Get-PrintListen $toml
    $parts = Split-PrintListen $listen
    if ($null -ne $parts) {
        if ($parts.ip.Equals([Net.IPAddress]::Any)) { $listen = "127.0.0.1:$($parts.port)" }
        elseif ($parts.ip.Equals([Net.IPAddress]::IPv6Any)) { $listen = "[::1]:$($parts.port)" }
    }
    return "http://$listen"
}

# Параметры netsh для нашего правила: show (есть ли оно), delete, add. netsh, а не
# New-NetFirewallRule: того нет до Windows 8, а netsh advfirewall есть с Vista.
# add: входящие соединения TCP на порт службы, только к её программе, в сетях «Доменная» и «Частная».
function Get-PrintFirewallArguments([string]$what, [string]$exe = '', [int]$port = 0) {
    $arguments = @('advfirewall', 'firewall', $what, 'rule', "name=$PrintFirewallRule")
    if ($what -eq 'add') {
        $arguments += @('dir=in', 'action=allow', 'enable=yes', 'profile=domain,private', 'protocol=TCP', "localport=$port", "program=$exe",
            'description=PRRO print service: lets other computers print here. Added by print-service-on.cmd, removed by print-service-off.cmd')
    }
    return $arguments
}

# Поставлена ли служба этим комплектом: в её команде наша программа и наш файл настроек. Чужую
# (поставленную руками, с другими настройками) комплект не перезапускает.
function Test-PrintServiceIsOurs([string]$command, [string]$exe, [string]$config) {
    foreach ($part in @($exe, $config)) {
        if ($command.IndexOf($part, [StringComparison]::OrdinalIgnoreCase) -lt 0) { return $false }
    }
    return $true
}
