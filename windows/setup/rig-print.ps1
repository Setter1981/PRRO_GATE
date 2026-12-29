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
# add: входящие соединения TCP на порт службы, только к её программе, в сетях «Доменная» и «Частная»;
# $public - ещё и в «Общедоступной» (print-service-on.cmd -PublicNetworks).
function Get-PrintFirewallArguments([string]$what, [string]$exe = '', [int]$port = 0, [bool]$public = $false) {
    $arguments = @('advfirewall', 'firewall', $what, 'rule', "name=$PrintFirewallRule")
    if ($what -eq 'add') {
        $networks = if ($public) { 'domain,private,public' } else { 'domain,private' }
        $arguments += @('dir=in', 'action=allow', 'enable=yes', "profile=$networks", 'protocol=TCP', "localport=$port", "program=$exe",
            'description=PRRO print service: lets other computers print here. Added by print-service-on.cmd, removed by print-service-off.cmd')
    }
    return $arguments
}

# Что сказать, если правило открыто только в «Частной» и «Доменной», а компьютер сейчас в сети,
# которую Windows считает «Общедоступной»: оттуда до службы не достанут, и два выхода. Нет такой сети
# - ни строки. $networks - подключённые сети: { name, index, category }; $command - print-service-on.cmd.
function Get-PublicNetworkLines([object[]]$networks, [string]$command) {
    $public = @($networks | Where-Object { $_.category -eq 'Public' })
    if ($public.Count -eq 0) { return @() }
    $names = @($public | ForEach-Object { "«$($_.name)»" }) -join ', '
    $indexes = @($public | ForEach-Object { $_.index }) -join ','
    return @(
        "Служба печати работает, но из сети $names другие компьютеры до неё НЕ ДОСТАНУТ: Windows считает"
        'эту сеть «Общедоступной», а правило брандмауэра действует только в «Частной» и «Доменной».'
        'Выхода два, нужен один из них:'
        '1. Это ваша собственная сеть (магазина, офиса) - сделайте её «Частной». Вставьте в это окно:'
        "     Set-NetConnectionProfile -InterfaceIndex $indexes -NetworkCategory Private"
        '   Больше ничего запускать не нужно.'
        '2. Оставить сеть как есть и открыть службу и в «Общедоступных» сетях. Вставьте в это окно:'
        "     & '$($command.Replace("'", "''"))' -PublicNetworks"
        '   Тогда печатать сможет любой компьютер ЛЮБОЙ сети, к которой подключат этот.'
    )
}

# Поставлена ли служба этим комплектом: в её команде наша программа и наш файл настроек. Чужую
# (поставленную руками, с другими настройками) комплект не перезапускает.
function Test-PrintServiceIsOurs([string]$command, [string]$exe, [string]$config) {
    foreach ($part in @($exe, $config)) {
        if ($command.IndexOf($part, [StringComparison]::OrdinalIgnoreCase) -lt 0) { return $false }
    }
    return $true
}
