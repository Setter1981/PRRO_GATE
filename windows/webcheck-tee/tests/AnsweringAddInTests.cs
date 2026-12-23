// The add-in's class answering from the gateway (AddInMode = `answer`): driven as 1С drives it,
// through VkWebCheckTee, against a stand-in for the answering service on the loopback.

using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Sockets;
using System.Runtime.CompilerServices;
using System.Text;
using System.Text.Json;
using System.Text.RegularExpressions;
using System.Threading;
using PrroWebCheckTee;
using Xunit;

/// <summary>The answering service, as far as the class can see it. By default it echoes the parameters.</summary>
internal sealed class StubService : IDisposable
{
    private readonly HttpListener _listener = new HttpListener();
    private readonly List<JsonElement> _requests = new List<JsonElement>();

    /// <summary>The next answers' bodies (status 200); when there is none left, the echo.</summary>
    public readonly Queue<string> Answers = new Queue<string>();
    public int Status = 200;
    public readonly string Url;

    public StubService()
        : this(FreePort())
    {
    }

    public StubService(int port)
    {
        Url = "http://127.0.0.1:" + port.ToString(CultureInfo.InvariantCulture);
        _listener.Prefixes.Add(Url + "/");
        _listener.Start();
        new Thread(Serve) { IsBackground = true }.Start();
    }

    public static int FreePort()
    {
        var probe = new TcpListener(IPAddress.Loopback, 0);
        probe.Start();
        int port = ((IPEndPoint)probe.LocalEndpoint).Port;
        probe.Stop();
        return port;
    }

    public JsonElement[] Requests
    {
        get { lock (_requests) { return _requests.ToArray(); } }
    }

    private void Serve()
    {
        while (true)
        {
            HttpListenerContext context;
            try
            {
                context = _listener.GetContext();
            }
            catch (Exception)
            {
                return;
            }
            Assert.Equal("/v1/addin/call", context.Request.Url.AbsolutePath);
            Assert.Equal("POST", context.Request.HttpMethod);
            Assert.Equal("application/json", context.Request.ContentType);
            string body = new StreamReader(context.Request.InputStream, Encoding.UTF8).ReadToEnd();
            JsonElement request = JsonDocument.Parse(body).RootElement.Clone();
            string answer;
            lock (_requests)
            {
                _requests.Add(request);
                answer = Answers.Count > 0
                    ? Answers.Dequeue()
                    : "{\"v\":1,\"ret\":true,\"params\":" + request.GetProperty("params").GetRawText() + ",\"error\":null}";
            }
            byte[] bytes = Encoding.UTF8.GetBytes(answer);
            context.Response.StatusCode = Status;
            context.Response.ContentType = "application/json; charset=utf-8";
            context.Response.OutputStream.Write(bytes, 0, bytes.Length);
            context.Response.Close();
        }
    }

    public void Dispose()
    {
        _listener.Close();
    }
}

[Collection("spool")]
public class AnsweringAddInTests : IDisposable
{
    private const string Register = "4000000001";
    private readonly string _spool;
    private readonly StubService _service = new StubService();
    private readonly VkWebCheckTee _tee;

    public AnsweringAddInTests()
    {
        _spool = Path.Combine(Path.GetTempPath(), "prro-tee-answer-tests-" + Guid.NewGuid().ToString("N"));
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", _spool);
        _tee = Answering(_service.Url);
    }

    public void Dispose()
    {
        Environment.SetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL", null);
        _service.Dispose();
        if (Directory.Exists(_spool))
        {
            Directory.Delete(_spool, true);
        }
    }

    private static VkWebCheckTee Answering(string url)
    {
        // The very object the class makes for itself when the registry says `answer`.
        return new VkWebCheckTee(AddInMode.Behind("answer", url));
    }

    private static object Call(VkWebCheckTee tee, int method, ref Array parameters)
    {
        object returned = null;
        tee.CallAsFunc(method, ref returned, ref parameters);
        return returned;
    }

    private object Call(int method, params object[] parameters)
    {
        Array array = parameters;
        return Call(_tee, method, ref array);
    }

    private static (int Number, string Text) LastError(VkWebCheckTee tee)
    {
        Array text = new object[] { "" };
        object number = Call(tee, 3, ref text);
        return ((int)number, (string)text.GetValue(0));
    }

    private string SpoolText()
    {
        return Directory.Exists(_spool)
            ? string.Concat(Directory.GetFiles(_spool, "calls-*.jsonl").Select(File.ReadAllText))
            : "";
    }

    private List<JsonElement> SpoolLines()
    {
        return SpoolText().Split('\n').Where(l => l != "").Select(l => JsonDocument.Parse(l).RootElement.Clone()).ToList();
    }

    private static string[] Strings(JsonElement array)
    {
        return array.EnumerateArray().Select(e => e.ValueKind == JsonValueKind.Null ? null : e.GetString()).ToArray();
    }

    private static string Here([CallerFilePath] string path = "")
    {
        return Path.GetDirectoryName(path);
    }

    [Fact]
    public void The_methods_are_those_of_the_fixture_the_service_is_compared_with_too()
    {
        string fixture = Path.Combine(Here(), "..", "..", "webcheck-mirror", "tests", "fixtures", "addin_methods.tsv");
        string[][] rows = File.ReadAllLines(fixture)
            .Where(l => l.Length > 0 && l[0] != '#').Select(l => l.Split('\t')).ToArray();
        Assert.Equal(19, rows.Length);

        int n = 0;
        _tee.GetNMethods(ref n);
        Assert.Equal(rows.Length, n);
        foreach (string[] row in rows)
        {
            int number = int.Parse(row[0], CultureInfo.InvariantCulture);
            foreach (string name in new[] { row[1], row[2], row[1].ToLowerInvariant(), row[2].ToUpperInvariant() })
            {
                int found = -7;
                _tee.FindMethod(name, ref found);
                Assert.Equal(number, found);
            }
            string told = null;
            _tee.GetMethodName(number, 0, ref told);
            Assert.Equal(row[1], told);
            _tee.GetMethodName(number, 1, ref told);
            Assert.Equal(row[2], told);
            _tee.GetNParams(number, ref n);
            Assert.Equal(int.Parse(row[3], CultureInfo.InvariantCulture), n);
            bool returns = false;
            _tee.HasRetVal(number, ref returns);
            Assert.True(returns);
        }
        Assert.Empty(_service.Requests);
    }

    [Fact]
    public void What_never_changes_is_answered_by_the_class_itself_and_nothing_unknown_breaks_it()
    {
        _tee.Init(new object());
        object[] info = { null };
        _tee.GetInfo(ref info);
        Assert.Equal(new object[] { "0300" }, info);
        string text = null;
        _tee.RegisterExtensionAs(ref text);
        Assert.Equal("vk_WebCheck", text);

        int n = -7;
        _tee.GetNProps(ref n);
        Assert.Equal(1, n);
        foreach (string name in new[] { "vkFN", "VKfn", "вкФН", "ВКфн" })
        {
            _tee.FindProp(name, ref n);
            Assert.Equal(0, n);
        }
        _tee.GetPropName(0, 0, ref text);
        Assert.Equal("vkFN", text);
        _tee.GetPropName(0, 1, ref text);
        Assert.Equal("вкФН", text);
        bool flag = false;
        _tee.IsPropReadable(0, ref flag);
        Assert.True(flag);
        flag = false;
        _tee.IsPropWritable(0, ref flag);
        Assert.True(flag);

        _tee.FindProp("nope", ref n);
        Assert.Equal(-1, n);
        _tee.FindMethod("nope", ref n);
        Assert.Equal(-1, n);
        _tee.FindMethod(null, ref n);
        Assert.Equal(-1, n);
        object value = "x";
        _tee.GetParamDefValue(5, 0, ref value);
        Assert.Null(value);
        foreach (int stranger in new[] { -1, 19 })
        {
            _tee.GetMethodName(stranger, 0, ref text);
            Assert.Equal("", text);
            _tee.GetNParams(stranger, ref n);
            Assert.Equal(0, n);
            _tee.HasRetVal(stranger, ref flag);
            Assert.False(flag);
            Assert.Equal(false, Call(stranger, "x"));
            Assert.Equal((1, "Невідомий метод (UNKNOWN_METHOD)"), LastError(_tee));
        }
        _tee.Done();
        Assert.Empty(_service.Requests);
    }

    [Fact]
    public void A_receipt_goes_to_the_service_whole_and_its_answer_reaches_1C()
    {
        Assert.Equal(true, Call(0, "FN", Register));
        _service.Answers.Enqueue(
            "{\"v\":1,\"ret\":true,\"params\":[\"4000000001\",false,\"<CheckPackage/>\",17,3,\"AbCd\",\"https://x/?a=1&b=\\\"\"],\"error\":null}");
        decimal tendered = 100.50m;
        Array parameters = new object[] { "dev-1", true, "<CheckPackage/>", 0, tendered, "", null };

        Assert.Equal(true, Call(_tee, 14, ref parameters));

        Assert.Equal(
            new object[] { Register, false, "<CheckPackage/>", 17, 3, "AbCd", "https://x/?a=1&b=\"" },
            parameters.Cast<object>().ToArray());
        Assert.Equal((0, ""), LastError(_tee));

        JsonElement[] requests = _service.Requests;
        Assert.Equal(2, requests.Length);
        JsonElement sent = requests[1];
        Assert.Equal(
            new[] { "v", "session", "pid", "ts_session", "n", "method", "name", "params" },
            sent.EnumerateObject().Select(p => p.Name).ToArray());
        Assert.Equal(1, sent.GetProperty("v").GetInt32());
        Assert.Matches("^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$", sent.GetProperty("session").GetString());
        Assert.Equal(Environment.ProcessId, sent.GetProperty("pid").GetInt32());
        int terminalSession = System.Diagnostics.Process.GetCurrentProcess().SessionId;
        Assert.Equal(terminalSession, sent.GetProperty("ts_session").GetInt32());
        Assert.Equal(14, sent.GetProperty("method").GetInt32());
        Assert.Equal("ProcessCheck", sent.GetProperty("name").GetString());
        Assert.Equal("[\"dev-1\",true,\"<CheckPackage/>\",0,100.50,\"\",null]", sent.GetProperty("params").GetRawText());
        // One object of 1С is one session, its calls numbered; another object is another one.
        Assert.Equal(requests[0].GetProperty("session").GetString(), sent.GetProperty("session").GetString());
        Assert.Equal(1, requests[0].GetProperty("n").GetInt32());
        Assert.Equal(2, sent.GetProperty("n").GetInt32());
        Array of = new object[] { "fn", Register };
        Call(Answering(_service.Url), 0, ref of);
        Assert.NotEqual(sent.GetProperty("session").GetString(), _service.Requests[2].GetProperty("session").GetString());

        // Recorded as every call of the add-in is, with whose Windows session it was.
        JsonElement line = SpoolLines()[1];
        Assert.Equal("AddIn.Call", line.GetProperty("verb").GetString());
        Assert.Equal(new[] { "14", null, "dev-1", "true", "<CheckPackage/>", "0", "100.50", "", null }, Strings(line.GetProperty("args")));
        Assert.Equal(new[] { Register, "false", "<CheckPackage/>", "17", "3", "AbCd", "https://x/?a=1&b=\"" }, Strings(line.GetProperty("out")));
        Assert.Equal("true", line.GetProperty("ret").GetString());
        Assert.Equal(terminalSession, line.GetProperty("ts_session").GetInt32());
    }

    [Fact]
    public void What_the_service_returned_as_it_came_stays_the_very_value_1C_passed()
    {
        var moment = new DateTime(2026, 12, 23, 10, 30, 0);
        object[] sent =
        {
            "", " ", "\r\n\t", "a\u0001b\u2028\"\\/<&>", "Їжак 🦔", 1.0, -0.1, 0.1f, 5L, 12.50m, double.NaN, DBNull.Value, moment, (byte)7, true,
        };
        object[] copy = (object[])sent.Clone();
        Array parameters = sent;

        Assert.Equal(true, Call(_tee, 9, ref parameters));

        Assert.Same(sent, parameters);
        Assert.Equal(copy.Select(v => v?.GetType()).ToArray(), sent.Select(v => v?.GetType()).ToArray());
        Assert.Equal(copy, sent);
        Assert.Equal(
            "[1,-0.1,0.1,5,12.50,null,null]",
            "[" + string.Join(",", _service.Requests[0].GetProperty("params").EnumerateArray().Skip(5).Take(7).Select(e => e.GetRawText())) + "]");
    }

    [Fact]
    public void Texts_come_back_from_the_service_as_they_are()
    {
        foreach (string text in new[] { "", " ", "\r\n\t", "a\u0001b\u2028\"\\/<&>", "Їжак 🦔", "null", "  x " })
        {
            _service.Answers.Enqueue(
                "{ \"v\" : 1 , \"ret\" : " + JsonSerializer.Serialize(text) + ", \"params\" : [ " + JsonSerializer.Serialize(text)
                + " ], \"error\" : null, \"more\" : { \"a\" : [] } }");
            Array parameters = new object[] { "was" };
            Assert.Equal(text, Call(_tee, 9, ref parameters));
            Assert.Equal(text, parameters.GetValue(0));
        }
    }

    [Fact]
    public void An_array_that_cannot_hold_the_answer_is_replaced_by_one_that_can()
    {
        _service.Answers.Enqueue("{\"v\":1,\"ret\":true,\"params\":[\"fn\",48],\"error\":null}");
        Array parameters = new[] { "", "" };
        Assert.Equal(true, Call(_tee, 17, ref parameters));
        Assert.Equal(new object[] { "fn", 48 }, parameters.Cast<object>().ToArray());

        // A call without parameters, both ways 1С may put it, and a procedure call.
        _service.Answers.Enqueue("{\"v\":1,\"ret\":\"1.2.3\",\"params\":[],\"error\":null}");
        Array none = new object[0];
        Assert.Equal("1.2.3", Call(_tee, 10, ref none));
        _service.Answers.Enqueue("{\"v\":1,\"ret\":\"1.2.3\",\"params\":[],\"error\":null}");
        none = null;
        Assert.Equal("1.2.3", Call(_tee, 10, ref none));
        _service.Answers.Enqueue("{\"v\":1,\"ret\":true,\"params\":[\"4000000001\"],\"error\":null}");
        Array closed = new object[] { "dev-1" };
        _tee.CallAsProc(4, ref closed);
        Assert.Equal(Register, closed.GetValue(0));
    }

    [Fact]
    public void A_refusal_is_false_and_its_reason_the_last_error_until_the_next_call()
    {
        _service.Answers.Enqueue(
            "{\"v\":1,\"ret\":false,\"params\":[\"dev-1\"],\"error\":{\"code\":8,\"text\":\"Зміну не відкрито (NO_OPEN_SHIFT)\"}}");
        Array parameters = new object[] { "dev-1" };
        Assert.Equal(false, Call(_tee, 2, ref parameters));
        Assert.Equal(new object[] { "dev-1" }, parameters.Cast<object>().ToArray());

        Assert.Equal((8, "Зміну не відкрито (NO_OPEN_SHIFT)"), LastError(_tee));
        Assert.Equal((8, "Зміну не відкрито (NO_OPEN_SHIFT)"), LastError(_tee));
        Assert.Equal(true, Call(2, "dev-1"));
        Assert.Equal((0, ""), LastError(_tee));
        Assert.Equal(2, _service.Requests.Length);
    }

    [Fact]
    public void The_keys_file_and_password_are_accepted_and_go_nowhere()
    {
        const string secret = "S3cr3t-P@ss";
        const string file = "C:\\keys\\cashier.dat";
        // An error of an earlier call does not outlive the accepted setting.
        Call(-1);
        foreach (string name in new[] { "keypass", " KeyPass ", "PASSWORD", "Пароль" })
        {
            Assert.Equal(true, Call(0, name, secret));
        }
        foreach (string name in new[] { "KeyPath", "path" })
        {
            Assert.Equal(true, Call(0, name, file));
        }
        Assert.Empty(_service.Requests);
        Assert.Equal((0, ""), LastError(_tee));
        // A setting nobody knows: the service refuses it by its name, and never sees its value.
        Call(0, "Something", secret);
        Call(0, "fn", Register);

        Assert.Equal(
            new[] { "[\"Something\",null]", "[\"fn\",\"4000000001\"]" },
            _service.Requests.Select(r => r.GetProperty("params").GetRawText()).ToArray());
        string text = SpoolText();
        Assert.DoesNotContain(secret, text, StringComparison.Ordinal);
        Assert.DoesNotContain("cashier.dat", text, StringComparison.Ordinal);
        List<JsonElement> lines = SpoolLines();
        Assert.Equal(10, lines.Count);
        Assert.Equal(new[] { "0", null, "KeyPath", "***" }, Strings(lines[5].GetProperty("args")));
        Assert.Equal(new[] { "KeyPath", "***" }, Strings(lines[5].GetProperty("out")));
        Assert.Equal(new[] { "0", null, "fn", Register }, Strings(lines[9].GetProperty("args")));
    }

    [Fact]
    public void Without_the_service_every_call_is_false_and_the_register_set_meanwhile_is_not_lost()
    {
        int port = StubService.FreePort();
        VkWebCheckTee tee = Answering("http://127.0.0.1:" + port.ToString(CultureInfo.InvariantCulture));

        Array setting = new object[] { "fn", Register };
        Assert.Equal(false, Call(tee, 0, ref setting));
        Assert.Equal((4, "Шлюз не відповідає"), LastError(tee));
        Array receipt = new object[] { "dev-1", false, "<CheckPackage/>", 0, 0, "", "" };
        Assert.Equal(false, Call(tee, 14, ref receipt));
        Assert.Equal(new object[] { "dev-1", false, "<CheckPackage/>", 0, 0, "", "" }, receipt.Cast<object>().ToArray());
        Assert.Equal((4, "Шлюз не відповідає"), LastError(tee));

        using (var late = new StubService(port))
        {
            Assert.Equal(true, Call(tee, 14, ref receipt));
            Assert.Equal((0, ""), LastError(tee));
            Assert.Equal(true, Call(tee, 14, ref receipt));
            Assert.Equal(new[] { 0, 14, 14 }, late.Requests.Select(r => r.GetProperty("method").GetInt32()).ToArray());
            Assert.Equal("[\"fn\",\"4000000001\"]", late.Requests[0].GetProperty("params").GetRawText());
            Assert.Equal(3, late.Requests.Select(r => r.GetProperty("n").GetInt64()).Distinct().Count());
        }
    }

    [Theory]
    [InlineData("")]
    [InlineData("<html>no</html>")]
    [InlineData("{\"v\":1,\"ret\":true")]
    [InlineData("[]")]
    [InlineData("null")]
    [InlineData("{}")]
    [InlineData("{\"v\":2,\"ret\":true,\"params\":[\"a\"],\"error\":null}")]
    [InlineData("{\"v\":1,\"params\":[\"a\"],\"error\":null}")]
    [InlineData("{\"v\":1,\"ret\":null,\"params\":[\"a\"],\"error\":null}")]
    [InlineData("{\"v\":1,\"ret\":{},\"params\":[\"a\"],\"error\":null}")]
    [InlineData("{\"v\":1,\"ret\":true,\"error\":null}")]
    [InlineData("{\"v\":1,\"ret\":true,\"params\":[],\"error\":null}")]
    [InlineData("{\"v\":1,\"ret\":true,\"params\":[\"a\",\"b\"],\"error\":null}")]
    [InlineData("{\"v\":1,\"ret\":true,\"params\":[[]],\"error\":null}")]
    [InlineData("{\"v\":1,\"ret\":false,\"params\":[\"b\"],\"error\":{\"text\":\"x\"}}")]
    public void Nonsense_is_no_answer(string nonsense)
    {
        _service.Answers.Enqueue(nonsense);
        Array parameters = new object[] { "a" };
        Assert.Equal(false, Call(_tee, 2, ref parameters));
        Assert.Equal((4, "Шлюз не відповідає"), LastError(_tee));
        Assert.Equal("a", parameters.GetValue(0));
    }

    [Theory]
    [InlineData(404)]
    [InlineData(500)]
    [InlineData(204)]
    [InlineData(302)]
    public void Another_status_than_200_is_no_answer(int status)
    {
        _service.Status = status;
        if (status == 204)
        {
            _service.Answers.Enqueue("");
        }
        Assert.Equal(false, Call(2, "a"));
        Assert.Equal((4, "Шлюз не відповідає"), LastError(_tee));
    }

    [Fact]
    public void A_service_that_does_not_answer_in_time_is_given_up()
    {
        var silent = new TcpListener(IPAddress.Loopback, 0);
        silent.Start();
        try
        {
            string url = "http://127.0.0.1:" + ((IPEndPoint)silent.LocalEndpoint).Port.ToString(CultureInfo.InvariantCulture);
            var tee = new VkWebCheckTee((object)new AnsweringAddIn(new AnswerClient(url, 300)));
            Array parameters = new object[] { "a" };
            Assert.Equal(false, Call(tee, 2, ref parameters));
            Assert.Equal((4, "Шлюз не відповідає"), LastError(tee));
        }
        finally
        {
            silent.Stop();
        }
        // More than the service's own longest wait (answer_service.rs, MAX_WAIT_SECS and Timing).
        Assert.True(AnswerClient.TimeoutMilliseconds >= 300000);
    }

    [Fact]
    public void The_register_as_a_property()
    {
        object value = null;
        _tee.GetPropVal(0, ref value);
        Assert.Equal("", value);
        value = " " + Register + " ";
        _tee.SetPropVal(0, ref value);
        _tee.GetPropVal(0, ref value);
        Assert.Equal(Register, value);
        JsonElement sent = Assert.Single(_service.Requests);
        Assert.Equal(0, sent.GetProperty("method").GetInt32());
        Assert.Equal("[\"fn\",\"4000000001\"]", sent.GetProperty("params").GetRawText());
        Assert.Equal("AddIn.SetProp", Assert.Single(SpoolLines()).GetProperty("verb").GetString());

        // Set while the service is away, it goes with the next call.
        _service.Answers.Enqueue("nonsense");
        value = "4000000002";
        _tee.SetPropVal(0, ref value);
        Assert.Equal((4, "Шлюз не відповідає"), LastError(_tee));
        Call(2, "dev-1");
        Assert.Equal(
            new[] { 0, 0, 0, 2 }, _service.Requests.Select(r => r.GetProperty("method").GetInt32()).ToArray());
    }

    [Theory]
    [InlineData(null, "http://127.0.0.1:18090/v1/addin/call")]
    [InlineData(" ", "http://127.0.0.1:18090/v1/addin/call")]
    [InlineData("http://127.0.0.1:18090", "http://127.0.0.1:18090/v1/addin/call")]
    [InlineData(" http://localhost:19000/ ", "http://localhost:19000/v1/addin/call")]
    [InlineData("http://[::1]:19000", "http://[::1]:19000/v1/addin/call")]
    [InlineData("http://192.168.0.7:18090", null)]
    [InlineData("http://example.com", null)]
    [InlineData("https://127.0.0.1:18090", null)]
    [InlineData("127.0.0.1:18090", null)]
    [InlineData("file:///c:/x", null)]
    public void The_service_is_plain_HTTP_on_this_PC_or_nothing(string url, string address)
    {
        Uri call = AnswerClient.CallAddress(url);
        Assert.Equal(address, call == null ? null : call.AbsoluteUri);
        if (address == null)
        {
            VkWebCheckTee tee = Answering(url);
            Array parameters = new object[] { "a" };
            Assert.Equal(false, Call(tee, 2, ref parameters));
            Assert.Equal((4, "Адреса служби шлюзу має бути на цьому комп'ютері (AnswerUrl)"), LastError(tee));
        }
    }

    [Fact]
    public void The_mode_decides_what_stands_behind_the_class_and_a_misspelt_one_is_refused()
    {
        foreach (string mode in new[] { "answer", " Answer ", "ANSWER" })
        {
            Assert.IsType<AnsweringAddIn>(AddInMode.Behind(mode, null));
        }
        // `tee` and no setting at all: the real WebCheck, which this PC has not.
        foreach (string mode in new[] { null, "", " ", "tee", "TEE" })
        {
            Assert.Contains(
                "RealAddInClsid",
                Assert.Throws<InvalidOperationException>(() => AddInMode.Behind(mode, _service.Url)).Message,
                StringComparison.Ordinal);
        }
        Assert.Contains(
            "AddInMode",
            Assert.Throws<InvalidOperationException>(() => AddInMode.Behind("anwser", null)).Message,
            StringComparison.Ordinal);
    }

    [Theory]
    [InlineData("mode.ps1")]
    [InlineData("status.ps1")]
    public void The_scripts_know_the_mode_as_the_class_does(string script)
    {
        string text = File.ReadAllText(Path.Combine(Here(), "..", script));
        foreach (string known in new[]
                 {
                     TeeSettings.Key, AddInMode.ModeValue, AddInMode.UrlValue, AddInMode.Tee, AddInMode.Answer,
                     AnswerClient.DefaultUrl,
                 })
        {
            Assert.Matches(new Regex("'" + Regex.Escape(known) + "'"), text);
        }
    }
}
