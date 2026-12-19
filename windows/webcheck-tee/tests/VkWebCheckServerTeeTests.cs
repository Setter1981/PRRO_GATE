// The tee in front of the SERVER variant's add-in `AddIn.vk_WebCheckServer`: VkWebCheckTee's own
// code (it derives from it), so it forwards exactly as that one does — and records under its own
// verbs, `AddIn.Server.Call` / `AddIn.Server.SetProp`, because this add-in's method numbers are
// not known to be vk_WebCheck's. The stand-in real add-in is the same FakeVk the client tests
// use (VkWebCheckTeeTests.cs): its own copies of the two interfaces, IInitDone explicit.

using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text.Json;
using PrroWebCheckTee;
using Xunit;

[Collection("spool")]
public class VkWebCheckServerTeeTests : IDisposable
{
    private readonly string _spool;
    private readonly FakeWebCheckAddIn.FakeVk _fake = new FakeWebCheckAddIn.FakeVk();
    private readonly VkWebCheckServerTee _tee;

    public VkWebCheckServerTeeTests()
    {
        _spool = Path.Combine(Path.GetTempPath(), "prro-tee-vk-server-tests-" + Guid.NewGuid().ToString("N"));
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
        _tee = new VkWebCheckServerTee(_fake);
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

    private static string[] Strings(JsonElement array)
    {
        return array.EnumerateArray().Select(e => e.ValueKind == JsonValueKind.Null ? null : e.GetString()).ToArray();
    }

    [Fact]
    public void Each_add_in_tee_records_under_its_own_verbs()
    {
        var client = new VkWebCheckTee(new FakeWebCheckAddIn.FakeVk());

        foreach (VkWebCheckTee tee in new[] { client, _tee })
        {
            Array parameters = new object[] { "dev-1", "<x/>", "", 0, 0 };
            object returned = null;
            tee.CallAsFunc(5, ref returned, ref parameters);
            object value = "4000000001";
            tee.SetPropVal(0, ref value);
        }

        Assert.Equal(
            new[] { "AddIn.Call", "AddIn.SetProp", "AddIn.Server.Call", "AddIn.Server.SetProp" },
            SpoolLines().Select(l => l.GetProperty("verb").GetString()).ToArray());
        Assert.Equal("AddIn.Call", VkWebCheckTee.CallVerb);
        Assert.Equal("AddIn.SetProp", VkWebCheckTee.SetPropVerb);
        Assert.Equal("AddIn.Server.Call", VkWebCheckServerTee.CallVerb);
        Assert.Equal("AddIn.Server.SetProp", VkWebCheckServerTee.SetPropVerb);
    }

    [Fact]
    public void It_answers_1C_through_the_two_add_in_interfaces_as_the_client_add_ins_tee_does()
    {
        Assert.IsAssignableFrom<IInitDone>(_tee);
        Assert.IsAssignableFrom<ILanguageExtender>(_tee);

        var connection = new object();
        _tee.Init(connection);
        object[] info = { null };
        _tee.GetInfo(ref info);
        _tee.Done();
        Assert.Same(connection, _fake.Connection);
        Assert.Equal("0300", info[0]);
        string name = null;
        _tee.RegisterExtensionAs(ref name);
        Assert.Equal("vk_WebCheck", name);
        int n = 0;
        _tee.FindMethod("ОткрытьСмену", ref n);
        Assert.Equal(5, n);
        bool flag = true;
        _tee.HasRetVal(99, ref flag);
        Assert.False(flag);
        Assert.Empty(SpoolLines());

        // A function: the answer and the parameters as the add-in left them come back; the line
        // carries the name 1С looked the method up by, and the parameters before and after.
        Array parameters = new object[] { "dev-1", "<InputParameters><Parameters CashierVATIN=\"3123456789\"/></InputParameters>", "", 0, 0 };
        object returned = null;
        _tee.CallAsFunc(n, ref returned, ref parameters);
        Assert.Equal(true, returned);
        Assert.Equal("4000000001", parameters.GetValue(0));
        // A procedure.
        Array proc = new object[] { "x" };
        _tee.CallAsProc(9, ref proc);
        Assert.Equal("touched", proc.GetValue(0));
        // An array the add-in replaced reaches 1С as the new array.
        Array replaced = new object[] { "a" };
        object answer = null;
        _tee.CallAsFunc(77, ref answer, ref replaced);
        Assert.Equal(42, answer);
        Assert.Equal(new object[] { "replaced" }, replaced.Cast<object>().ToArray());

        List<JsonElement> lines = SpoolLines();
        Assert.Equal(3, lines.Count);
        Assert.All(lines, l => Assert.Equal("AddIn.Server.Call", l.GetProperty("verb").GetString()));
        Assert.Equal(
            new[] { "5", "ОткрытьСмену", "dev-1", "<InputParameters><Parameters CashierVATIN=\"3123456789\"/></InputParameters>", "", "0", "0" },
            Strings(lines[0].GetProperty("args")));
        Assert.Equal(
            new[] { "4000000001", "<inputparameters><parameters fn='4000000001' operatorid='3123456789'/></inputparameters>", "<OutputParameters/>", "0", "0" },
            Strings(lines[0].GetProperty("out")));
        Assert.Equal("true", lines[0].GetProperty("ret").GetString());
        Assert.Equal(new[] { "9", null, "x" }, Strings(lines[1].GetProperty("args")));
        Assert.Equal(new[] { "touched" }, Strings(lines[1].GetProperty("out")));
        Assert.Equal(JsonValueKind.Null, lines[1].GetProperty("ret").ValueKind);
        Assert.Equal(new[] { "replaced" }, Strings(lines[2].GetProperty("out")));
        Assert.Equal("42", lines[2].GetProperty("ret").GetString());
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
        Assert.Equal("AddIn.Server.Call", line.GetProperty("verb").GetString());
        Assert.Equal(JsonValueKind.Null, line.GetProperty("ret").ValueKind);
        Assert.False(line.TryGetProperty("out", out _));
        Assert.StartsWith("System.Runtime.InteropServices.COMException: Помилка компоненти", line.GetProperty("error").GetString());
    }

    [Fact]
    public void The_key_password_passed_as_a_setting_reaches_the_add_in_and_stays_out_of_the_spool()
    {
        const string secret = "S3cr3t-P@ss";
        Array parameters = new object[] { "KeyPass", secret };
        object returned = null;

        _tee.CallAsFunc(0, ref returned, ref parameters);

        Assert.Equal(true, returned);
        Assert.Single(_fake.Seen, s => s.EndsWith("|" + secret, StringComparison.Ordinal));
        string text = string.Concat(Directory.GetFiles(_spool, "calls-*.jsonl").Select(File.ReadAllText));
        Assert.DoesNotContain(secret, text, StringComparison.Ordinal);
        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal("AddIn.Server.Call", line.GetProperty("verb").GetString());
        Assert.Equal(new[] { "0", null, "KeyPass", "***" }, Strings(line.GetProperty("args")));
        Assert.Equal(new[] { "KeyPass", "***" }, Strings(line.GetProperty("out")));
    }

    [Fact]
    public void A_spool_that_cannot_be_written_changes_nothing_for_1C()
    {
        string blocker = Path.Combine(Path.GetTempPath(), "prro-tee-vk-server-blocker-" + Guid.NewGuid().ToString("N"));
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
            Assert.Equal("not a directory", File.ReadAllText(blocker));
        }
        finally
        {
            Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
            File.Delete(blocker);
        }
    }
}
