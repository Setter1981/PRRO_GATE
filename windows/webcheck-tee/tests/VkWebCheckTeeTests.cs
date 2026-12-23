// The add-in tee: 1С's calls through IInitDone / ILanguageExtender reach the real add-in
// unchanged, the by-ref results come back unchanged, and method calls are recorded with their
// parameters before and after.
//
// The stand-in "real add-in" declares ITS OWN copies of the two interfaces (same IIDs,
// different .NET types) and implements IInitDone explicitly with private methods — exactly the
// shape of WebCheck's vk_WebCheck — so the tee's lookup of the interface by IID is what is
// under test, not a convenient cast.

using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text.Json;
using PrroWebCheckTee;
using Xunit;

namespace FakeWebCheckAddIn
{
    [Guid("AB634001-F13D-11d0-A459-004095E1DAEA")]
    public interface IInitDone
    {
        void Init(object pConnection);
        void Done();
        void GetInfo(ref object[] pInfo);
    }

    [Guid("AB634003-F13D-11d0-A459-004095E1DAEA")]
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
        void CallAsProc(int lMethodNum, ref Array paParams);
        void CallAsFunc(int lMethodNum, ref object pvarRetValue, ref Array paParams);
    }

    /// <summary>Behaves like vk_WebCheck where it matters: results go back through the parameters.</summary>
    public class FakeVk : IInitDone, ILanguageExtender
    {
        public readonly List<string> Seen = new List<string>();
        public object Connection;
        public string Fn = "";
        public Exception Throw;

        void IInitDone.Init(object pConnection) { Connection = pConnection; Seen.Add("Init"); }
        void IInitDone.Done() { Seen.Add("Done"); }
        void IInitDone.GetInfo(ref object[] pInfo) { pInfo = new object[] { "0300" }; Seen.Add("GetInfo"); }

        public void RegisterExtensionAs(ref string bstrExtensionName) { bstrExtensionName = "vk_WebCheck"; }
        public void GetNProps(ref int plProps) { plProps = 1; }
        public void FindProp(string bstrPropName, ref int plPropNum) { plPropNum = bstrPropName == "FN" ? 0 : -1; }
        public void GetPropName(int lPropNum, int lAliasNum, ref string pbstrPropName) { pbstrPropName = lAliasNum == 0 ? "FN" : "ФН"; }
        public void GetPropVal(int lPropNum, ref object pvarPropVal) { pvarPropVal = Fn; }
        public void SetPropVal(int lPropNum, ref object varPropVal) { Fn = Convert.ToString(varPropVal); }
        public void IsPropReadable(int lPropNum, ref bool pboolPropRead) { pboolPropRead = true; }
        public void IsPropWritable(int lPropNum, ref bool pboolPropWrite) { pboolPropWrite = lPropNum == 0; }
        public void GetNMethods(ref int plMethods) { plMethods = 19; }
        public void FindMethod(string bstrMethodName, ref int plMethodNum)
        {
            plMethodNum = bstrMethodName == "OpenShift" || bstrMethodName == "ОткрытьСмену" ? 5
                : bstrMethodName == "ProcessCheck" ? 14 : -1;
        }
        public void GetMethodName(int lMethodNum, int lAliasNum, ref string pbstrMethName) { pbstrMethName = "M" + lMethodNum + "/" + lAliasNum; }
        public void GetNParams(int lMethodNum, ref int plParams) { plParams = lMethodNum == 5 ? 5 : 2; }
        public void GetParamDefValue(int lMethodNum, int lParamNum, ref object pvarParamDefValue) { pvarParamDefValue = "def" + lMethodNum + lParamNum; }
        public void HasRetVal(int lMethodNum, ref bool pboolRetValue) { pboolRetValue = lMethodNum != 99; }

        public void CallAsProc(int lMethodNum, ref Array paParams)
        {
            Seen.Add("proc" + lMethodNum);
            if (Throw != null) { throw Throw; }
            paParams.SetValue("touched", 0);
        }

        public void CallAsFunc(int lMethodNum, ref object pvarRetValue, ref Array paParams)
        {
            Seen.Add("func" + lMethodNum + ":" + string.Join("|", paParams.Cast<object>().Select(Convert.ToString)));
            if (Throw != null) { throw Throw; }
            switch (lMethodNum)
            {
                case 0: // SetP(name, value)
                    pvarRetValue = true;
                    break;
                case 5: // OpenShift: the converted XML is written back into parameter 1
                    paParams.SetValue("4000000001", 0);
                    paParams.SetValue("<inputparameters><parameters fn='4000000001' operatorid='3123456789'/></inputparameters>", 1);
                    paParams.SetValue("<OutputParameters/>", 2);
                    pvarRetValue = true;
                    break;
                case 7: // CashInOutcome(deviceId, xml, amount)
                    paParams.SetValue(12.5, 2);
                    pvarRetValue = false;
                    break;
                case 77: // hands back a different array altogether
                    paParams = new object[] { "replaced" };
                    pvarRetValue = 42;
                    break;
                default:
                    pvarRetValue = "v6.0.8";
                    break;
            }
        }
    }
}

[Collection("spool")]
public class VkWebCheckTeeTests : IDisposable
{
    private readonly string _spool;
    private readonly FakeWebCheckAddIn.FakeVk _fake = new FakeWebCheckAddIn.FakeVk();
    private readonly VkWebCheckTee _tee;

    public VkWebCheckTeeTests()
    {
        _spool = Path.Combine(Path.GetTempPath(), "prro-tee-vk-tests-" + Guid.NewGuid().ToString("N"));
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
        _tee = new VkWebCheckTee(_fake);
    }

    public void Dispose()
    {
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", null);
        if (Directory.Exists(_spool))
        {
            Directory.Delete(_spool, true);
        }
    }

    private List<JsonElement> SpoolLines()
    {
        var lines = new List<JsonElement>();
        if (!Directory.Exists(_spool))
        {
            return lines;
        }
        foreach (string file in Directory.GetFiles(_spool, "calls-*.jsonl"))
        {
            foreach (string line in File.ReadAllLines(file))
            {
                using (JsonDocument doc = JsonDocument.Parse(line))
                {
                    lines.Add(doc.RootElement.Clone());
                }
            }
        }
        return lines;
    }

    private string SpoolText()
    {
        return string.Concat(Directory.GetFiles(_spool, "calls-*.jsonl").Select(File.ReadAllText));
    }

    private static string[] Strings(JsonElement array)
    {
        return array.EnumerateArray().Select(e => e.ValueKind == JsonValueKind.Null ? null : e.GetString()).ToArray();
    }

    [Fact]
    public void The_tee_implements_the_two_1C_add_in_interfaces_under_their_iids_and_in_their_order()
    {
        Assert.Equal(new Guid("AB634001-F13D-11d0-A459-004095E1DAEA"), typeof(IInitDone).GUID);
        Assert.Equal(new Guid("AB634003-F13D-11d0-A459-004095E1DAEA"), typeof(ILanguageExtender).GUID);
        Assert.IsAssignableFrom<IInitDone>(_tee);
        Assert.IsAssignableFrom<ILanguageExtender>(_tee);
        // COM calls by vtable slot: the declaration order IS the contract.
        Assert.Equal(
            typeof(FakeWebCheckAddIn.ILanguageExtender).GetMethods().Select(m => m.ToString()).ToArray(),
            typeof(ILanguageExtender).GetMethods().Select(m => m.ToString()).ToArray());
        Assert.Equal(
            typeof(FakeWebCheckAddIn.IInitDone).GetMethods().Select(m => m.ToString()).ToArray(),
            typeof(IInitDone).GetMethods().Select(m => m.ToString()).ToArray());
        Assert.Equal(16, typeof(ILanguageExtender).GetMethods().Length);
    }

    [Fact]
    public void Lifecycle_and_lookup_calls_pass_through_with_their_by_ref_results_and_are_not_recorded()
    {
        var connection = new object();
        _tee.Init(connection);
        object[] info = { null };
        _tee.GetInfo(ref info);
        _tee.Done();
        Assert.Same(connection, _fake.Connection);
        Assert.Equal("0300", info[0]);
        Assert.Equal(new[] { "Init", "GetInfo", "Done" }, _fake.Seen);

        string name = null;
        _tee.RegisterExtensionAs(ref name);
        Assert.Equal("vk_WebCheck", name);
        int n = 0;
        _tee.GetNProps(ref n);
        Assert.Equal(1, n);
        _tee.FindProp("FN", ref n);
        Assert.Equal(0, n);
        _tee.FindProp("nope", ref n);
        Assert.Equal(-1, n);
        _tee.GetPropName(0, 1, ref name);
        Assert.Equal("ФН", name);
        bool flag = false;
        _tee.IsPropReadable(0, ref flag);
        Assert.True(flag);
        _tee.IsPropWritable(3, ref flag);
        Assert.False(flag);
        _tee.GetNMethods(ref n);
        Assert.Equal(19, n);
        _tee.FindMethod("ProcessCheck", ref n);
        Assert.Equal(14, n);
        _tee.GetMethodName(14, 1, ref name);
        Assert.Equal("M14/1", name);
        _tee.GetNParams(5, ref n);
        Assert.Equal(5, n);
        object value = null;
        _tee.GetParamDefValue(5, 2, ref value);
        Assert.Equal("def52", value);
        _tee.HasRetVal(99, ref flag);
        Assert.False(flag);
        _tee.HasRetVal(5, ref flag);
        Assert.True(flag);
        _fake.Fn = "4000000001";
        _tee.GetPropVal(0, ref value);
        Assert.Equal("4000000001", value);

        Assert.Empty(SpoolLines());
    }

    [Fact]
    public void A_method_call_returns_what_the_add_in_returned_and_is_recorded_before_and_after()
    {
        int number = 0;
        _tee.FindMethod("ОткрытьСмену", ref number);
        Array parameters = new object[] { "dev-1", "<InputParameters><Parameters CashierName=\"Іван\" CashierVATIN=\"3123456789\"/></InputParameters>", "", 0, 0 };
        object returned = null;

        _tee.CallAsFunc(number, ref returned, ref parameters);

        Assert.Equal(true, returned);
        Assert.Equal("4000000001", parameters.GetValue(0));
        Assert.Equal("<OutputParameters/>", parameters.GetValue(2));

        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal("AddIn.Call", line.GetProperty("verb").GetString());
        Assert.Equal(
            new[] { "5", "ОткрытьСмену", "dev-1", "<InputParameters><Parameters CashierName=\"Іван\" CashierVATIN=\"3123456789\"/></InputParameters>", "", "0", "0" },
            Strings(line.GetProperty("args")));
        Assert.Equal(
            new[] { "4000000001", "<inputparameters><parameters fn='4000000001' operatorid='3123456789'/></inputparameters>", "<OutputParameters/>", "0", "0" },
            Strings(line.GetProperty("out")));
        Assert.Equal("true", line.GetProperty("ret").GetString());
        Assert.Equal(JsonValueKind.Null, line.GetProperty("error").ValueKind);
    }

    [Fact]
    public void A_method_1C_never_looked_up_is_recorded_by_number_and_non_string_values_are_culture_free()
    {
        Array parameters = new object[] { "dev-1", "<x/>", -3.25 };
        object returned = null;

        _tee.CallAsFunc(7, ref returned, ref parameters);

        Assert.Equal(false, returned);
        Assert.Equal(12.5, parameters.GetValue(2));
        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal(new[] { "7", null, "dev-1", "<x/>", "-3.25" }, Strings(line.GetProperty("args")));
        Assert.Equal(new[] { "dev-1", "<x/>", "12.5" }, Strings(line.GetProperty("out")));
        Assert.Equal("false", line.GetProperty("ret").GetString());
    }

    [Fact]
    public void An_array_the_add_in_replaced_reaches_1C_as_the_new_array()
    {
        Array parameters = new object[] { "a", "b" };
        object returned = null;

        _tee.CallAsFunc(77, ref returned, ref parameters);

        Assert.Equal(42, returned);
        Assert.Equal(new object[] { "replaced" }, parameters.Cast<object>().ToArray());
        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal(new[] { "replaced" }, Strings(line.GetProperty("out")));
        Assert.Equal("42", line.GetProperty("ret").GetString());
    }

    [Fact]
    public void A_procedure_call_is_forwarded_and_recorded_without_a_return_value()
    {
        Array parameters = new object[] { "x" };

        _tee.CallAsProc(9, ref parameters);

        Assert.Equal("touched", parameters.GetValue(0));
        Assert.Equal(new[] { "proc9" }, _fake.Seen);
        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal(new[] { "9", null, "x" }, Strings(line.GetProperty("args")));
        Assert.Equal(new[] { "touched" }, Strings(line.GetProperty("out")));
        Assert.Equal(JsonValueKind.Null, line.GetProperty("ret").ValueKind);
    }

    [Fact]
    public void The_key_password_passed_as_a_setting_reaches_the_add_in_and_stays_out_of_the_spool()
    {
        const string secret = "S3cr3t-P@ss";
        foreach (string name in new[] { "keypass", " KeyPass ", "KEYPASS", "Пароль" })
        {
            Array parameters = new object[] { name, secret };
            object returned = null;
            _tee.CallAsFunc(0, ref returned, ref parameters);
            Assert.Equal(true, returned);
        }
        // An ordinary setting is recorded as it is.
        Array plain = new object[] { "fn", "4000000001" };
        object ok = null;
        _tee.CallAsFunc(0, ref ok, ref plain);

        // The add-in received the real password, four times.
        Assert.Equal(4, _fake.Seen.Count(s => s.EndsWith("|" + secret, StringComparison.Ordinal)));
        string text = SpoolText();
        Assert.DoesNotContain(secret, text, StringComparison.Ordinal);
        List<JsonElement> lines = SpoolLines();
        Assert.Equal(5, lines.Count);
        Assert.Equal(new[] { "0", null, "keypass", "***" }, Strings(lines[0].GetProperty("args")));
        Assert.Equal(new[] { "keypass", "***" }, Strings(lines[0].GetProperty("out")));
        Assert.Equal(new[] { "0", null, "fn", "4000000001" }, Strings(lines[4].GetProperty("args")));
        Assert.Equal(new[] { "fn", "4000000001" }, Strings(lines[4].GetProperty("out")));
    }

    [Fact]
    public void A_setting_that_is_no_password_is_recorded_whole_while_WebCheck_answers()
    {
        // Only the class's other mode leaves every setting's value but the register's out.
        Array parameters = new object[] { "keypath", "C:\\keys\\k.jks" };
        object returned = null;

        _tee.CallAsFunc(0, ref returned, ref parameters);

        Assert.Equal(new[] { "func0:keypath|C:\\keys\\k.jks" }, _fake.Seen);
        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal(new[] { "0", null, "keypath", "C:\\keys\\k.jks" }, Strings(line.GetProperty("args")));
        Assert.Equal(new[] { "keypath", "C:\\keys\\k.jks" }, Strings(line.GetProperty("out")));
    }

    [Fact]
    public void The_add_ins_own_exception_reaches_1C_as_it_was_and_is_recorded()
    {
        var boom = new COMException("Помилка компоненти", unchecked((int)0x80020009));
        _fake.Throw = boom;
        Array parameters = new object[] { "dev-1" };
        object returned = "untouched";

        COMException thrown = Assert.Throws<COMException>(() => _tee.CallAsFunc(14, ref returned, ref parameters));

        Assert.Same(boom, thrown);
        Assert.Equal("untouched", returned);
        Assert.Equal(new object[] { "dev-1" }, parameters.Cast<object>().ToArray());
        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal(JsonValueKind.Null, line.GetProperty("ret").ValueKind);
        Assert.False(line.TryGetProperty("out", out _));
        Assert.StartsWith("System.Runtime.InteropServices.COMException: Помилка компоненти", line.GetProperty("error").GetString());

        Assert.Same(boom, Assert.Throws<COMException>(() => _tee.CallAsProc(9, ref parameters)));
    }

    [Fact]
    public void Setting_the_fiscal_number_property_is_forwarded_and_recorded()
    {
        object value = "4000000001";

        _tee.SetPropVal(0, ref value);

        Assert.Equal("4000000001", _fake.Fn);
        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal("AddIn.SetProp", line.GetProperty("verb").GetString());
        Assert.Equal(new[] { "0", "4000000001" }, Strings(line.GetProperty("args")));
        Assert.False(line.TryGetProperty("out", out _));
    }

    [Fact]
    public void A_spool_that_cannot_be_written_changes_nothing_for_1C()
    {
        string blocker = Path.Combine(Path.GetTempPath(), "prro-tee-vk-blocker-" + Guid.NewGuid().ToString("N"));
        File.WriteAllText(blocker, "not a directory");
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", blocker);
        try
        {
            Array parameters = new object[] { "dev-1", "<x/>", "", 0, 0 };
            object returned = null;
            _tee.CallAsFunc(5, ref returned, ref parameters);
            Assert.Equal(true, returned);
            Assert.Equal("4000000001", parameters.GetValue(0));
            object value = "4000000002";
            _tee.SetPropVal(0, ref value);
            Assert.Equal("4000000002", _fake.Fn);
        }
        finally
        {
            Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
            File.Delete(blocker);
        }
    }
}
