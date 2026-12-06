// PRRO gateway — the WebCheck tee.
//
// A COM class that 1С creates INSTEAD of `WebCheck.ClassFiscal`. Every call is passed to the
// real WebCheck object unchanged and its answer is returned unchanged; one line describing
// the call is appended to a spool file. That is all it does.
//
// What it must never do:
//   * change, delay beyond its own bookkeeping, or replace WebCheck's answer;
//   * fail a call because recording failed — every recording step is best-effort;
//   * call WebCheck on its own. `StatusBarXML()` CONSUMES the pending Z/X report
//     (ClassFiscal.cs: `All.A.Report = ""`), so "just reading the status" would steal the
//     report from 1С. The tee only records the calls 1С itself makes;
//   * write the key password (see SpoolLine.Redact).
//
// The gateway side (the mirror process) reads the spool; nothing in here talks to the
// gateway, to DPS or to the network.

using System;
using System.Diagnostics;
using System.Reflection;
using System.Runtime.ExceptionServices;
using System.Runtime.InteropServices;
using System.Threading;

namespace PrroWebCheckTee
{
    [ComVisible(true)]
    [Guid("7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013")]
    [ProgId("PrroWebCheckTee.ClassFiscal")]
    [ClassInterface(ClassInterfaceType.AutoDispatch)]
    public partial class ClassFiscalTee
    {
        private readonly object _real;
        private static long _callNumber;

        public ClassFiscalTee()
        {
            // No fallback: without the real WebCheck there is nothing to answer 1С with, and
            // pretending otherwise would be the worst thing this class could do. The exception
            // reaches 1С as "the object could not be created", as if WebCheck were missing.
            _real = RealWebCheck.Create();
        }

        /// <summary>For tests: wrap an object that is already there. Not visible to COM.</summary>
        internal ClassFiscalTee(object real)
        {
            _real = real;
        }

        /// <summary>WebCheck's public field `CheckLine`, passed through.</summary>
        public object CheckLine
        {
            get { return GetField("CheckLine"); }
            set { SetField("CheckLine", value); }
        }

        /// <summary>WebCheck's public field `ServerSetGet`, passed through.</summary>
        public object ServerSetGet
        {
            get { return GetField("ServerSetGet"); }
            set { SetField("ServerSetGet", value); }
        }

        /// <summary>Forward one call to the real object and record it.</summary>
        private object Call(string verb, params string[] arguments)
        {
            DateTimeOffset startedAt = DateTimeOffset.Now;
            Stopwatch watch = Stopwatch.StartNew();
            object result = null;
            Exception thrown = null;
            try
            {
                object[] args = new object[arguments.Length];
                Array.Copy(arguments, args, arguments.Length);
                result = _real.GetType().InvokeMember(
                    verb,
                    BindingFlags.InvokeMethod | BindingFlags.Public | BindingFlags.Instance,
                    null,
                    _real,
                    args);
            }
            catch (TargetInvocationException e)
            {
                thrown = e.InnerException ?? e;
            }
            catch (Exception e)
            {
                thrown = e;
            }
            watch.Stop();

            Record(startedAt, verb, arguments, result, thrown, watch.ElapsedMilliseconds);

            if (thrown != null)
            {
                // Rethrow WebCheck's own exception with its original stack: 1С must see exactly
                // what it would have seen without the tee.
                ExceptionDispatchInfo.Capture(thrown).Throw();
            }
            return result;
        }

        private static void Record(
            DateTimeOffset startedAt,
            string verb,
            string[] arguments,
            object result,
            Exception thrown,
            long elapsedMilliseconds)
        {
            try
            {
                string returned = null;
                if (thrown == null && result != null)
                {
                    returned = result is bool ? ((bool)result ? "true" : "false") : result.ToString();
                }
                string line = SpoolLine.Build(
                    startedAt,
                    Process.GetCurrentProcess().Id,
                    Interlocked.Increment(ref _callNumber),
                    verb,
                    arguments,
                    returned,
                    thrown == null ? null : thrown.GetType().FullName + ": " + thrown.Message,
                    elapsedMilliseconds);
                SpoolFile.Append(line, startedAt);
            }
            catch
            {
                // Recording is best-effort by contract. A full disk, a locked file, a missing
                // directory: 1С's call has already been answered by WebCheck and stays so.
            }
        }

        private object GetField(string name)
        {
            return _real.GetType().InvokeMember(
                name,
                BindingFlags.GetField | BindingFlags.Public | BindingFlags.Instance,
                null,
                _real,
                null);
        }

        private void SetField(string name, object value)
        {
            _real.GetType().InvokeMember(
                name,
                BindingFlags.SetField | BindingFlags.Public | BindingFlags.Instance,
                null,
                _real,
                new[] { value });
        }
    }
}
