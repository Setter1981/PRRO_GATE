// The tee's one promise: 1С's call reaches WebCheck unchanged, WebCheck's answer reaches 1С
// unchanged, and recording can neither alter nor break either.
//
// The "real WebCheck" here is FakeWebCheck — generated from the same decompiled class as the
// tee's forwarders, so a method present on one and missing on the other fails these tests.

using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Text.Json;
using PrroWebCheckTee;
using Xunit;

// The spool directory comes from one process-wide environment variable.
[CollectionDefinition("spool", DisableParallelization = true)]
public class SpoolCollection { }

[Collection("spool")]
public class ClassFiscalTeeTests : IDisposable
{
    private readonly string _spool;
    private readonly FakeWebCheck _fake = new FakeWebCheck();
    private readonly ClassFiscalTee _tee;

    public ClassFiscalTeeTests()
    {
        _spool = Path.Combine(Path.GetTempPath(), "prro-tee-tests-" + Guid.NewGuid().ToString("N"));
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
        _tee = new ClassFiscalTee(_fake);
    }

    public void Dispose()
    {
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", null);
        if (Directory.Exists(_spool))
        {
            Directory.Delete(_spool, true);
        }
    }

    private static IEnumerable<MethodInfo> Verbs(Type type)
    {
        return type.GetMethods(BindingFlags.Public | BindingFlags.Instance | BindingFlags.DeclaredOnly)
            .Where(m => !m.IsSpecialName)
            .OrderBy(m => m.Name, StringComparer.Ordinal);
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

    [Fact]
    public void The_tee_has_exactly_the_methods_of_the_real_class_with_the_same_parameters()
    {
        string Shape(MethodInfo m)
        {
            return m.ReturnType.Name + " " + m.Name + "("
                   + string.Join(", ", m.GetParameters().Select(p =>
                       p.ParameterType.Name + " " + p.Name + (p.HasDefaultValue ? " = \"" + p.DefaultValue + "\"" : "")))
                   + ")";
        }

        string[] tee = Verbs(typeof(ClassFiscalTee)).Select(Shape).ToArray();
        string[] real = Verbs(typeof(FakeWebCheck)).Select(Shape).ToArray();

        Assert.Equal(real, tee);
        Assert.Equal(55, tee.Length);
        Assert.Contains("Boolean FiscalReceipt(String strXML)", tee);
        Assert.Contains("String StatusBarXML()", tee);
        Assert.Contains("Boolean ShowWizardNewPro(String strFN = \"\")", tee);
    }

    [Fact]
    public void Every_verb_reaches_the_real_object_with_its_arguments_and_its_answer_comes_back()
    {
        int n = 0;
        foreach (MethodInfo verb in Verbs(typeof(ClassFiscalTee)))
        {
            n++;
            object[] args = verb.GetParameters()
                .Select((p, i) => (object)("<" + verb.Name + " arg='" + i + "'/>"))
                .ToArray();
            object expected;
            if (verb.ReturnType == typeof(bool))
            {
                // Alternate, so a tee that answered a constant would be caught on either value.
                expected = n % 2 == 0;
            }
            else if (verb.ReturnType == typeof(string))
            {
                expected = "<answer verb='" + verb.Name + "'/>";
            }
            else
            {
                expected = new object();
            }
            _fake.Returns[verb.Name] = expected;

            object got = verb.Invoke(_tee, args);

            FakeWebCheck.Seen seen = _fake.Calls.Last();
            Assert.Equal(verb.Name, seen.Verb);
            Assert.Equal(args.Cast<string>().ToArray(), seen.Arguments);
            if (verb.ReturnType == typeof(object))
            {
                Assert.Same(expected, got);
            }
            else
            {
                Assert.Equal(expected, got);
            }
        }

        Assert.Equal(55, n);
        // One call in, one call out: the tee never calls WebCheck on its own.
        Assert.Equal(55, _fake.Calls.Count);

        List<JsonElement> lines = SpoolLines();
        Assert.Equal(55, lines.Count);
        Assert.Equal(
            _fake.Calls.Select(c => c.Verb).ToArray(),
            lines.Select(l => l.GetProperty("verb").GetString()).ToArray());
        // The call numbers are strictly increasing — the mirror orders by them within a process.
        long[] numbers = lines.Select(l => l.GetProperty("n").GetInt64()).ToArray();
        Assert.Equal(numbers.OrderBy(x => x).Distinct().ToArray(), numbers);
    }

    [Fact]
    public void A_receipt_call_is_recorded_with_its_argument_and_its_answer()
    {
        const string xml = "<check fn=\"4000000001\"><good name=\"Хліб\" price=\"12.50\"/></check>";
        _fake.Returns["FiscalReceipt"] = false;
        _fake.Returns["StatusBarXML"] = "<OutputParameters><Parameters ErrCode=\"8\"/></OutputParameters>";

        Assert.False(_tee.FiscalReceipt(xml));
        Assert.Equal("<OutputParameters><Parameters ErrCode=\"8\"/></OutputParameters>", _tee.StatusBarXML());

        List<JsonElement> lines = SpoolLines();
        Assert.Equal(2, lines.Count);
        Assert.Equal("FiscalReceipt", lines[0].GetProperty("verb").GetString());
        Assert.Equal(xml, lines[0].GetProperty("args")[0].GetString());
        Assert.Equal("false", lines[0].GetProperty("ret").GetString());
        Assert.Equal("StatusBarXML", lines[1].GetProperty("verb").GetString());
        Assert.Equal(0, lines[1].GetProperty("args").GetArrayLength());
        Assert.Equal(
            "<OutputParameters><Parameters ErrCode=\"8\"/></OutputParameters>",
            lines[1].GetProperty("ret").GetString());
        Assert.Equal(Environment.ProcessId, lines[0].GetProperty("pid").GetInt32());
    }

    [Fact]
    public void WebChecks_own_exception_reaches_the_caller_as_it_was_and_is_recorded()
    {
        var boom = new InvalidOperationException("WebCheck fell over");
        _fake.Throws["OpenShift"] = boom;

        InvalidOperationException thrown = Assert.Throws<InvalidOperationException>(() => _tee.OpenShift("<x/>"));

        // The very same exception object — not a wrapper, not a reflection TargetInvocationException.
        Assert.Same(boom, thrown);
        JsonElement line = Assert.Single(SpoolLines());
        Assert.Equal("OpenShift", line.GetProperty("verb").GetString());
        Assert.Equal(JsonValueKind.Null, line.GetProperty("ret").ValueKind);
        Assert.Equal("System.InvalidOperationException: WebCheck fell over", line.GetProperty("error").GetString());
    }

    [Fact]
    public void A_spool_that_cannot_be_written_changes_nothing_for_the_caller()
    {
        // The spool "directory" is an existing FILE: creating it, and every append, fails.
        string blocker = Path.Combine(Path.GetTempPath(), "prro-tee-blocker-" + Guid.NewGuid().ToString("N"));
        File.WriteAllText(blocker, "not a directory");
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", blocker);
        try
        {
            _fake.Returns["FiscalReceipt"] = true;
            _fake.Returns["StatusBarXML"] = "<ok/>";
            _fake.Throws["ReportZ"] = new TimeoutException("dps");

            Assert.True(_tee.FiscalReceipt("<check/>"));
            Assert.Equal("<ok/>", _tee.StatusBarXML());
            Assert.Throws<TimeoutException>(() => _tee.ReportZ("<z/>"));

            Assert.Equal(new[] { "FiscalReceipt", "StatusBarXML", "ReportZ" }, _fake.Calls.Select(c => c.Verb).ToArray());
            Assert.Equal("not a directory", File.ReadAllText(blocker));
        }
        finally
        {
            Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
            File.Delete(blocker);
        }
    }

    [Fact]
    public void The_key_password_is_passed_to_WebCheck_and_kept_out_of_the_spool()
    {
        const string secret = "S3cr3t-P@ss";
        string xml = "<InputParameters><Parameters fn='4000000001' keypath='C:\\k.jks' KeyPass='" + secret + "'/></InputParameters>";

        Assert.True(_tee.SetSignSettings(xml));

        // WebCheck must receive the real password — the tee redacts the RECORD, never the call.
        Assert.Equal(xml, _fake.Calls.Single().Arguments[0]);
        string file = Assert.Single(Directory.GetFiles(_spool, "calls-*.jsonl"));
        string recorded = File.ReadAllText(file);
        Assert.DoesNotContain(secret, recorded, StringComparison.Ordinal);
        Assert.Contains("KeyPass='***'", recorded, StringComparison.Ordinal);
        Assert.Contains("4000000001", recorded, StringComparison.Ordinal);
    }

    [Fact]
    public void Two_tees_append_to_the_same_file_without_losing_or_mixing_lines()
    {
        var other = new ClassFiscalTee(new FakeWebCheck());
        string big = "<check>" + new string('x', 20000) + "</check>";

        System.Threading.Tasks.Parallel.For(0, 40, i =>
        {
            ClassFiscalTee tee = i % 2 == 0 ? _tee : other;
            tee.FiscalReceipt(big);
        });

        // Every line parses (SpoolLines throws on a torn one) and none is missing.
        List<JsonElement> lines = SpoolLines();
        Assert.Equal(40, lines.Count);
        Assert.All(lines, l => Assert.Equal(big, l.GetProperty("args")[0].GetString()));
        Assert.Equal(40, lines.Select(l => l.GetProperty("n").GetInt64()).Distinct().Count());
    }

    [Fact]
    public void WebChecks_two_public_fields_are_passed_through()
    {
        Assert.Equal("check-line", _tee.CheckLine);
        Assert.Equal("server-set-get", _tee.ServerSetGet);

        _tee.CheckLine = "changed";

        Assert.Equal("changed", _fake.CheckLine);
        Assert.Empty(SpoolLines());
    }
}
