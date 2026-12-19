// The tee in front of the SERVER variant's class `WebCheckServer.ClassFiscal`: the same promise
// as ClassFiscalTee's — 1С's call reaches the real object unchanged, its answer (and what it left
// in a `ref` parameter) reaches 1С unchanged, recording can neither alter nor break either — and
// every line is recorded under `Server.<method>`.
//
// The "real object" is FakeWebCheckServer, generated from the same list as the tee's forwarders.
// The `ref` methods are called late-bound, through reflection, as 1С calls them through
// IDispatch: a test written as a direct `ref` call would not even compile against a tee that
// lost its `ref` — this way such a tee FAILS the tests, it does not hide behind a build error.

using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Text.Json;
using PrroWebCheckTee;
using Xunit;

[Collection("spool")]
public class ClassFiscalServerTeeTests : IDisposable
{
    private readonly string _spool;
    private readonly FakeWebCheckServer _fake = new FakeWebCheckServer();
    private readonly ClassFiscalServerTee _tee;

    public ClassFiscalServerTeeTests()
    {
        _spool = Path.Combine(Path.GetTempPath(), "prro-tee-server-tests-" + Guid.NewGuid().ToString("N"));
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
        _tee = new ClassFiscalServerTee(_fake);
    }

    public void Dispose()
    {
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", null);
        if (Directory.Exists(_spool))
        {
            Directory.Delete(_spool, true);
        }
    }

    private static IEnumerable<MethodInfo> Methods(Type type)
    {
        return type.GetMethods(BindingFlags.Public | BindingFlags.Instance | BindingFlags.DeclaredOnly)
            .Where(m => !m.IsSpecialName)
            .OrderBy(m => m.Name, StringComparer.Ordinal);
    }

    /// <summary>Call a method of the tee late-bound; `args` receives what comes back by ref.</summary>
    private object Invoke(string method, object[] args)
    {
        return typeof(ClassFiscalServerTee).GetMethod(method)
            .Invoke(_tee, BindingFlags.DoNotWrapExceptions, null, args, null);
    }

    private List<JsonElement> SpoolLines()
    {
        var lines = new List<JsonElement>();
        if (!Directory.Exists(_spool))
        {
            return lines;
        }
        foreach (string file in Directory.GetFiles(_spool, "calls-*.jsonl").OrderBy(f => f, StringComparer.Ordinal))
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

    private static readonly string[] ByRefMethods =
        { "GetCashEX", "GetCheckEX", "GetDocumentsByShiftEX", "GetShiftStatusEX", "GetShiftsEX" };

    [Fact]
    public void The_tee_has_exactly_the_methods_of_the_server_class_with_the_same_parameters()
    {
        string Shape(MethodInfo m)
        {
            return m.ReturnType.Name + " " + m.Name + "("
                   + string.Join(", ", m.GetParameters().Select(p =>
                       p.ParameterType.Name + " " + p.Name + (p.HasDefaultValue ? " = \"" + p.DefaultValue + "\"" : "")))
                   + ")";
        }

        string[] tee = Methods(typeof(ClassFiscalServerTee)).Select(Shape).ToArray();
        string[] real = Methods(typeof(FakeWebCheckServer)).Select(Shape).ToArray();

        Assert.Equal(real, tee);
        Assert.Equal(31, tee.Length);
        Assert.Contains("String StatusBarXML(String strFN)", tee);
        Assert.Contains("Boolean FiscalReceipt(String strFN)", tee);
        // The `ref` parameters are `ref` (String&) — in the tee, not only in the list.
        foreach (string name in ByRefMethods)
        {
            Assert.Contains("Boolean " + name + "(String strFN, String& xmlS)", tee);
        }
        Assert.Equal(
            ByRefMethods,
            Methods(typeof(ClassFiscalServerTee))
                .Where(m => m.GetParameters().Any(p => p.ParameterType.IsByRef))
                .Select(m => m.Name)
                .ToArray());
        // The server class has no dialogs and no public fields or properties: nor has the tee.
        Assert.DoesNotContain(tee, s => s.Contains(" Show", StringComparison.Ordinal));
        Assert.Empty(typeof(ClassFiscalServerTee).GetProperties(BindingFlags.Public | BindingFlags.Instance));
        Assert.Empty(typeof(ClassFiscalServerTee).GetFields(BindingFlags.Public | BindingFlags.Instance));
    }

    [Fact]
    public void Every_method_reaches_the_real_object_with_its_arguments_and_its_answer_comes_back()
    {
        int n = 0;
        var made = new List<(string Verb, string[] In, string[] Out)>();
        foreach (MethodInfo method in Methods(typeof(ClassFiscalServerTee)))
        {
            n++;
            ParameterInfo[] parameters = method.GetParameters();
            string[] going = parameters.Select((p, i) => "<" + method.Name + " arg='" + i + "'/>").ToArray();
            bool byRef = parameters.Any(p => p.ParameterType.IsByRef);
            foreach (ParameterInfo p in parameters.Where(p => p.ParameterType.IsByRef))
            {
                _fake.Sets[method.Name + "." + p.Name] = "<left by='" + method.Name + "' in='" + p.Name + "'/>";
            }
            object expected = method.ReturnType == typeof(bool)
                // Alternate, so a tee that answered a constant would be caught on either value.
                ? (object)(n % 2 == 0)
                : "<answer verb='" + method.Name + "'/>";
            _fake.Returns[method.Name] = expected;

            object[] args = going.Cast<object>().ToArray();
            object got = Invoke(method.Name, args);

            FakeWebCheckServer.Seen seen = _fake.Calls.Last();
            Assert.Equal(method.Name, seen.Verb);
            Assert.Equal(going, seen.Arguments);
            Assert.Equal(expected, got);
            string[] back = parameters
                .Select((p, i) => p.ParameterType.IsByRef ? _fake.Sets[method.Name + "." + p.Name] : going[i])
                .ToArray();
            Assert.Equal(back, args.Cast<string>().ToArray());
            made.Add((method.Name, going, byRef ? back : null));
        }

        Assert.Equal(31, n);
        // One call in, one call out: the tee never calls the real object on its own.
        Assert.Equal(31, _fake.Calls.Count);

        List<JsonElement> lines = SpoolLines();
        Assert.Equal(31, lines.Count);
        for (int i = 0; i < lines.Count; i++)
        {
            Assert.Equal("Server." + made[i].Verb, lines[i].GetProperty("verb").GetString());
            Assert.Equal(made[i].In, Strings(lines[i].GetProperty("args")));
            if (made[i].Out == null)
            {
                Assert.False(lines[i].TryGetProperty("out", out _), made[i].Verb);
            }
            else
            {
                Assert.True(lines[i].TryGetProperty("out", out JsonElement outs), made[i].Verb + ": a ref method's line has no out");
                Assert.Equal(made[i].Out, Strings(outs));
            }
        }
        long[] numbers = lines.Select(l => l.GetProperty("n").GetInt64()).ToArray();
        Assert.Equal(numbers.OrderBy(x => x).Distinct().ToArray(), numbers);
    }

    [Fact]
    public void A_ref_method_hands_back_what_the_real_object_left_and_its_line_has_args_and_out()
    {
        const string query = "<InputParameters><Parameters fn='4000000001' uid='u-1'/></InputParameters>";
        const string found = "<check fn='4000000001' num='17'><good name='Хліб' sum='12.50'/></check>";
        _fake.Sets["GetCheckEX.xmlS"] = found;
        _fake.Returns["GetCheckEX"] = true;

        object[] args = { query, "<as-1C-passed/>" };
        Assert.Equal(true, Invoke("GetCheckEX", args));
        // 1С often passes an empty variable.
        object[] empty = { query, null };
        Assert.Equal(true, Invoke("GetCheckEX", empty));

        Assert.Equal(new object[] { query, found }, args);
        Assert.Equal(new object[] { query, found }, empty);
        Assert.Equal(new[] { query, "<as-1C-passed/>" }, _fake.Calls[0].Arguments);
        Assert.Equal(new[] { query, null }, _fake.Calls[1].Arguments);

        List<JsonElement> lines = SpoolLines();
        Assert.Equal(2, lines.Count);
        Assert.Equal("Server.GetCheckEX", lines[0].GetProperty("verb").GetString());
        Assert.Equal(new[] { query, "<as-1C-passed/>" }, Strings(lines[0].GetProperty("args")));
        Assert.True(lines[0].TryGetProperty("out", out JsonElement out0), "a ref method's line has no out");
        Assert.Equal(new[] { query, found }, Strings(out0));
        Assert.Equal("true", lines[0].GetProperty("ret").GetString());
        Assert.Equal(JsonValueKind.Null, lines[0].GetProperty("error").ValueKind);
        Assert.Equal(new[] { query, null }, Strings(lines[1].GetProperty("args")));
        Assert.True(lines[1].TryGetProperty("out", out JsonElement out1), "a ref method's line has no out");
        Assert.Equal(new[] { query, found }, Strings(out1));
    }

    [Fact]
    public void StatusBarXML_is_recorded_with_its_argument_and_the_text_it_returned_and_never_called_by_the_tee()
    {
        const string receipt = "<check fn=\"4000000001\"><good name=\"Хліб\" price=\"12.50\"/></check>";
        const string status = "<OutputParameters><Parameters ErrCode=\"0\" CheckID=\"3040412345\"/></OutputParameters>";
        _fake.Returns["FiscalReceipt"] = true;
        _fake.Returns["StatusBarXML"] = status;

        Assert.True(_tee.FiscalReceipt(receipt));
        Assert.Equal(status, _tee.StatusBarXML("4000000001"));

        Assert.Equal(new[] { "FiscalReceipt", "StatusBarXML" }, _fake.Calls.Select(c => c.Verb).ToArray());
        Assert.Equal(new[] { "4000000001" }, _fake.Calls[1].Arguments);
        List<JsonElement> lines = SpoolLines();
        Assert.Equal(2, lines.Count);
        Assert.Equal("Server.FiscalReceipt", lines[0].GetProperty("verb").GetString());
        Assert.Equal(new[] { receipt }, Strings(lines[0].GetProperty("args")));
        Assert.False(lines[0].TryGetProperty("out", out _));
        Assert.Equal("Server.StatusBarXML", lines[1].GetProperty("verb").GetString());
        Assert.Equal(new[] { "4000000001" }, Strings(lines[1].GetProperty("args")));
        Assert.Equal(status, lines[1].GetProperty("ret").GetString());
        Assert.False(lines[1].TryGetProperty("out", out _));
    }

    [Fact]
    public void The_real_objects_exception_reaches_the_caller_as_it_was_the_ref_parameter_is_untouched_and_it_is_recorded()
    {
        var boom = new InvalidOperationException("server fell over");
        _fake.Throws["GetShiftsEX"] = boom;
        // The stand-in sets its `ref` parameter and THEN throws.
        _fake.Sets["GetShiftsEX.xmlS"] = "<half-done/>";
        var plain = new TimeoutException("dps");
        _fake.Throws["OpenShift"] = plain;

        object[] args = { "<x/>", "<as-1C-passed/>" };
        InvalidOperationException thrown = Assert.Throws<InvalidOperationException>(() => Invoke("GetShiftsEX", args));
        Assert.Same(plain, Assert.Throws<TimeoutException>(() => _tee.OpenShift("<y/>")));

        // The very same exception object, and 1С's variable as 1С passed it.
        Assert.Same(boom, thrown);
        Assert.Equal(new object[] { "<x/>", "<as-1C-passed/>" }, args);
        List<JsonElement> lines = SpoolLines();
        Assert.Equal(2, lines.Count);
        Assert.Equal("Server.GetShiftsEX", lines[0].GetProperty("verb").GetString());
        Assert.Equal(new[] { "<x/>", "<as-1C-passed/>" }, Strings(lines[0].GetProperty("args")));
        Assert.False(lines[0].TryGetProperty("out", out _));
        Assert.Equal(JsonValueKind.Null, lines[0].GetProperty("ret").ValueKind);
        Assert.Equal("System.InvalidOperationException: server fell over", lines[0].GetProperty("error").GetString());
        Assert.Equal("Server.OpenShift", lines[1].GetProperty("verb").GetString());
        Assert.Equal("System.TimeoutException: dps", lines[1].GetProperty("error").GetString());
    }

    [Fact]
    public void A_spool_that_cannot_be_written_changes_nothing_for_the_caller()
    {
        // The spool "directory" is an existing FILE: creating it, and every append, fails.
        string blocker = Path.Combine(Path.GetTempPath(), "prro-tee-server-blocker-" + Guid.NewGuid().ToString("N"));
        File.WriteAllText(blocker, "not a directory");
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", blocker);
        try
        {
            _fake.Returns["FiscalReceipt"] = true;
            _fake.Returns["StatusBarXML"] = "<ok/>";
            _fake.Sets["GetCashEX.xmlS"] = "<cash sum='100.00'/>";
            _fake.Throws["ReportZ"] = new TimeoutException("dps");

            Assert.True(_tee.FiscalReceipt("<check/>"));
            Assert.Equal("<ok/>", _tee.StatusBarXML("4000000001"));
            object[] args = { "4000000001", "" };
            Assert.Equal(true, Invoke("GetCashEX", args));
            Assert.Equal("<cash sum='100.00'/>", args[1]);
            Assert.Throws<TimeoutException>(() => _tee.ReportZ("<z/>"));

            Assert.Equal(
                new[] { "FiscalReceipt", "StatusBarXML", "GetCashEX", "ReportZ" },
                _fake.Calls.Select(c => c.Verb).ToArray());
            Assert.Equal("not a directory", File.ReadAllText(blocker));
        }
        finally
        {
            Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
            File.Delete(blocker);
        }
    }

    [Fact]
    public void The_key_password_reaches_the_real_object_and_1C_and_stays_out_of_the_spool()
    {
        const string secret = "S3cr3t-P@ss";
        string settings = "<InputParameters><Parameters fn='4000000001' keypath='C:\\k.jks' KeyPass='" + secret + "'/></InputParameters>";
        string left = "<Settings><KeyPath>C:\\k.jks</KeyPath><KeyPass>" + secret + "</KeyPass></Settings>";
        _fake.Sets["GetCheckEX.xmlS"] = left;
        _fake.Returns["StatusBarXML"] = "<P fn='4000000001' keypass='" + secret + "'/>";

        Assert.True(_tee.SetSignSettings(settings));
        object[] args = { "4000000001", "<in keypass='" + secret + "'/>" };
        Assert.Equal(true, Invoke("GetCheckEX", args));
        Assert.Equal("<P fn='4000000001' keypass='" + secret + "'/>", _tee.StatusBarXML("4000000001"));

        // The tee redacts the RECORD, never the call: the real object and 1С get the real thing.
        Assert.Equal(settings, _fake.Calls[0].Arguments[0]);
        Assert.Equal("<in keypass='" + secret + "'/>", _fake.Calls[1].Arguments[1]);
        Assert.Equal(left, args[1]);
        string recorded = string.Concat(Directory.GetFiles(_spool, "calls-*.jsonl").Select(File.ReadAllText));
        Assert.DoesNotContain(secret, recorded, StringComparison.Ordinal);
        List<JsonElement> lines = SpoolLines();
        Assert.Contains("KeyPass='***'", Strings(lines[0].GetProperty("args"))[0], StringComparison.Ordinal);
        Assert.Equal("<in keypass='***'/>", Strings(lines[1].GetProperty("args"))[1]);
        Assert.Equal("<Settings><KeyPath>C:\\k.jks</KeyPath><KeyPass>***</KeyPass></Settings>", Strings(lines[1].GetProperty("out"))[1]);
        Assert.Equal("<P fn='4000000001' keypass='***'/>", lines[2].GetProperty("ret").GetString());
        Assert.Contains("4000000001", recorded, StringComparison.Ordinal);
    }
}
