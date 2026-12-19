// The third way 1С reaches WebCheck: the SERVER variant's COM class
// `WebCheckServer.ClassFiscal` (a separate library shipped beside WebCheck). The same tee as
// ClassFiscalTee, for that class: 1С creates this INSTEAD of it, every call goes to the real
// object unchanged, its answer comes back unchanged, and one line per call is appended to the
// spool — under the verb `Server.<method>`, so that no reader takes it for the client class's
// call of the same name.
//
// What differs from the client class: its methods (tools/classfiscalserver_methods.txt — no
// `Show…` dialogs, `StatusBarXML` takes an argument, no public fields), and five `…EX` methods
// that hand a result back through a `ref string`. For those the line carries `args` = the values
// going in (the `ref` one's incoming value too) and `out` = every parameter as it is after the
// call, in order — the convention of `AddIn.Call`.
//
// The same rules as ClassFiscalTee: no fallback; no call of its own (in particular never
// `StatusBarXML`); recording is best-effort and never changes what 1С sees; the key password is
// never written (SpoolLine.Redact).

using System;
using System.Diagnostics;
using System.Globalization;
using System.Reflection;
using System.Runtime.ExceptionServices;
using System.Runtime.InteropServices;

namespace PrroWebCheckTee
{
    [ComVisible(true)]
    [Guid("BC537C5E-6C47-4F49-9F0D-CDC1F78B3BC1")]
    [ProgId("PrroWebCheckTee.ClassFiscalServer")]
    [ClassInterface(ClassInterfaceType.AutoDispatch)]
    public partial class ClassFiscalServerTee
    {
        private readonly object _real;

        public ClassFiscalServerTee()
        {
            // No fallback (see ClassFiscalTee): without the real object there is nothing to
            // answer 1С with; creating the tee fails as if WebCheck's server library were missing.
            _real = RealWebCheck.Create(RealWebCheck.ServerValue, typeof(ClassFiscalServerTee).GUID);
        }

        /// <summary>For tests: wrap an object that is already there. Not visible to COM.</summary>
        internal ClassFiscalServerTee(object real)
        {
            _real = real;
        }

        /// <summary>Forward one call without `ref` parameters to the real object and record it.</summary>
        private object Call(string method, params string[] arguments)
        {
            return Forward(method, arguments, null);
        }

        /// <summary>
        /// Forward one call whose parameters at the positions `byRef` are `ref`. On return
        /// `arguments` holds, at those positions, what the real object left there — and is left
        /// as it came when the real object threw (the exception is rethrown, so the caller never
        /// reads it then).
        /// </summary>
        private object CallByRef(string method, string[] arguments, params int[] byRef)
        {
            return Forward(method, arguments, byRef);
        }

        private object Forward(string method, string[] arguments, int[] byRef)
        {
            string verb = SpoolLine.ServerPrefix + method;
            DateTimeOffset startedAt = DateTimeOffset.Now;
            Stopwatch watch = Stopwatch.StartNew();
            object result = null;
            Exception thrown = null;
            object[] args = new object[arguments.Length];
            Array.Copy(arguments, args, arguments.Length);
            try
            {
                // A COM object (the real class reached through COM, not a managed object in this
                // CLR) writes a by-ref result back only where the modifier marks the position as
                // by-ref; for a managed object the modifier changes nothing.
                ParameterModifier[] modifiers = null;
                if (byRef != null && byRef.Length > 0)
                {
                    var modifier = new ParameterModifier(args.Length);
                    foreach (int position in byRef)
                    {
                        modifier[position] = true;
                    }
                    modifiers = new[] { modifier };
                }
                result = _real.GetType().InvokeMember(
                    method,
                    BindingFlags.InvokeMethod | BindingFlags.Public | BindingFlags.Instance,
                    null,
                    _real,
                    args,
                    modifiers,
                    null,
                    null);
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

            // Every parameter as it is after the call; only for a method with `ref` parameters,
            // and only when it returned.
            string[] after = null;
            if (thrown == null && byRef != null)
            {
                after = new string[args.Length];
                for (int i = 0; i < args.Length; i++)
                {
                    after[i] = AsString(args[i]);
                }
            }

            // Recorded BEFORE `arguments` takes the results: the line's `args` are the values
            // that went in.
            Recorder.Record(startedAt, verb, arguments, after, result, thrown, watch.ElapsedMilliseconds);

            if (thrown != null)
            {
                // The real object's own exception, with its original stack: 1С must see exactly
                // what it would have seen without the tee. `arguments` is untouched.
                ExceptionDispatchInfo.Capture(thrown).Throw();
            }
            if (after != null)
            {
                foreach (int position in byRef)
                {
                    arguments[position] = after[position];
                }
            }
            return result;
        }

        /// <summary>
        /// What the real object left in a `ref string` parameter: a string (or null) — anything
        /// else, which a `ref string` cannot hold, as culture-free text rather than a failed call.
        /// </summary>
        private static string AsString(object value)
        {
            if (value == null)
            {
                return null;
            }
            string text = value as string;
            return text ?? Convert.ToString(value, CultureInfo.InvariantCulture);
        }
    }
}
