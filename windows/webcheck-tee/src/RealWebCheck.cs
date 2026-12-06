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
    }

    internal static class RealWebCheck
    {
        /// <summary>
        /// The registry value the installer writes: the CLSID that `WebCheck.ClassFiscal`
        /// pointed at BEFORE the tee took the ProgID over.
        /// </summary>
        private const string SettingsKey = @"SOFTWARE\PrroWebCheckTee";
        private const string RealClsidValue = "RealClsid";

        public static object Create()
        {
            string clsid = ReadRealClsid();
            if (string.IsNullOrEmpty(clsid))
            {
                throw new InvalidOperationException(
                    "PrroWebCheckTee: the CLSID of the real WebCheck.ClassFiscal is not recorded "
                    + @"(HKLM\" + SettingsKey + @"\" + RealClsidValue + "). Run install.ps1, or uninstall.ps1 to "
                    + "give the ProgID back to WebCheck.");
            }
            Guid real = new Guid(clsid);
            if (real == typeof(ClassFiscalTee).GUID)
            {
                // The recorded CLSID is the tee's own: creating it would recurse until the
                // stack dies inside 1С.
                throw new InvalidOperationException(
                    "PrroWebCheckTee: the recorded real CLSID is the tee's own. Run uninstall.ps1.");
            }
            return Activator.CreateInstance(Type.GetTypeFromCLSID(real, true));
        }

        private static string ReadRealClsid()
        {
            // 1С may be a 32-bit or a 64-bit process; the installer writes both registry views.
            foreach (RegistryView view in new[] { RegistryView.Default, RegistryView.Registry32, RegistryView.Registry64 })
            {
                try
                {
                    using (RegistryKey hklm = RegistryKey.OpenBaseKey(RegistryHive.LocalMachine, view))
                    using (RegistryKey key = hklm.OpenSubKey(SettingsKey))
                    {
                        string value = key == null ? null : key.GetValue(RealClsidValue) as string;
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
