// The tee's heartbeat: a small JSON file in the companions folder that says the tee is loaded
// in a 1С process, what it has forwarded and what went wrong. The gateway's telemetry reads it.
// The contract — folder, name, shape, atomicity, staleness — is
// docs/operations/companion-heartbeat.md.
//
// The tee lives INSIDE 1С's process, so the heartbeat is built to be invisible to 1С:
//
//   * A fiscal call never waits for it. On 1С's thread the tee only adds to counters in memory
//     (a lock around a small dictionary — no I/O, no allocation worth the name). The FILE is
//     written by a System.Threading.Timer on a pool thread: every 30 s, and about a second
//     after an error. A slow or failing disk therefore costs a fiscal call nothing.
//   * Nothing thrown here reaches 1С: every entry point catches everything. The timer's callback
//     catches everything too — an exception escaping a pool thread would END 1С's process.
//   * Why a timer and not "write on a call, at most once a minute": 1С may sit idle for many
//     minutes between receipts, and the contract wants a beat at least every 60 s while the
//     tee is alive. And a write on the call's own thread is exactly the delay the tee must not add.
//   * 1С may create and release the tee object for every call: that does not matter. The
//     assembly is loaded once into 1С's CLR and is never unloaded from it, so this static state
//     and its one timer live as long as the process. The timer is a pool timer: it does not
//     keep the process alive, and it dies with it — then the file goes stale.
//   * It never calls WebCheck (see ClassFiscalTee.cs: StatusBarXML() consumes reports).
//
// Several 1С processes on one PC each have their own tee and write the same file in turn: the
// file then shows whichever wrote last (its `pid` says which).

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Text;
using System.Threading;
using Microsoft.Win32;

namespace PrroWebCheckTee
{
    internal static class Heartbeat
    {
        /// <summary>Version of the file's shape.</summary>
        public const int SchemaVersion = 1;

        /// <summary>The component's name: in the file and in the file's name.</summary>
        public const string Component = "webcheck-tee";

        /// <summary>The heartbeat file in the companions folder.</summary>
        public const string FileName = Component + ".heartbeat.json";

        /// <summary>How many errors the file keeps (the newest).</summary>
        public const int ErrorsKept = 20;

        /// <summary>An error's text is cut to this many characters.</summary>
        public const int TextMaxChars = 500;

        /// <summary>How often the file is rewritten: half the contract's 60 s.</summary>
        public const int PeriodMilliseconds = 30000;

        /// <summary>After an error the file is written this soon — and no more often.</summary>
        public const int ErrorWriteGapMilliseconds = 1000;

        // ---- error kinds: a fixed set (README, contract) -----------------------------------

        /// <summary>The real WebCheck object could not be created (not recorded / not registered).</summary>
        public const string WebCheckNotFound = "webcheck_not_found";

        /// <summary>The real WebCheck threw on a call (the exception went to 1С as it was).</summary>
        public const string WebCheckThrew = "webcheck_threw";

        /// <summary>A call could not be appended to the spool (the call itself was answered).</summary>
        public const string SpoolWriteFailed = "spool_write_failed";

        /// <summary>The heartbeat file could not be written (recorded once per run of failures).</summary>
        public const string HeartbeatWriteFailed = "heartbeat_write_failed";

        /// <summary>The answering service gave no answer (AddInMode = answer): 1С was told false.</summary>
        public const string AnswerFailed = "answer_failed";

        /// <summary>Every kind above.</summary>
        public static readonly string[] Kinds = { WebCheckNotFound, WebCheckThrew, SpoolWriteFailed, HeartbeatWriteFailed, AnswerFailed };

        // ---- counters -----------------------------------------------------------------------

        /// <summary>Calls passed to the real WebCheck; `calls_forwarded.&lt;verb&gt;` by verb.</summary>
        public const string CallsForwarded = "calls_forwarded";

        /// <summary>
        /// Calls answered without WebCheck (AddInMode = answer); `calls_answered.&lt;verb&gt;` by
        /// verb. Never counted as forwarded.
        /// </summary>
        public const string CallsAnswered = "calls_answered";

        /// <summary>Calls the answering service gave no answer to.</summary>
        public const string AnswerFailures = "answer_failures";

        /// <summary>Calls the real WebCheck threw on.</summary>
        public const string WebCheckThrewCounter = "webcheck_threw";

        /// <summary>Tee objects 1С asked for whose real WebCheck could not be created.</summary>
        public const string WebCheckNotFoundCounter = "webcheck_not_found";

        /// <summary>Tee objects 1С created (with their real WebCheck).</summary>
        public const string ObjectsCreated = "objects_created";

        public const string SpoolLinesWritten = "spool_lines_written";
        public const string SpoolWriteFailures = "spool_write_failures";
        public const string HeartbeatWriteFailures = "heartbeat_write_failures";

        private sealed class Entry
        {
            public string At;
            public string Kind;
            public string Text;
        }

        private static readonly UTF8Encoding Utf8NoBom = new UTF8Encoding(false);
        private static readonly object Gate = new object();
        private static readonly SortedDictionary<string, long> Counters = new SortedDictionary<string, long>(StringComparer.Ordinal);
        private static readonly List<Entry> Errors = new List<Entry>();
        private static string _startedAt = Now();
        private static bool _lastWriteFailed;
        private static Timer _timer;
        private static string _host;
        private static string _identity;
        private static int _writing;
        private static int _again;
        private static long _lastWriteTimestamp;

        /// <summary>
        /// Tests only: false = no timer is started, the test calls <see cref="Tick"/> itself.
        /// </summary>
        internal static bool TimerEnabled = true;

        // ---- on 1С's thread: memory only, never throws ----------------------------------------

        /// <summary>A call went to the real WebCheck; `thrown` is what it threw, if it did.</summary>
        public static void Forwarded(string verb, Exception thrown)
        {
            try
            {
                lock (Gate)
                {
                    Bump(CallsForwarded);
                    Bump(CallsForwarded + "." + verb);
                    if (thrown != null)
                    {
                        Bump(WebCheckThrewCounter);
                        Push(WebCheckThrew, verb + ": " + thrown.GetType().FullName + ": " + thrown.Message);
                    }
                }
                Start();
                if (thrown != null)
                {
                    RequestWrite();
                }
            }
            catch
            {
                // The heartbeat never changes what 1С sees.
            }
        }

        /// <summary>A call was answered without WebCheck.</summary>
        public static void Answered(string verb)
        {
            Count(CallsAnswered);
            Count(CallsAnswered + "." + verb);
        }

        /// <summary>Add one to a counter.</summary>
        public static void Count(string counter)
        {
            try
            {
                lock (Gate)
                {
                    Bump(counter);
                }
                Start();
            }
            catch
            {
                // As above.
            }
        }

        /// <summary>Add one to `counter`, record an error, and have the file written soon.</summary>
        public static void Error(string counter, string kind, string text)
        {
            try
            {
                lock (Gate)
                {
                    Bump(counter);
                    Push(kind, text);
                }
                Start();
                RequestWrite();
            }
            catch
            {
                // As above.
            }
        }

        private static void Bump(string counter)
        {
            long value;
            Counters.TryGetValue(counter, out value);
            Counters[counter] = value + 1;
        }

        private static void Push(string kind, string text)
        {
            if (Errors.Count == ErrorsKept)
            {
                Errors.RemoveAt(0);
            }
            text = text ?? "";
            Errors.Add(new Entry
            {
                At = Now(),
                Kind = kind,
                Text = text.Length > TextMaxChars ? text.Substring(0, TextMaxChars) : text,
            });
        }

        /// <summary>The timer, once per process: its first beat at once.</summary>
        private static void Start()
        {
            if (!TimerEnabled || Volatile.Read(ref _timer) != null)
            {
                return;
            }
            lock (Gate)
            {
                if (_timer == null)
                {
                    _timer = new Timer(Tick, null, 0, PeriodMilliseconds);
                }
            }
        }

        /// <summary>Have the timer fire soon — not sooner than a second after the last write.</summary>
        private static void RequestWrite()
        {
            Timer timer = Volatile.Read(ref _timer);
            if (timer == null)
            {
                return;
            }
            long last = Interlocked.Read(ref _lastWriteTimestamp);
            long since = last == 0
                ? long.MaxValue
                : (Stopwatch.GetTimestamp() - last) * 1000 / Stopwatch.Frequency;
            long due = since >= ErrorWriteGapMilliseconds ? 0 : ErrorWriteGapMilliseconds - since;
            timer.Change(due, PeriodMilliseconds);
        }

        // ---- on the timer's pool thread -------------------------------------------------------

        /// <summary>
        /// The timer's callback: write the file. It runs on a pool thread, where an exception that
        /// escapes ends the PROCESS — 1С's. So everything is caught: a folder that cannot be
        /// written is counted, and the next tick tries again.
        /// </summary>
        internal static void Tick(object state)
        {
            try
            {
                if (Interlocked.Exchange(ref _writing, 1) == 1)
                {
                    // A write is under way: it goes round once more when it is done.
                    Volatile.Write(ref _again, 1);
                    return;
                }
                try
                {
                    do
                    {
                        Volatile.Write(ref _again, 0);
                        WriteFile();
                    }
                    while (Volatile.Read(ref _again) == 1);
                }
                finally
                {
                    Volatile.Write(ref _writing, 0);
                }
            }
            catch (Exception e)
            {
                WriteFailed(e);
            }
        }

        private static void WriteFailed(Exception e)
        {
            try
            {
                lock (Gate)
                {
                    Bump(HeartbeatWriteFailures);
                    // Recorded once per run of failures, not at every tick: the kept errors are for
                    // what else goes wrong meanwhile. No write is requested — it would fail too.
                    if (!_lastWriteFailed)
                    {
                        _lastWriteFailed = true;
                        Push(HeartbeatWriteFailed, e.GetType().FullName + ": " + e.Message);
                    }
                }
            }
            catch
            {
                // Nothing may escape the pool thread.
            }
        }

        /// <summary>
        /// Replace the file whole: a temporary file in the same folder, flushed, then put in the
        /// old one's place — a reader sees the old file or the new one, never a part.
        /// </summary>
        private static void WriteFile()
        {
            string json = Render();
            string folder = TeePaths.CompanionsDirectory;
            Directory.CreateDirectory(folder);
            string path = Path.Combine(folder, FileName);
            // Never matches `*.heartbeat.json`; one per process, so two 1С never share one.
            string temporary = path + "." + Pid().ToString(CultureInfo.InvariantCulture) + ".tmp";
            byte[] bytes = Utf8NoBom.GetBytes(json);
            try
            {
                using (var stream = new FileStream(temporary, FileMode.Create, FileAccess.Write, FileShare.None))
                {
                    stream.Write(bytes, 0, bytes.Length);
                    stream.Flush(true);
                }
                if (File.Exists(path))
                {
                    // ReplaceFileW on Windows, rename(2) elsewhere.
                    File.Replace(temporary, path, null);
                }
                else
                {
                    File.Move(temporary, path);
                }
            }
            catch
            {
                try
                {
                    File.Delete(temporary);
                }
                catch
                {
                    // Left for the next write to overwrite.
                }
                throw;
            }
            Interlocked.Exchange(ref _lastWriteTimestamp, Stopwatch.GetTimestamp());
            lock (Gate)
            {
                _lastWriteFailed = false;
            }
        }

        private static string Render()
        {
            string identity = Identity();
            string host = Host();
            string rss = "null";
            try
            {
                rss = Environment.WorkingSet.ToString(CultureInfo.InvariantCulture);
            }
            catch
            {
                // null
            }
            var sb = new StringBuilder(2048);
            sb.Append("{\"schema_version\":").Append(SchemaVersion.ToString(CultureInfo.InvariantCulture));
            sb.Append(identity);
            lock (Gate)
            {
                sb.Append(",\"started_at\":");
                SpoolLine.AppendString(sb, _startedAt);
                sb.Append(",\"updated_at\":");
                SpoolLine.AppendString(sb, Now());
                sb.Append(",\"rss_bytes\":").Append(rss);
                sb.Append(",\"host\":").Append(host);
                sb.Append(",\"counters\":{");
                bool first = true;
                foreach (KeyValuePair<string, long> counter in Counters)
                {
                    if (!first)
                    {
                        sb.Append(',');
                    }
                    first = false;
                    SpoolLine.AppendString(sb, counter.Key);
                    sb.Append(':').Append(counter.Value.ToString(CultureInfo.InvariantCulture));
                }
                sb.Append("},\"last_errors\":[");
                for (int i = 0; i < Errors.Count; i++)
                {
                    if (i > 0)
                    {
                        sb.Append(',');
                    }
                    sb.Append("{\"at\":");
                    SpoolLine.AppendString(sb, Errors[i].At);
                    sb.Append(",\"kind\":");
                    SpoolLine.AppendString(sb, Errors[i].Kind);
                    sb.Append(",\"text\":");
                    SpoolLine.AppendString(sb, Errors[i].Text);
                    sb.Append('}');
                }
                sb.Append("]}");
            }
            return sb.ToString();
        }

        /// <summary>`,"component":…,"version":…,"pid":…` — once per process.</summary>
        private static string Identity()
        {
            string identity = Volatile.Read(ref _identity);
            if (identity != null)
            {
                return identity;
            }
            string version = null;
            try
            {
                version = BuildIdentity();
            }
            catch
            {
                // null
            }
            var sb = new StringBuilder(96);
            sb.Append(",\"component\":");
            SpoolLine.AppendString(sb, Component);
            sb.Append(",\"version\":");
            SpoolLine.AppendString(sb, version);
            sb.Append(",\"pid\":").Append(Pid().ToString(CultureInfo.InvariantCulture));
            identity = sb.ToString();
            Volatile.Write(ref _identity, identity);
            return identity;
        }

        /// <summary>
        /// Which build this is: the assembly's informational version, which BuildIdentity.targets
        /// sets to `version+commit` (`0.1.0+16706dfe`, `.dirty` after it, or `0.1.0+unknown` when
        /// git could not say) — the format every site tool shares. At most 64 characters (what the
        /// reader keeps). .NET 4.0 API only (`GetCustomAttributes(Type, bool)`).
        /// </summary>
        internal static string BuildIdentity()
        {
            System.Reflection.Assembly assembly = typeof(Heartbeat).Assembly;
            object[] attributes = assembly.GetCustomAttributes(
                typeof(System.Reflection.AssemblyInformationalVersionAttribute), false);
            string identity = attributes.Length > 0
                ? ((System.Reflection.AssemblyInformationalVersionAttribute)attributes[0]).InformationalVersion
                : null;
            if (string.IsNullOrEmpty(identity))
            {
                identity = assembly.GetName().Version.ToString(3) + "+unknown";
            }
            return identity.Length > 64 ? identity.Substring(0, 64) : identity;
        }

        private static int Pid()
        {
            using (Process current = Process.GetCurrentProcess())
            {
                return current.Id;
            }
        }

        /// <summary>
        /// What the tee is loaded in, as a JSON object — gathered once, on the timer's thread
        /// (never on 1С's); whatever cannot be found is null.
        /// </summary>
        private static string Host()
        {
            string host = Volatile.Read(ref _host);
            if (host != null)
            {
                return host;
            }
            string process = null;
            string processVersion = null;
            string clr = null;
            string os = null;
            string build = null;
            try
            {
                using (Process current = Process.GetCurrentProcess())
                {
                    string file = current.MainModule.FileName;
                    process = Path.GetFileName(file);
                    // 1С's executable: its file version is the platform's (8.3.x.y).
                    processVersion = FileVersionInfo.GetVersionInfo(file).FileVersion;
                }
            }
            catch
            {
                // null
            }
            try
            {
                clr = Environment.Version.ToString();
            }
            catch
            {
                // null
            }
            try
            {
                WindowsVersion(out os, out build);
            }
            catch
            {
                // null
            }
            if (os == null)
            {
                try
                {
                    os = Environment.OSVersion.VersionString;
                }
                catch
                {
                    // null
                }
            }
            var sb = new StringBuilder(256);
            sb.Append("{\"process\":");
            SpoolLine.AppendString(sb, process);
            sb.Append(",\"process_version\":");
            SpoolLine.AppendString(sb, processVersion);
            sb.Append(",\"process_bits\":").Append((IntPtr.Size * 8).ToString(CultureInfo.InvariantCulture));
            sb.Append(",\"clr_version\":");
            SpoolLine.AppendString(sb, clr);
            sb.Append(",\"os_version\":");
            SpoolLine.AppendString(sb, os);
            sb.Append(",\"os_build\":");
            SpoolLine.AppendString(sb, build);
            sb.Append('}');
            host = sb.ToString();
            Volatile.Write(ref _host, host);
            return host;
        }

        /// <summary>
        /// Windows' own name and build, from the registry (read only): `Environment.OSVersion`
        /// is capped at 6.2 for a host whose manifest does not declare Windows 10. NB: on
        /// Windows 11 `ProductName` still says "Windows 10" — the build (22000 and up) tells.
        /// </summary>
        private static void WindowsVersion(out string os, out string build)
        {
            os = null;
            build = null;
            if (Environment.OSVersion.Platform != PlatformID.Win32NT)
            {
                return;
            }
            RegistryView view = Environment.Is64BitOperatingSystem ? RegistryView.Registry64 : RegistryView.Registry32;
            using (RegistryKey hklm = RegistryKey.OpenBaseKey(RegistryHive.LocalMachine, view))
            using (RegistryKey key = hklm.OpenSubKey(@"SOFTWARE\Microsoft\Windows NT\CurrentVersion"))
            {
                if (key == null)
                {
                    return;
                }
                string product = key.GetValue("ProductName") as string;
                string release = (key.GetValue("DisplayVersion") as string) ?? (key.GetValue("ReleaseId") as string);
                string number = (key.GetValue("CurrentBuildNumber") as string) ?? (key.GetValue("CurrentBuild") as string);
                object revision = key.GetValue("UBR");
                if (product != null)
                {
                    os = release == null ? product : product + " " + release;
                }
                if (number != null)
                {
                    build = revision is int
                        ? number + "." + ((int)revision).ToString(CultureInfo.InvariantCulture)
                        : number;
                }
            }
        }

        private static string Now()
        {
            return DateTime.UtcNow.ToString("yyyy-MM-dd'T'HH:mm:ss'Z'", CultureInfo.InvariantCulture);
        }

        /// <summary>Tests only: forget everything, stop the timer.</summary>
        internal static void ResetForTests()
        {
            lock (Gate)
            {
                if (_timer != null)
                {
                    _timer.Dispose();
                    _timer = null;
                }
                Counters.Clear();
                Errors.Clear();
                _lastWriteFailed = false;
                _startedAt = Now();
            }
            Interlocked.Exchange(ref _lastWriteTimestamp, 0);
        }
    }
}
