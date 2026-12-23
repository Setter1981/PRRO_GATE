// The second way 1С reaches WebCheck: as "подключаемое оборудование" — the 1С add-in
// `AddIn.vk_WebCheck` (WebCheck's `vk_WebCheck` class), spoken to through the classic add-in
// interfaces IInitDone + ILanguageExtender instead of plain method calls.
//
// `vk_WebCheck` creates its own `ClassFiscal` internally (`WebC = new ClassFiscal()`), so the
// tee on `WebCheck.ClassFiscal` never sees that traffic. This class is the same tee one level
// up: 1С creates it INSTEAD of `AddIn.vk_WebCheck`, every interface call goes to the real
// add-in unchanged, and every method call is recorded with its parameters before AND after —
// the add-in hands its results back through the parameters. Conveniently, for the fiscal
// methods it writes back the very XML it passed on to `ClassFiscal` (vk_WebCheck.cs:
// OpenShift / CloseShift / CashInOutcome put the converted XML into parameter 1, ProcessCheck
// into parameter 2), so the mirror needs no second translator.
//
// The same rules as ClassFiscalTee: no fallback, no calls of its own, recording never breaks a
// call, the key password is never written.
//
// The server variant's add-in `AddIn.vk_WebCheckServer` is served by this same code:
// VkWebCheckServerTee (VkWebCheckServerTee.cs) derives from this class and differs only in its
// CLSID, its ProgID, the registry value it finds the real add-in by and the verbs it records.
//
// This class alone has a second mode (AnsweringAddIn.cs, AddInMode = `answer`): what stands
// behind it is then not WebCheck's add-in but one that answers from the gateway. Everything here
// goes on as it is — the calls are passed to it and recorded — but the settings 1С sets are
// recorded without their values, the register's number excepted.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Reflection;
using System.Runtime.ExceptionServices;
using System.Runtime.InteropServices;

namespace PrroWebCheckTee
{
    // The two 1С add-in interfaces. COM identifies an interface by its IID, so these
    // declarations (same IIDs, same vtable order as WebCheck's own, IInitDone.cs /
    // ILanguageExtender.cs) are what 1С queries for.

    [ComVisible(true)]
    [Guid("AB634001-F13D-11d0-A459-004095E1DAEA")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    public interface IInitDone
    {
        void Init([MarshalAs(UnmanagedType.IDispatch)] object pConnection);
        void Done();
        void GetInfo(ref object[] pInfo);
    }

    [ComVisible(true)]
    [Guid("AB634003-F13D-11d0-A459-004095E1DAEA")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    public interface ILanguageExtender
    {
        void RegisterExtensionAs(ref string bstrExtensionName);
        void GetNProps(ref int plProps);
        void FindProp(string bstrPropName, ref int plPropNum);
        void GetPropName(int lPropNum, int lAliasNum, ref string pbstrPropName);
        void GetPropVal(int lPropNum, ref object pvarPropVal);
        void SetPropVal(int lPropNum, ref object varPropVal);
        void IsPropReadable(int lPropNum, ref bool pboolPropRead);
        void IsPropWritable(int lPropNum, ref bool pboolPropWrite);
        void GetNMethods(ref int plMethods);
        void FindMethod(string bstrMethodName, ref int plMethodNum);
        void GetMethodName(int lMethodNum, int lAliasNum, ref string pbstrMethName);
        void GetNParams(int lMethodNum, ref int plParams);
        void GetParamDefValue(int lMethodNum, int lParamNum, ref object pvarParamDefValue);
        void HasRetVal(int lMethodNum, ref bool pboolRetValue);
        void CallAsProc(int lMethodNum, [MarshalAs(UnmanagedType.SafeArray)] ref Array paParams);
        void CallAsFunc(int lMethodNum, ref object pvarRetValue, [MarshalAs(UnmanagedType.SafeArray)] ref Array paParams);
    }

    [ComVisible(true)]
    [Guid("C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14")]
    [ProgId("PrroWebCheckTee.VkWebCheck")]
    [ClassInterface(ClassInterfaceType.AutoDispatch)]
    public class VkWebCheckTee : IInitDone, ILanguageExtender
    {
        /// <summary>The verb an add-in method call is recorded under.</summary>
        public const string CallVerb = SpoolLine.AddInPrefix + "Call";

        /// <summary>The verb an add-in property write is recorded under.</summary>
        public const string SetPropVerb = SpoolLine.AddInPrefix + "SetProp";

        private readonly object _real;

        // The verbs this object records under: CallVerb / SetPropVerb here, the server variant's
        // own in VkWebCheckServerTee.
        private readonly string _callVerb;
        private readonly string _setPropVerb;

        // The real object's own declarations of the two interfaces, when it is a managed object
        // living in this CLR (then a cast to OUR interface types would fail: same IID, different
        // .NET types). When it is a COM proxy instead, ours are used and COM does the rest.
        private readonly Type _initDone;
        private readonly Type _extender;

        // Method number → the name 1С asked for, learnt from 1С's own FindMethod calls.
        private readonly Dictionary<int, string> _names = new Dictionary<int, string>();

        public VkWebCheckTee()
            : this(AddInMode.Behind(TeeSettings.Read(AddInMode.ModeValue), TeeSettings.Read(AddInMode.UrlValue)))
        {
        }

        /// <summary>For tests: wrap an object that is already there. Not visible to COM.</summary>
        internal VkWebCheckTee(object real)
            : this(real, CallVerb, SetPropVerb)
        {
        }

        /// <summary>
        /// Wrap `real`, recording under the given verbs — the one thing in which the server
        /// variant's tee (VkWebCheckServerTee) differs. Not visible to COM.
        /// </summary>
        internal VkWebCheckTee(object real, string callVerb, string setPropVerb)
        {
            _real = real;
            _callVerb = callVerb;
            _setPropVerb = setPropVerb;
            _initDone = InterfaceOf(real, typeof(IInitDone));
            _extender = InterfaceOf(real, typeof(ILanguageExtender));
        }

        /// <summary>Is it the gateway that answers, and no WebCheck behind?</summary>
        private bool Answering
        {
            get { return _real is AnsweringAddIn; }
        }

        private static Type InterfaceOf(object real, Type ours)
        {
            foreach (Type candidate in real.GetType().GetInterfaces())
            {
                if (candidate.GUID == ours.GUID)
                {
                    return candidate;
                }
            }
            return ours;
        }

        /// <summary>Call one interface method on the real add-in; `args` receives the by-ref results.</summary>
        private void Forward(Type contract, string method, object[] args)
        {
            try
            {
                contract.GetMethod(method).Invoke(_real, args);
            }
            catch (TargetInvocationException e)
            {
                // The add-in's own exception, as it was (it raises 1С errors this way).
                ExceptionDispatchInfo.Capture(e.InnerException ?? e).Throw();
            }
        }

        // ---- IInitDone ----------------------------------------------------------------------

        public void Init(object pConnection)
        {
            Forward(_initDone, "Init", new[] { pConnection });
        }

        public void Done()
        {
            Forward(_initDone, "Done", new object[0]);
        }

        public void GetInfo(ref object[] pInfo)
        {
            object[] args = { pInfo };
            Forward(_initDone, "GetInfo", args);
            pInfo = (object[])args[0];
        }

        // ---- ILanguageExtender: the lookups, passed through ----------------------------------

        public void RegisterExtensionAs(ref string bstrExtensionName)
        {
            object[] args = { bstrExtensionName };
            Forward(_extender, "RegisterExtensionAs", args);
            bstrExtensionName = (string)args[0];
        }

        public void GetNProps(ref int plProps)
        {
            object[] args = { plProps };
            Forward(_extender, "GetNProps", args);
            plProps = (int)args[0];
        }

        public void FindProp(string bstrPropName, ref int plPropNum)
        {
            object[] args = { bstrPropName, plPropNum };
            Forward(_extender, "FindProp", args);
            plPropNum = (int)args[1];
        }

        public void GetPropName(int lPropNum, int lAliasNum, ref string pbstrPropName)
        {
            object[] args = { lPropNum, lAliasNum, pbstrPropName };
            Forward(_extender, "GetPropName", args);
            pbstrPropName = (string)args[2];
        }

        public void GetPropVal(int lPropNum, ref object pvarPropVal)
        {
            object[] args = { lPropNum, pvarPropVal };
            Forward(_extender, "GetPropVal", args);
            pvarPropVal = args[1];
        }

        public void IsPropReadable(int lPropNum, ref bool pboolPropRead)
        {
            object[] args = { lPropNum, pboolPropRead };
            Forward(_extender, "IsPropReadable", args);
            pboolPropRead = (bool)args[1];
        }

        public void IsPropWritable(int lPropNum, ref bool pboolPropWrite)
        {
            object[] args = { lPropNum, pboolPropWrite };
            Forward(_extender, "IsPropWritable", args);
            pboolPropWrite = (bool)args[1];
        }

        public void GetNMethods(ref int plMethods)
        {
            object[] args = { plMethods };
            Forward(_extender, "GetNMethods", args);
            plMethods = (int)args[0];
        }

        public void FindMethod(string bstrMethodName, ref int plMethodNum)
        {
            object[] args = { bstrMethodName, plMethodNum };
            Forward(_extender, "FindMethod", args);
            plMethodNum = (int)args[1];
            try
            {
                lock (_names)
                {
                    _names[plMethodNum] = bstrMethodName;
                }
            }
            catch
            {
                // The name is a convenience for whoever reads the spool; never 1С's problem.
            }
        }

        public void GetMethodName(int lMethodNum, int lAliasNum, ref string pbstrMethName)
        {
            object[] args = { lMethodNum, lAliasNum, pbstrMethName };
            Forward(_extender, "GetMethodName", args);
            pbstrMethName = (string)args[2];
        }

        public void GetNParams(int lMethodNum, ref int plParams)
        {
            object[] args = { lMethodNum, plParams };
            Forward(_extender, "GetNParams", args);
            plParams = (int)args[1];
        }

        public void GetParamDefValue(int lMethodNum, int lParamNum, ref object pvarParamDefValue)
        {
            object[] args = { lMethodNum, lParamNum, pvarParamDefValue };
            Forward(_extender, "GetParamDefValue", args);
            pvarParamDefValue = args[2];
        }

        public void HasRetVal(int lMethodNum, ref bool pboolRetValue)
        {
            object[] args = { lMethodNum, pboolRetValue };
            Forward(_extender, "HasRetVal", args);
            pboolRetValue = (bool)args[1];
        }

        // ---- ILanguageExtender: what is recorded ---------------------------------------------

        public void SetPropVal(int lPropNum, ref object varPropVal)
        {
            DateTimeOffset startedAt = DateTimeOffset.Now;
            Stopwatch watch = Stopwatch.StartNew();
            string[] before = { Recorder.Text(lPropNum), Recorder.Text(varPropVal) };
            object[] args = { lPropNum, varPropVal };
            Exception thrown = null;
            try
            {
                Forward(_extender, "SetPropVal", args);
            }
            catch (Exception e)
            {
                thrown = e;
            }
            watch.Stop();
            Recorder.Record(startedAt, _setPropVerb, before, null, null, thrown, watch.ElapsedMilliseconds, Answering);
            if (thrown != null)
            {
                ExceptionDispatchInfo.Capture(thrown).Throw();
            }
            varPropVal = args[1];
        }

        public void CallAsProc(int lMethodNum, ref Array paParams)
        {
            object ignored = null;
            Call("CallAsProc", lMethodNum, false, ref ignored, ref paParams);
        }

        public void CallAsFunc(int lMethodNum, ref object pvarRetValue, ref Array paParams)
        {
            Call("CallAsFunc", lMethodNum, true, ref pvarRetValue, ref paParams);
        }

        private void Call(string how, int method, bool function, ref object returned, ref Array parameters)
        {
            DateTimeOffset startedAt = DateTimeOffset.Now;
            Stopwatch watch = Stopwatch.StartNew();
            string[] before = Describe(method, parameters, true);

            object[] args = function
                ? new[] { method, returned, parameters }
                : new object[] { method, parameters };
            Exception thrown = null;
            try
            {
                Forward(_extender, how, args);
            }
            catch (Exception e)
            {
                thrown = e;
            }
            watch.Stop();

            // 1С gets back exactly what the add-in left in the by-ref slots.
            object result = null;
            Array after = parameters;
            if (thrown == null)
            {
                if (function)
                {
                    result = args[1];
                    after = (Array)args[2];
                }
                else
                {
                    after = (Array)args[1];
                }
            }

            string[] outText = null;
            try
            {
                outText = thrown == null ? Describe(method, after, false) : null;
            }
            catch
            {
                // Recording only.
            }
            Recorder.Record(startedAt, _callVerb, before, outText, result, thrown, watch.ElapsedMilliseconds, Answering);

            if (thrown != null)
            {
                ExceptionDispatchInfo.Capture(thrown).Throw();
            }
            if (function)
            {
                returned = result;
            }
            parameters = after;
        }

        /// <summary>
        /// The parameters as text. Input: [method number, the name 1С used (if it looked one
        /// up), parameter 0, parameter 1, …]. Output: [parameter 0, parameter 1, …].
        /// </summary>
        private string[] Describe(int method, Array parameters, bool input)
        {
            try
            {
                var text = new List<string>();
                if (input)
                {
                    text.Add(Recorder.Text(method));
                    string name;
                    lock (_names)
                    {
                        _names.TryGetValue(method, out name);
                    }
                    text.Add(name);
                }
                if (parameters != null && parameters.Rank == 1)
                {
                    for (int i = parameters.GetLowerBound(0); i <= parameters.GetUpperBound(0); i++)
                    {
                        text.Add(Answering && AnsweringAddIn.IsSecret(method, parameters, i - parameters.GetLowerBound(0))
                            ? SpoolLine.Redacted
                            : Recorder.Text(parameters.GetValue(i)));
                    }
                }
                return text.ToArray();
            }
            catch
            {
                return new string[0];
            }
        }
    }
}
