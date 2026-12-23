// Finding and creating the REAL WebCheck object, and appending to the spool. The Windows-only
// part of the tee: the registry, %ProgramData%, a named mutex.

using System;
using System.IO;
using System.Text;
using System.Threading;
using Microsoft.Win32;

namespace PrroWebCheckTee
{
    /// <summary>Where the tee keeps its two things: its settings and the spool.</summary>
    internal static class TeePaths
    {
        /// <summary>`%ProgramData%\PrroWebCheckTee` — readable and writable by every user of the PC.</summary>
        public static string Root
        {
            get
            {
                return Path.Combine(
                    Environment.GetFolderPath(Environment.SpecialFolder.CommonApplicationData),
                    "PrroWebCheckTee");
            }
        }

        /// <summary>
        /// Where the calls are recorded. `PRRO_WEBCHECK_TEE_SPOOL` overrides it — for tests and
        /// for a PC where %ProgramData% is not the place for it.
        /// </summary>
        public static string SpoolDirectory
        {
            get
            {
                string overridden = Environment.GetEnvironmentVariable("PRRO_WEBCHECK_TEE_SPOOL");
                return string.IsNullOrEmpty(overridden) ? Path.Combine(Root, "spool") : overridden;
            }
        }

        /// <summary>
        /// Where the heartbeat file is kept (Heartbeat.cs), beside the spool. The companions
        /// folder the gateway's telemetry reads. `PRRO_WEBCHECK_TEE_COMPANIONS` overrides it,
        /// as `PRRO_WEBCHECK_TEE_SPOOL` does the spool.
        /// </summary>
        public static string CompanionsDirectory
        {
            get
            {
                string overridden = Environment.GetEnvironmentVariable("PRRO_WEBCHECK_TEE_COMPANIONS");
                return string.IsNullOrEmpty(overridden) ? Path.Combine(Root, "companions") : overridden;
            }
        }
    }

    internal static class RealWebCheck
    {
        // The registry values the installer writes: the CLSIDs that WebCheck's ProgIDs pointed at
        // BEFORE the tee took them over.

        /// <summary>Registry value holding the real class behind `WebCheck.ClassFiscal`.</summary>
        public const string ClassFiscalValue = "RealClsid";

        /// <summary>Registry value holding the real class behind `AddIn.vk_WebCheck`.</summary>
        public const string AddInValue = "RealAddInClsid";

        /// <summary>Registry value holding the real class behind `WebCheckServer.ClassFiscal`.</summary>
        public const string ServerValue = "RealServerClsid";

        /// <summary>Registry value holding the real class behind `AddIn.vk_WebCheckServer`.</summary>
        public const string ServerAddInValue = "RealServerAddInClsid";

        /// <summary>
        /// The CLSIDs of the tee's own four classes. None of them is ever created as "the real
        /// WebCheck": a mis-recorded value must not make one tee class create another tee class
        /// (and loop, or record every call twice).
        /// </summary>
        internal static readonly Guid[] TeeClasses =
        {
            typeof(ClassFiscalTee).GUID,
            typeof(VkWebCheckTee).GUID,
            typeof(ClassFiscalServerTee).GUID,
            typeof(VkWebCheckServerTee).GUID,
        };

        /// <summary>
        /// Create the real WebCheck object whose CLSID the installer recorded under
        /// `valueName`. `own` is the CLSID of the tee class asking — never to be created here,
        /// nor any other of <see cref="TeeClasses"/>.
        /// </summary>
        public static object Create(string valueName, Guid own)
        {
            object real;
            try
            {
                real = CreateUnrecorded(valueName, own);
            }
            catch (Exception e)
            {
                try
                {
                    Heartbeat.Error(
                        Heartbeat.WebCheckNotFoundCounter,
                        Heartbeat.WebCheckNotFound,
                        valueName + ": " + e.GetType().FullName + ": " + e.Message);
                }
                catch
                {
                    // The heartbeat never changes what 1С sees.
                }
                throw;
            }
            try
            {
                Heartbeat.Count(Heartbeat.ObjectsCreated);
            }
            catch
            {
                // As above.
            }
            return real;
        }

        private static object CreateUnrecorded(string valueName, Guid own)
        {
            Guid real = RealClass(ReadRealClsid(valueName), valueName, own);
            return Activator.CreateInstance(Type.GetTypeFromCLSID(real, true));
        }

        /// <summary>
        /// The recorded CLSID `clsid` as the class to create — or why it must not be created. The
        /// pure half of <see cref="Create"/>, tested without a registry.
        /// </summary>
        internal static Guid RealClass(string clsid, string valueName, Guid own)
        {
            if (string.IsNullOrEmpty(clsid))
            {
                throw new InvalidOperationException(
                    "PrroWebCheckTee: the CLSID of the real WebCheck class is not recorded "
                    + @"(HKLM\" + TeeSettings.Key + @"\" + valueName + "). Run install.ps1, or uninstall.ps1 to "
                    + "give the ProgID back to WebCheck.");
            }
            Guid real = new Guid(clsid);
            if (real == own || Array.IndexOf(TeeClasses, real) >= 0)
            {
                // The recorded CLSID is one of the tee's own: creating the asking class would
                // recurse until the stack dies inside 1С; another tee class would record every
                // call twice and still never reach WebCheck.
                throw new InvalidOperationException(
                    "PrroWebCheckTee: the recorded real CLSID (" + valueName + ") is one of the tee's own. Run uninstall.ps1.");
            }
            return real;
        }

        private static string ReadRealClsid(string valueName)
        {
            return TeeSettings.Read(valueName);
        }
    }

    /// <summary>The tee's settings: the text values the scripts keep under its registry key.</summary>
    internal static class TeeSettings
    {
        /// <summary>The key, under HKLM.</summary>
        public const string Key = @"SOFTWARE\PrroWebCheckTee";

        /// <summary>A setting, or null when there is none (or it cannot be read).</summary>
        public static string Read(string valueName)
        {
            // 1С may be a 32-bit or a 64-bit process; the scripts write both registry views.
            foreach (RegistryView view in new[] { RegistryView.Default, RegistryView.Registry32, RegistryView.Registry64 })
            {
                try
                {
                    using (RegistryKey hklm = RegistryKey.OpenBaseKey(RegistryHive.LocalMachine, view))
                    using (RegistryKey key = hklm.OpenSubKey(Key))
                    {
                        string value = key == null ? null : key.GetValue(valueName) as string;
                        if (!string.IsNullOrEmpty(value))
                        {
                            return value;
                        }
                    }
                }
                catch
                {
                    // Try the next view.
                }
            }
            return null;
        }
    }

    /// <summary>Turns one finished call into one spool line. Never throws.</summary>
    internal static class Recorder
    {
        private static long _callNumber;

        public static void Record(
            DateTimeOffset startedAt,
            string verb,
            string[] arguments,
            string[] outArguments,
            object result,
            Exception thrown,
            long elapsedMilliseconds,
            bool answered = false)
        {
            // The heartbeat is counted in memory here; its file is written by its own timer,
            // never on this (1С's) thread. Heartbeat methods swallow everything themselves; the
            // try is for a heartbeat that could not even be initialised.
            try
            {
                if (answered)
                {
                    Heartbeat.Answered(verb);
                }
                else
                {
                    Heartbeat.Forwarded(verb, thrown);
                }
            }
            catch
            {
                // The heartbeat never changes what 1С sees.
            }
            try
            {
                System.Diagnostics.Process process = System.Diagnostics.Process.GetCurrentProcess();
                string line = SpoolLine.Build(
                    startedAt,
                    process.Id,
                    Interlocked.Increment(ref _callNumber),
                    verb,
                    arguments,
                    outArguments,
                    thrown == null ? Text(result) : null,
                    thrown == null ? null : thrown.GetType().FullName + ": " + thrown.Message,
                    elapsedMilliseconds,
                    process.SessionId);
                SpoolFile.Append(line, startedAt);
                Heartbeat.Count(Heartbeat.SpoolLinesWritten);
            }
            catch (Exception e)
            {
                // Recording is best-effort by contract. A full disk, a locked file, a missing
                // directory: the caller's call has already been answered by WebCheck and stays so.
                // It is told to the heartbeat — which cannot throw either.
                try
                {
                    Heartbeat.Error(
                        Heartbeat.SpoolWriteFailures,
                        Heartbeat.SpoolWriteFailed,
                        e.GetType().FullName + ": " + e.Message);
                }
                catch
                {
                    // As above.
                }
            }
        }

        /// <summary>A value as it is written to the spool: culture-independent text, or null.</summary>
        public static string Text(object value)
        {
            if (value == null)
            {
                return null;
            }
            if (value is bool)
            {
                return (bool)value ? "true" : "false";
            }
            IFormattable formattable = value as IFormattable;
            return formattable != null
                ? formattable.ToString(null, System.Globalization.CultureInfo.InvariantCulture)
                : value.ToString();
        }
    }

    internal static class SpoolFile
    {
        private static readonly UTF8Encoding Utf8NoBom = new UTF8Encoding(false);

        /// <summary>
        /// Append one line to the day's spool file. One file per day; a machine-wide mutex keeps
        /// two 1С processes from interleaving bytes. Throws on failure — the caller swallows it.
        /// </summary>
        public static void Append(string line, DateTimeOffset when)
        {
            Directory.CreateDirectory(TeePaths.SpoolDirectory);
            string path = Path.Combine(
                TeePaths.SpoolDirectory,
                "calls-" + when.ToString("yyyyMMdd", System.Globalization.CultureInfo.InvariantCulture) + ".jsonl");
            byte[] bytes = Utf8NoBom.GetBytes(line + "\n");

            bool owned = false;
            using (var mutex = new Mutex(false, @"Global\PrroWebCheckTeeSpool"))
            {
                try
                {
                    try
                    {
                        // Bounded: a stuck writer must cost 1С two seconds at most, once.
                        owned = mutex.WaitOne(2000);
                    }
                    catch (AbandonedMutexException)
                    {
                        owned = true;
                    }
                    if (!owned)
                    {
                        throw new TimeoutException("spool mutex not acquired");
                    }
                    using (var stream = new FileStream(path, FileMode.Append, FileAccess.Write, FileShare.Read))
                    {
                        stream.Write(bytes, 0, bytes.Length);
                        stream.Flush(true);
                    }
                }
                finally
                {
                    if (owned)
                    {
                        mutex.ReleaseMutex();
                    }
                }
            }
        }
    }
}
