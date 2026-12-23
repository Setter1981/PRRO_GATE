// The tee's heartbeat: the file's shape (docs/operations/companion-heartbeat.md), what it
// counts, and above all that it can never change or break a call 1С makes.
//
// The timer is off here (Heartbeat.TimerEnabled = false) and the tests call Heartbeat.Tick — the
// timer's own callback — themselves, so every write is deterministic. One test turns the timer on.

using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text.Json;
using System.Threading;
using PrroWebCheckTee;
using Xunit;

/// <summary>No test of this assembly writes a heartbeat outside a temporary folder.</summary>
internal static class HeartbeatTestDefaults
{
#pragma warning disable CA2255 // A module initializer in a TEST assembly, on purpose.
    [System.Runtime.CompilerServices.ModuleInitializer]
#pragma warning restore CA2255
    internal static void KeepTheHeartbeatOffAndInATemporaryFolder()
    {
        Heartbeat.TimerEnabled = false;
        Environment.SetEnvironmentVariable(
            "PRRO_WEBCHECK_TEE_COMPANIONS",
            Path.Combine(Path.GetTempPath(), "prro-tee-companions-" + Guid.NewGuid().ToString("N")));
    }
}

[Collection("spool")]
public class HeartbeatTests : IDisposable
{
    private readonly string _spool;
    private readonly string _companions;
    private readonly string _companionsBefore;
    private readonly FakeWebCheck _fake = new FakeWebCheck();
    private readonly ClassFiscalTee _tee;

    public HeartbeatTests()
    {
        string id = Guid.NewGuid().ToString("N");
        _spool = Path.Combine(Path.GetTempPath(), "prro-tee-hb-spool-" + id);
        _companions = Path.Combine(Path.GetTempPath(), "prro-tee-hb-companions-" + id);
        _companionsBefore = Environment.GetEnvironmentVariable("PRRO_WEBCHECK_TEE_COMPANIONS");
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_COMPANIONS", _companions);
        Heartbeat.TimerEnabled = false;
        Heartbeat.ResetForTests();
        _tee = new ClassFiscalTee(_fake);
    }

    public void Dispose()
    {
        Heartbeat.TimerEnabled = false;
        Heartbeat.ResetForTests();
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", null);
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_COMPANIONS", _companionsBefore);
        foreach (string dir in new[] { _spool, _companions })
        {
            if (Directory.Exists(dir))
            {
                Directory.Delete(dir, true);
            }
        }
    }

    private string HeartbeatPath
    {
        get { return Path.Combine(_companions, "webcheck-tee.heartbeat.json"); }
    }

    private JsonElement ReadHeartbeat()
    {
        using (JsonDocument doc = JsonDocument.Parse(File.ReadAllText(HeartbeatPath)))
        {
            return doc.RootElement.Clone();
        }
    }

    /// <summary>What the timer would do now, then the file.</summary>
    private JsonElement Beat()
    {
        Heartbeat.Tick(null);
        return ReadHeartbeat();
    }

    private static Dictionary<string, long> Counters(JsonElement beat)
    {
        return beat.GetProperty("counters").EnumerateObject().ToDictionary(p => p.Name, p => p.Value.GetInt64());
    }

    private static string[] Kinds(JsonElement beat)
    {
        return beat.GetProperty("last_errors").EnumerateArray().Select(e => e.GetProperty("kind").GetString()).ToArray();
    }

    private static bool IsUtcSecond(string text)
    {
        return DateTime.TryParseExact(
                   text,
                   "yyyy-MM-dd'T'HH:mm:ss'Z'",
                   System.Globalization.CultureInfo.InvariantCulture,
                   System.Globalization.DateTimeStyles.AdjustToUniversal | System.Globalization.DateTimeStyles.AssumeUniversal,
                   out DateTime _);
    }

    [Fact]
    public void The_heartbeat_has_the_shape_of_the_contract_and_counts_calls_by_verb()
    {
        _fake.Returns["FiscalReceipt"] = true;
        _fake.Throws["OpenShift"] = new InvalidOperationException("DPS did not answer");

        Assert.True(_tee.FiscalReceipt("<check/>"));
        Assert.True(_tee.FiscalReceipt("<check/>"));
        Assert.Throws<InvalidOperationException>(() => _tee.OpenShift("<x/>"));
        JsonElement beat = Beat();

        Assert.Equal(
            new[] { "schema_version", "component", "version", "pid", "started_at", "updated_at", "rss_bytes", "host", "counters", "last_errors" },
            beat.EnumerateObject().Select(p => p.Name).ToArray());
        Assert.Equal(1, beat.GetProperty("schema_version").GetInt32());
        Assert.Equal("webcheck-tee", beat.GetProperty("component").GetString());
        // Which build: `<version>+<8 hex of the commit>`, `.dirty` after it, or `<version>+unknown`
        // (BuildIdentity.targets) — the assembly's version, then the commit. The version itself
        // is checked against the assembly, not written here, so a version bump changes nothing.
        string version = beat.GetProperty("version").GetString();
        Assert.StartsWith(typeof(ClassFiscalTee).Assembly.GetName().Version.ToString(3) + "+", version);
        Assert.Matches(@"^[0-9]+\.[0-9]+\.[0-9]+\+([0-9a-f]{8}(\.dirty)?|unknown)$", version);
        Assert.Equal(
            ((System.Reflection.AssemblyInformationalVersionAttribute)Attribute.GetCustomAttribute(
                typeof(ClassFiscalTee).Assembly, typeof(System.Reflection.AssemblyInformationalVersionAttribute))).InformationalVersion,
            version);
        Assert.Equal(Environment.ProcessId, beat.GetProperty("pid").GetInt32());
        Assert.True(IsUtcSecond(beat.GetProperty("started_at").GetString()));
        Assert.True(IsUtcSecond(beat.GetProperty("updated_at").GetString()));
        Assert.True(beat.GetProperty("rss_bytes").GetInt64() > 0);

        JsonElement host = beat.GetProperty("host");
        Assert.Equal(
            new[] { "process", "process_version", "process_bits", "clr_version", "os_version", "os_build" },
            host.EnumerateObject().Select(p => p.Name).ToArray());
        Assert.Equal(IntPtr.Size * 8, host.GetProperty("process_bits").GetInt32());
        Assert.Equal(Environment.Version.ToString(), host.GetProperty("clr_version").GetString());
        Assert.False(string.IsNullOrEmpty(host.GetProperty("process").GetString()));
        Assert.False(string.IsNullOrEmpty(host.GetProperty("os_version").GetString()));

        Assert.Equal(
            new Dictionary<string, long>
            {
                ["calls_forwarded"] = 3,
                ["calls_forwarded.FiscalReceipt"] = 2,
                ["calls_forwarded.OpenShift"] = 1,
                ["webcheck_threw"] = 1,
                ["spool_lines_written"] = 3,
            },
            Counters(beat));
        JsonElement error = Assert.Single(beat.GetProperty("last_errors").EnumerateArray());
        Assert.Equal(new[] { "at", "kind", "text" }, error.EnumerateObject().Select(p => p.Name).ToArray());
        Assert.Equal("webcheck_threw", error.GetProperty("kind").GetString());
        Assert.Equal("OpenShift: System.InvalidOperationException: DPS did not answer", error.GetProperty("text").GetString());
        Assert.True(IsUtcSecond(error.GetProperty("at").GetString()));

        // Nothing but the heartbeat in the folder: the temporary file went into its place.
        Assert.Equal(new[] { HeartbeatPath }, Directory.GetFiles(_companions));
    }

    [Fact]
    public void Calls_through_the_server_entries_are_counted_under_their_own_verbs()
    {
        var server = new ClassFiscalServerTee(new FakeWebCheckServer());
        var serverAddIn = new VkWebCheckServerTee(new FakeWebCheckAddIn.FakeVk());

        Assert.True(server.FiscalReceipt("<check/>"));
        Assert.True(server.FiscalReceipt("<check/>"));
        Assert.Equal("", server.StatusBarXML("4000000001"));
        Assert.True(_tee.FiscalReceipt("<check/>"));
        Array parameters = new object[] { "dev-1", "<x/>", "", 0, 0 };
        object returned = null;
        serverAddIn.CallAsFunc(5, ref returned, ref parameters);

        Assert.Equal(
            new Dictionary<string, long>
            {
                ["calls_forwarded"] = 5,
                ["calls_forwarded.AddIn.Server.Call"] = 1,
                ["calls_forwarded.FiscalReceipt"] = 1,
                ["calls_forwarded.Server.FiscalReceipt"] = 2,
                ["calls_forwarded.Server.StatusBarXML"] = 1,
                ["spool_lines_written"] = 5,
            },
            Counters(Beat()));
    }

    [Fact]
    public void Calls_answered_without_WebCheck_are_not_counted_as_forwarded_and_a_silent_service_is_an_error()
    {
        using (var service = new StubService())
        {
            var tee = new VkWebCheckTee(AddInMode.Behind("answer", service.Url));
            object value = "4000000001";
            tee.SetPropVal(0, ref value);
            service.Answers.Enqueue("нісенітниця <CheckPackage/>");
            Array parameters = new object[] { "4000000001" };
            object returned = null;
            tee.CallAsFunc(2, ref returned, ref parameters);
            Assert.Equal(false, returned);
        }

        JsonElement beat = Beat();
        Assert.Equal(
            new Dictionary<string, long>
            {
                ["answer_failures"] = 1,
                ["calls_answered"] = 2,
                ["calls_answered.AddIn.Call"] = 1,
                ["calls_answered.AddIn.SetProp"] = 1,
                ["objects_created"] = 1,
                ["spool_lines_written"] = 2,
            },
            Counters(beat));
        Assert.Equal(new[] { "answer_failed" }, Kinds(beat));
        // The kind of the failure, nothing of the answer.
        Assert.Equal("System.Xml.XmlException", beat.GetProperty("last_errors")[0].GetProperty("text").GetString());
    }

    [Fact]
    public void A_spool_that_cannot_be_written_shows_up_as_an_error_and_the_call_is_answered_as_ever()
    {
        string blocker = Path.Combine(Path.GetTempPath(), "prro-tee-hb-blocker-" + Guid.NewGuid().ToString("N"));
        File.WriteAllText(blocker, "not a directory");
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", blocker);
        try
        {
            _fake.Returns["FiscalReceipt"] = true;

            Assert.True(_tee.FiscalReceipt("<check/>"));

            JsonElement beat = Beat();
            Dictionary<string, long> counters = Counters(beat);
            Assert.Equal(1, counters["spool_write_failures"]);
            Assert.False(counters.ContainsKey("spool_lines_written"));
            Assert.Equal(1, counters["calls_forwarded.FiscalReceipt"]);
            Assert.Equal(new[] { "spool_write_failed" }, Kinds(beat));
            Assert.StartsWith("System.IO.", beat.GetProperty("last_errors")[0].GetProperty("text").GetString());
        }
        finally
        {
            Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
            File.Delete(blocker);
        }
    }

    [Fact]
    public void A_heartbeat_folder_that_cannot_be_written_changes_nothing_for_the_caller()
    {
        // The companions "folder" is an existing FILE: every heartbeat write fails.
        string blocker = Path.Combine(Path.GetTempPath(), "prro-tee-hb-blocker-" + Guid.NewGuid().ToString("N"));
        File.WriteAllText(blocker, "not a directory");
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_COMPANIONS", blocker);
        try
        {
            _fake.Returns["FiscalReceipt"] = true;
            _fake.Returns["StatusBarXML"] = "<ok/>";
            var boom = new TimeoutException("dps");
            _fake.Throws["ReportZ"] = boom;

            Assert.True(_tee.FiscalReceipt("<check/>"));
            Heartbeat.Tick(null);   // the timer's callback: must swallow the failure, not throw
            Assert.Equal("<ok/>", _tee.StatusBarXML());
            Heartbeat.Tick(null);
            Assert.Same(boom, Assert.Throws<TimeoutException>(() => _tee.ReportZ("<z/>")));
            Heartbeat.Tick(null);

            Assert.Equal(new[] { "FiscalReceipt", "StatusBarXML", "ReportZ" }, _fake.Calls.Select(c => c.Verb).ToArray());
            Assert.Equal("not a directory", File.ReadAllText(blocker));
            // The spool is unaffected.
            Assert.Equal(3, File.ReadAllLines(Directory.GetFiles(_spool, "calls-*.jsonl").Single()).Length);
        }
        finally
        {
            Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_COMPANIONS", _companions);
            File.Delete(blocker);
        }

        // Once the folder can be written again, the failures are there — counted each time,
        // recorded as an error once.
        JsonElement beat = Beat();
        Assert.Equal(3, Counters(beat)["heartbeat_write_failures"]);
        Assert.Equal(new[] { "heartbeat_write_failed", "webcheck_threw" }, Kinds(beat));
    }

    [Fact]
    public void Only_the_newest_twenty_errors_are_kept_oldest_first()
    {
        for (int i = 0; i < 25; i++)
        {
            _fake.Throws["ReportX"] = new InvalidOperationException("#" + i + " " + new string('x', i == 24 ? 2000 : 0));
            Assert.Throws<InvalidOperationException>(() => _tee.ReportX("<x/>"));
        }

        JsonElement[] errors = Beat().GetProperty("last_errors").EnumerateArray().ToArray();

        Assert.Equal(Heartbeat.ErrorsKept, errors.Length);
        Assert.StartsWith("ReportX: System.InvalidOperationException: #5 ", errors[0].GetProperty("text").GetString());
        Assert.StartsWith("ReportX: System.InvalidOperationException: #24 ", errors[19].GetProperty("text").GetString());
        Assert.Equal(Heartbeat.TextMaxChars, errors[19].GetProperty("text").GetString().Length);
    }

    [Fact]
    public void A_missing_real_WebCheck_is_recorded_and_the_creation_still_fails_as_before()
    {
        if (OperatingSystem.IsWindows())
        {
            // Here the registry is real: creating the tee would look for an installed WebCheck.
            return;
        }

        // No registry off Windows: the real class's CLSID "is not recorded".
        Assert.Throws<InvalidOperationException>(() => new ClassFiscalTee());

        JsonElement beat = Beat();
        Assert.Equal(1, Counters(beat)["webcheck_not_found"]);
        JsonElement error = Assert.Single(beat.GetProperty("last_errors").EnumerateArray());
        Assert.Equal("webcheck_not_found", error.GetProperty("kind").GetString());
        Assert.StartsWith("RealClsid: System.InvalidOperationException: ", error.GetProperty("text").GetString());
    }

    [Fact]
    public void Every_error_kind_is_short_stable_snake_case_and_listed_once()
    {
        Assert.Equal(Heartbeat.Kinds.Length, Heartbeat.Kinds.Distinct().Count());
        Assert.All(Heartbeat.Kinds, k => Assert.Matches("^[a-z][a-z0-9_]{0,31}$", k));
    }

    [Fact]
    public void The_timer_writes_the_file_by_itself_and_soon_after_an_error()
    {
        Heartbeat.TimerEnabled = true;
        try
        {
            _fake.Returns["FiscalReceipt"] = true;
            Assert.True(_tee.FiscalReceipt("<check/>"));

            // The first beat comes at once, from the timer — nobody calls Tick here.
            Assert.True(Eventually(() => File.Exists(HeartbeatPath)), "no heartbeat file");
            Assert.True(Eventually(() => Counters(ReadHeartbeat()).GetValueOrDefault("calls_forwarded") == 1));

            // An error: written within about a second, not at the next 30-second tick.
            _fake.Throws["OpenShift"] = new InvalidOperationException("boom");
            Assert.Throws<InvalidOperationException>(() => _tee.OpenShift("<x/>"));
            Assert.True(Eventually(() => Kinds(ReadHeartbeat()).Contains("webcheck_threw")), "the error was not written soon");
        }
        finally
        {
            Heartbeat.TimerEnabled = false;
            Heartbeat.ResetForTests();
        }
    }

    /// <summary>Poll for up to 10 s; a read that races the rename counts as "not yet".</summary>
    private static bool Eventually(Func<bool> condition)
    {
        DateTime until = DateTime.UtcNow.AddSeconds(10);
        while (DateTime.UtcNow < until)
        {
            try
            {
                if (condition())
                {
                    return true;
                }
            }
            catch (IOException)
            {
            }
            catch (UnauthorizedAccessException)
            {
            }
            Thread.Sleep(50);
        }
        return false;
    }
}
