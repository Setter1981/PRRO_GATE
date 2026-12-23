<#
.SYNOPSIS
  Check the tee DLL on this PC WITHOUT installing it and WITHOUT touching WebCheck.

.DESCRIPTION
  Loads PrroWebCheckTee.dll into this PowerShell process (.NET Framework 4.x - the runtime 1C
  will load it into), wraps a stand-in object instead of the real WebCheck, makes a few calls
  and checks what came back and what was recorded - for each of the tee's four classes. The
  spool goes to a temporary folder that is removed at the end; the heartbeat's timer is kept
  off (and its folder pointed at a temporary one too), so no heartbeat file is written.

  Changes nothing: no registry, no %ProgramData%, no COM registration. Needs no Administrator
  rights. What it does NOT check: creating the real WebCheck object through COM - that
  happens for the first time when 1C starts after install.ps1.

.PARAMETER TeeDll
  Path to PrroWebCheckTee.dll. Default: next to this script.
#>
[CmdletBinding()]
param(
    [string]$TeeDll = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# PowerShell 2.0 (the newest for Windows Vista) runs on .NET 2.0, which cannot load a .NET 4 DLL
# at all (and has no ConvertFrom-Json). README, "Old Windows": what to do instead.
if ([Environment]::Version.Major -lt 4) {
    throw "smoke.ps1 needs a PowerShell on .NET 4 (PowerShell 3.0 or newer); this is .NET $([Environment]::Version). Run it with the same DLL on another PC. Nothing was changed."
}

if ([string]::IsNullOrWhiteSpace($TeeDll)) {
    $TeeDll = Join-Path $PSScriptRoot 'PrroWebCheckTee.dll'
}
$TeeDll = (Resolve-Path -LiteralPath $TeeDll).Path

$failures = 0
function Check([string]$what, [bool]$ok) {
    if ($ok) { Write-Host "  ok    $what" }
    else { Write-Host "  FAIL  $what"; $script:failures++ }
}

Add-Type -TypeDefinition @'
public class PrroTeeSmokeStandIn
{
    public object CheckLine = "check-line";
    public object ServerSetGet = "server-set-get";
    public string LastArgument;
    public bool FiscalReceipt(string strXML) { LastArgument = strXML; return strXML == "<ok/>"; }
    public string StatusBarXML() { return "<status/>"; }
    public bool SetSignSettings(string strXML) { LastArgument = strXML; return true; }
    public bool OpenShift(string strXML) { throw new System.InvalidOperationException("boom"); }
}

// A stand-in for the server variant's class (WebCheckServer.ClassFiscal): StatusBarXML takes an
// argument, the ...EX methods hand a result back through a ref string.
public class PrroTeeSmokeServerStandIn
{
    public string LastArgument;
    public bool FiscalReceipt(string strFN) { LastArgument = strFN; return strFN == "<ok/>"; }
    public string StatusBarXML(string strFN) { return "<status fn='" + strFN + "'/>"; }
    public bool GetCheckEX(string strFN, ref string xmlS) { LastArgument = xmlS; xmlS = "<check fn='" + strFN + "' num='17'/>"; return true; }
    public bool SetSignSettings(string strFN) { LastArgument = strFN; return true; }
    public bool OpenShift(string strFN) { throw new System.InvalidOperationException("server boom"); }
}

// A stand-in for the answering service (`prro-webcheck-mirror answer`): one connection, one
// ready answer, the request kept.
public class PrroTeeSmokeService
{
    private readonly System.Net.Sockets.TcpListener _listener = new System.Net.Sockets.TcpListener(System.Net.IPAddress.Loopback, 0);
    private readonly byte[] _answer;
    public volatile string Request = "";
    public PrroTeeSmokeService(string answer)
    {
        byte[] body = System.Text.Encoding.UTF8.GetBytes(answer);
        byte[] head = System.Text.Encoding.ASCII.GetBytes("HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: " + body.Length + "\r\nConnection: close\r\n\r\n");
        _answer = new byte[head.Length + body.Length];
        head.CopyTo(_answer, 0);
        body.CopyTo(_answer, head.Length);
        _listener.Start();
        System.Threading.Thread thread = new System.Threading.Thread(Serve);
        thread.IsBackground = true;
        thread.Start();
    }
    public int Port { get { return ((System.Net.IPEndPoint)_listener.LocalEndpoint).Port; } }
    private void Serve()
    {
        using (System.Net.Sockets.TcpClient client = _listener.AcceptTcpClient())
        using (System.Net.Sockets.NetworkStream stream = client.GetStream())
        {
            _listener.Stop();
            string text = "";
            byte[] buffer = new byte[8192];
            // The request's JSON ends with "]}".
            while (!text.EndsWith("]}"))
            {
                int read = stream.Read(buffer, 0, buffer.Length);
                if (read == 0) { break; }
                text += System.Text.Encoding.UTF8.GetString(buffer, 0, read);
            }
            Request = text;
            stream.Write(_answer, 0, _answer.Length);
        }
    }
}

// A stand-in for the equipment-driver add-in (vk_WebCheck): its OWN declarations of the two
// 1C add-in interfaces (same IIDs), IInitDone implemented explicitly, results handed back
// through the parameters.
namespace PrroTeeSmokeAddIn
{
    [System.Runtime.InteropServices.Guid("AB634001-F13D-11d0-A459-004095E1DAEA")]
    public interface IInitDone
    {
        void Init(object pConnection);
        void Done();
        void GetInfo(ref object[] pInfo);
    }

    [System.Runtime.InteropServices.Guid("AB634003-F13D-11d0-A459-004095E1DAEA")]
    public interface ILanguageExtender
    {
        void RegisterExtensionAs(ref string bstrExtensionName);
        void GetNProps(ref int plProps);
        void FindProp(string bstrPropName, ref int plPropNum);
        void GetPropName(int lPropNum, int lAliasNum, ref string pbstrPropName);
        void GetPropVal(int lPropNum, ref object pvarPropVal);
        void SetPropVal(int lPropNum, ref object varPropVal);
        void IsPropReadable(int lPropNum, ref bool pboolPropRead);
        void IsPropWritable(int lPropNum, ref bool pboolPropWrite);
        void GetNMethods(ref int plMethods);
        void FindMethod(string bstrMethodName, ref int plMethodNum);
        void GetMethodName(int lMethodNum, int lAliasNum, ref string pbstrMethName);
        void GetNParams(int lMethodNum, ref int plParams);
        void GetParamDefValue(int lMethodNum, int lParamNum, ref object pvarParamDefValue);
        void HasRetVal(int lMethodNum, ref bool pboolRetValue);
        void CallAsProc(int lMethodNum, ref System.Array paParams);
        void CallAsFunc(int lMethodNum, ref object pvarRetValue, ref System.Array paParams);
    }

    public class StandIn : IInitDone, ILanguageExtender
    {
        public string LastValue;
        public bool Initialised;
        void IInitDone.Init(object pConnection) { Initialised = true; }
        void IInitDone.Done() { }
        void IInitDone.GetInfo(ref object[] pInfo) { pInfo = new object[] { "0300" }; }
        public void RegisterExtensionAs(ref string bstrExtensionName) { bstrExtensionName = "vk_WebCheck"; }
        public void GetNProps(ref int plProps) { plProps = 1; }
        public void FindProp(string bstrPropName, ref int plPropNum) { plPropNum = 0; }
        public void GetPropName(int lPropNum, int lAliasNum, ref string pbstrPropName) { pbstrPropName = "FN"; }
        public void GetPropVal(int lPropNum, ref object pvarPropVal) { pvarPropVal = ""; }
        public void SetPropVal(int lPropNum, ref object varPropVal) { }
        public void IsPropReadable(int lPropNum, ref bool pboolPropRead) { pboolPropRead = true; }
        public void IsPropWritable(int lPropNum, ref bool pboolPropWrite) { pboolPropWrite = true; }
        public void GetNMethods(ref int plMethods) { plMethods = 19; }
        public void FindMethod(string bstrMethodName, ref int plMethodNum) { plMethodNum = bstrMethodName == "OpenShift" ? 5 : 0; }
        public void GetMethodName(int lMethodNum, int lAliasNum, ref string pbstrMethName) { pbstrMethName = "M"; }
        public void GetNParams(int lMethodNum, ref int plParams) { plParams = 2; }
        public void GetParamDefValue(int lMethodNum, int lParamNum, ref object pvarParamDefValue) { }
        public void HasRetVal(int lMethodNum, ref bool pboolRetValue) { pboolRetValue = true; }
        public void CallAsProc(int lMethodNum, ref System.Array paParams) { }
        public void CallAsFunc(int lMethodNum, ref object pvarRetValue, ref System.Array paParams)
        {
            LastValue = System.Convert.ToString(paParams.GetValue(1));
            if (lMethodNum == 5)
            {
                paParams.SetValue("<inputparameters><parameters fn='4000000001' operatorid='3123456789'/></inputparameters>", 1);
            }
            pvarRetValue = true;
        }
    }
}
'@

$spool = Join-Path ([IO.Path]::GetTempPath()) ('prro-tee-smoke-' + [Guid]::NewGuid().ToString('N'))
$companions = $spool + '-companions'
$env:PRRO_WEBCHECK_TEE_SPOOL = $spool
$env:PRRO_WEBCHECK_TEE_COMPANIONS = $companions
try {
    Write-Host "Runtime: .NET $([Environment]::Version), $([IntPtr]::Size * 8)-bit process"
    $assembly = [Reflection.Assembly]::LoadFile($TeeDll)
    # The first recorded call would start the heartbeat's timer (Heartbeat.cs), which writes the
    # heartbeat file - on this PC, for this PowerShell. Kept off; before any call.
    $assembly.GetType('PrroWebCheckTee.Heartbeat', $true).GetField('TimerEnabled', [Reflection.BindingFlags]'NonPublic, Static').SetValue($null, $false)
    $type = $assembly.GetType('PrroWebCheckTee.ClassFiscalTee', $true)
    $flags = [Reflection.BindingFlags]'NonPublic, Instance'
    $ctor = $type.GetConstructor($flags, $null, [Type[]]@([object]), $null)
    $standIn = New-Object PrroTeeSmokeStandIn
    # .PSObject.BaseObject: hand the tee the object itself, not PowerShell's wrapper around it.
    $tee = $ctor.Invoke([object[]]@(, $standIn.PSObject.BaseObject))

    Check 'a call returns the real answer (true)'  ($tee.FiscalReceipt('<ok/>') -eq $true)
    Check 'a call returns the real answer (false)' ($tee.FiscalReceipt('<no/>') -eq $false)
    Check 'a string answer comes back unchanged'   ($tee.StatusBarXML() -eq '<status/>')

    $secret = 'S3cr3t-P@ss'
    $xml = "<InputParameters><Parameters fn='4000000001' KeyPass='$secret'/></InputParameters>"
    Check 'SetSignSettings is forwarded' ($tee.SetSignSettings($xml) -eq $true)
    Check 'the real object received the password unchanged' ($standIn.LastArgument -eq $xml)

    $thrown = $null
    try { [void]$tee.OpenShift('<x/>') } catch { $thrown = $_.Exception }
    while ($null -ne $thrown -and $null -ne $thrown.InnerException) { $thrown = $thrown.InnerException }
    Check "the real object's exception reaches the caller" (($null -ne $thrown) -and ($thrown -is [InvalidOperationException]) -and ($thrown.Message -eq 'boom'))

    $files = @(Get-ChildItem -LiteralPath $spool -Filter 'calls-*.jsonl' -ErrorAction SilentlyContinue)
    Check 'one spool file was created' ($files.Count -eq 1)
    if ($files.Count -eq 1) {
        $text = [IO.File]::ReadAllText($files[0].FullName, [Text.Encoding]::UTF8)
        $lines = @($text -split "`n" | Where-Object { $_ -ne '' })
        Check 'five calls were recorded, one line each' ($lines.Count -eq 5)
        $verbs = @($lines | ForEach-Object { ($_ | ConvertFrom-Json).verb })
        Check 'in the order they were made' (($verbs -join ',') -eq 'FiscalReceipt,FiscalReceipt,StatusBarXML,SetSignSettings,OpenShift')
        Check 'the key password is NOT in the spool' (-not $text.Contains($secret))
        Check 'the fiscal number is in the spool' ($text.Contains('4000000001'))
        Check 'the failed call carries its error' ((($lines[4] | ConvertFrom-Json).error) -eq 'System.InvalidOperationException: boom')
    }

    # --- the second entry point: the equipment-driver add-in -------------------------------
    $vkType = $assembly.GetType('PrroWebCheckTee.VkWebCheckTee', $true)
    $vkCtor = $vkType.GetConstructor($flags, $null, [Type[]]@([object]), $null)
    $vkStandIn = New-Object PrroTeeSmokeAddIn.StandIn
    $vk = $vkCtor.Invoke([object[]]@(, $vkStandIn.PSObject.BaseObject))

    $vk.Init($null)
    Check 'add-in: Init reaches the real add-in through its own interface' ($vkStandIn.Initialised)
    [string]$extension = ''
    $vk.RegisterExtensionAs([ref]$extension)
    Check 'add-in: a by-ref result comes back' ($extension -eq 'vk_WebCheck')
    [int]$number = 0
    $vk.FindMethod('OpenShift', [ref]$number)
    Check 'add-in: FindMethod is forwarded' ($number -eq 5)

    [object]$returned = $null
    [Array]$parameters = [object[]]@('dev-1', "<InputParameters><Parameters CashierVATIN='3123456789'/></InputParameters>")
    $vk.CallAsFunc($number, [ref]$returned, [ref]$parameters)
    Check 'add-in: a method call returns the real answer' ($returned -eq $true)
    Check 'add-in: the parameters come back as the add-in left them' ([string]$parameters.GetValue(1) -like "*operatorid='3123456789'*")

    [object]$ok = $null
    [Array]$setting = [object[]]@('keypass', $secret)
    $vk.CallAsFunc(0, [ref]$ok, [ref]$setting)
    Check 'add-in: the real add-in received the password unchanged' ($vkStandIn.LastValue -eq $secret)

    $text = [IO.File]::ReadAllText($files[0].FullName, [Text.Encoding]::UTF8)
    $lines = @($text -split "`n" | Where-Object { $_ -ne '' })
    Check 'add-in: two more calls were recorded' ($lines.Count -eq 7)
    if ($lines.Count -eq 7) {
        $call = $lines[5] | ConvertFrom-Json
        Check 'add-in: recorded as AddIn.Call with the method number and the name 1C used' (($call.verb -eq 'AddIn.Call') -and ($call.args[0] -eq '5') -and ($call.args[1] -eq 'OpenShift'))
        Check 'add-in: the after-call parameters are recorded' ($call.out[1] -like "*operatorid='3123456789'*")
        Check 'add-in: the key password is NOT in the spool' (-not $text.Contains($secret))
    }

    # --- the third entry point: the server variant's class WebCheckServer.ClassFiscal ------
    $srvType = $assembly.GetType('PrroWebCheckTee.ClassFiscalServerTee', $true)
    $srvCtor = $srvType.GetConstructor($flags, $null, [Type[]]@([object]), $null)
    $srvStandIn = New-Object PrroTeeSmokeServerStandIn
    $srv = $srvCtor.Invoke([object[]]@(, $srvStandIn.PSObject.BaseObject))

    Check 'server: a call returns the real answer' ($srv.FiscalReceipt('<ok/>') -eq $true)
    Check 'server: StatusBarXML gets its argument and its answer comes back' ($srv.StatusBarXML('4000000001') -eq "<status fn='4000000001'/>")
    [string]$found = '<in/>'
    Check 'server: a ref method returns the real answer' ($srv.GetCheckEX('4000000001', [ref]$found) -eq $true)
    Check 'server: the real object received the incoming ref value' ($srvStandIn.LastArgument -eq '<in/>')
    Check 'server: what the real object left in the ref parameter comes back' ($found -eq "<check fn='4000000001' num='17'/>")
    Check 'server: SetSignSettings is forwarded' ($srv.SetSignSettings($xml) -eq $true)
    Check 'server: the real object received the password unchanged' ($srvStandIn.LastArgument -eq $xml)
    $thrown = $null
    try { [void]$srv.OpenShift('<x/>') } catch { $thrown = $_.Exception }
    while ($null -ne $thrown -and $null -ne $thrown.InnerException) { $thrown = $thrown.InnerException }
    Check "server: the real object's exception reaches the caller" (($null -ne $thrown) -and ($thrown -is [InvalidOperationException]) -and ($thrown.Message -eq 'server boom'))

    # --- the fourth entry point: the server variant's add-in -------------------------------
    $vksType = $assembly.GetType('PrroWebCheckTee.VkWebCheckServerTee', $true)
    $vksCtor = $vksType.GetConstructor($flags, $null, [Type[]]@([object]), $null)
    $vksStandIn = New-Object PrroTeeSmokeAddIn.StandIn
    $vks = $vksCtor.Invoke([object[]]@(, $vksStandIn.PSObject.BaseObject))

    $vks.Init($null)
    Check 'server add-in: Init reaches the real add-in through its own interface' ($vksStandIn.Initialised)
    [string]$extension = ''
    $vks.RegisterExtensionAs([ref]$extension)
    Check 'server add-in: a by-ref result comes back' ($extension -eq 'vk_WebCheck')
    [int]$number = 0
    $vks.FindMethod('OpenShift', [ref]$number)
    Check 'server add-in: FindMethod is forwarded' ($number -eq 5)
    [object]$returned = $null
    [Array]$parameters = [object[]]@('dev-1', "<InputParameters><Parameters CashierVATIN='3123456789'/></InputParameters>")
    $vks.CallAsFunc($number, [ref]$returned, [ref]$parameters)
    Check 'server add-in: a method call returns the real answer' ($returned -eq $true)
    Check 'server add-in: the parameters come back as the add-in left them' ([string]$parameters.GetValue(1) -like "*operatorid='3123456789'*")
    [object]$ok = $null
    [Array]$setting = [object[]]@('keypass', $secret)
    $vks.CallAsFunc(0, [ref]$ok, [ref]$setting)
    Check 'server add-in: the real add-in received the password unchanged' ($vksStandIn.LastValue -eq $secret)

    $text = [IO.File]::ReadAllText($files[0].FullName, [Text.Encoding]::UTF8)
    $lines = @($text -split "`n" | Where-Object { $_ -ne '' })
    Check 'server: seven more calls were recorded' ($lines.Count -eq 14)
    if ($lines.Count -eq 14) {
        $server = @($lines[7..13] | ForEach-Object { $_ | ConvertFrom-Json })
        Check 'server: recorded under their own verbs' ((($server | ForEach-Object { $_.verb }) -join ',') -eq 'Server.FiscalReceipt,Server.StatusBarXML,Server.GetCheckEX,Server.SetSignSettings,Server.OpenShift,AddIn.Server.Call,AddIn.Server.Call')
        Check 'server: StatusBarXML is recorded with its argument and its answer' (($server[1].args[0] -eq '4000000001') -and ($server[1].ret -eq "<status fn='4000000001'/>"))
        Check 'server: a plain call has no out' ($null -eq $server[0].PSObject.Properties['out'])
        Check 'server: the ref call is recorded with the value going in and all parameters after' (($server[2].args[1] -eq '<in/>') -and ($server[2].out[0] -eq '4000000001') -and ($server[2].out[1] -eq "<check fn='4000000001' num='17'/>"))
        Check 'server: the failed call carries its error' ($server[4].error -eq 'System.InvalidOperationException: server boom')
        Check 'server add-in: recorded with the method number and the name 1C used' (($server[5].args[0] -eq '5') -and ($server[5].args[1] -eq 'OpenShift'))
        Check 'server: the key password is NOT in the spool' (-not $text.Contains($secret))
    }

    # --- the equipment add-in answered from the gateway (AddInMode = answer) ---------------
    $static = [Reflection.BindingFlags]'Public, Static'
    $behind = $assembly.GetType('PrroWebCheckTee.AddInMode', $true).GetMethod('Behind', $static)
    # ProcessCheck's answer: a number, a boolean and a Cyrillic text among the parameters.
    $service = New-Object PrroTeeSmokeService ('{"v":1,"ret":true,"params":["4000000001",false,"<CheckPackage/>",17,3,"AbCd",' + '"\u0427\u0435\u043a"' + '],"error":null}')
    $answering = $vkCtor.Invoke([object[]]@(, $behind.Invoke($null, [object[]]@('answer', "http://127.0.0.1:$($service.Port)"))))
    [int]$number = 0
    $answering.FindMethod('processcheck', [ref]$number)
    Check 'answer mode: the class knows the methods itself' ($number -eq 14)
    [object]$ok = $null
    [Array]$setting = [object[]]@('keypass', $secret)
    $answering.CallAsFunc(0, [ref]$ok, [ref]$setting)
    Check 'answer mode: the key password is accepted' ($ok -eq $true)
    [object]$returned = $null
    [Array]$parameters = [object[]]@('dev-1', $false, '<CheckPackage/>', 0, 0, '', '')
    $answering.CallAsFunc(14, [ref]$returned, [ref]$parameters)
    Check 'answer mode: a call returns what the service answered' ($returned -eq $true)
    Check 'answer mode: the parameters are the service''s' (($parameters.GetValue(3) -eq 17) -and ($parameters.GetValue(5) -eq 'AbCd') -and ([string]$parameters.GetValue(6) -eq ([string][char]0x427 + [char]0x435 + [char]0x43a)))
    Check 'answer mode: the call was sent whole, with its Windows session' ($service.Request.Contains('"method":14,"name":"ProcessCheck","params":["dev-1",false,"<CheckPackage/>",0,0,"",""]') -and $service.Request.Contains('"ts_session":'))
    Check 'answer mode: the key password was not sent' (-not $service.Request.Contains($secret))
    # The stand-in is gone now: nobody answers.
    $answering.CallAsFunc(14, [ref]$returned, [ref]$parameters)
    Check 'answer mode: without the service a call is false' ($returned -eq $false)
    [Array]$reason = [object[]]@('')
    $answering.CallAsFunc(3, [ref]$returned, [ref]$reason)
    Check 'answer mode: and the last error is 4, in words' (($returned -eq 4) -and ([string]$reason.GetValue(0)).Length -gt 0)
    $text = [IO.File]::ReadAllText($files[0].FullName, [Text.Encoding]::UTF8)
    Check 'answer mode: recorded as before, without the password' ((@($text -split "`n" | Where-Object { $_ -ne '' }).Count -eq 18) -and (-not $text.Contains($secret)))

    Check 'no heartbeat was written' (-not (Test-Path -LiteralPath $companions))
} finally {
    Remove-Item Env:\PRRO_WEBCHECK_TEE_SPOOL -ErrorAction SilentlyContinue
    Remove-Item Env:\PRRO_WEBCHECK_TEE_COMPANIONS -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $spool) { Remove-Item -LiteralPath $spool -Recurse -Force }
    if (Test-Path -LiteralPath $companions) { Remove-Item -LiteralPath $companions -Recurse -Force }
}

Write-Host ''
if ($failures -gt 0) {
    Write-Host "SMOKE FAILED: $failures check(s)."
    exit 1
}
Write-Host 'Smoke passed. Nothing on this PC was changed.'
