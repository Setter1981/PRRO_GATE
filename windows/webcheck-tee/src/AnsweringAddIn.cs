// The second mode of the equipment add-in's class (AddInMode = `answer`): there is no WebCheck.
// This object stands where VkWebCheckTee otherwise keeps the real add-in, so everything around it
// — what 1С calls, what is recorded — is VkWebCheckTee's own, unchanged.
//
// It answers by itself what never changes: the names and numbers of the methods, the property,
// the last error. Every method call goes to the answering service on this PC
// (`prro-webcheck-mirror answer`, AnswerClient.cs), and what the service says is what 1С reads.
//
// What it must never do:
//   * throw into 1С. No service, or nonsense from it: the call returns false and GetLastError
//     says 4, «Шлюз не відповідає»;
//   * create or call WebCheck;
//   * send or record the cashier key's file or password. 1С still has them in its settings and
//     sets them; the gateway holds the keys, so they are accepted here and go nowhere.

using System;
using System.Threading;

namespace PrroWebCheckTee
{
    /// <summary>How the add-in's class works: which mode, and what stands behind it.</summary>
    internal static class AddInMode
    {
        /// <summary>Registry value: <see cref="Tee"/> (the same as none) or <see cref="Answer"/>.</summary>
        public const string ModeValue = "AddInMode";

        /// <summary>Registry value: where the answering service listens.</summary>
        public const string UrlValue = "AnswerUrl";

        /// <summary>Every call goes to the real WebCheck and is recorded.</summary>
        public const string Tee = "tee";

        /// <summary>Every call is answered from the gateway; WebCheck is not created.</summary>
        public const string Answer = "answer";

        /// <summary>What VkWebCheckTee passes 1С's calls to.</summary>
        public static object Behind(string mode, string url)
        {
            string chosen = (mode ?? "").Trim().ToLowerInvariant();
            if (chosen.Length == 0 || chosen == Tee)
            {
                return RealWebCheck.Create(RealWebCheck.AddInValue, typeof(VkWebCheckTee).GUID);
            }
            if (chosen == Answer)
            {
                Heartbeat.Count(Heartbeat.ObjectsCreated);
                return new AnsweringAddIn(new AnswerClient(url));
            }
            // Neither guess is safe: WebCheck and the gateway are two different registers. 1С sees
            // "the object could not be created".
            throw new InvalidOperationException(
                "PrroWebCheckTee: " + ModeValue + " is neither `" + Tee + "` nor `" + Answer + "`. Run mode.ps1.");
        }
    }

    internal sealed class AnsweringAddIn : IInitDone, ILanguageExtender
    {
        internal sealed class Method
        {
            public readonly string English;
            public readonly string Russian;
            public readonly int Parameters;

            public Method(string english, string russian, int parameters)
            {
                English = english;
                Russian = russian;
                Parameters = parameters;
            }
        }

        /// <summary>
        /// The add-in's methods; the index is the number. The tests compare the table with
        /// windows/webcheck-mirror/tests/fixtures/addin_methods.tsv, as the service's tests do.
        /// </summary>
        internal static readonly Method[] Methods =
        {
            new Method("SetParameter", "УстановитьПараметр", 2),
            new Method("GetParameters", "ПолучитьПараметры", 1),
            new Method("Open", "Подключить", 1),
            new Method("GetLastError", "ПолучитьОшибку", 1),
            new Method("Close", "Отключить", 1),
            new Method("OpenShift", "ОткрытьСмену", 5),
            new Method("CloseShift", "ЗакрытьСмену", 5),
            new Method("CashInOutcome", "НапечататьЧекВнесенияВыемки", 3),
            new Method("GetDescription", "ПолучитьОписание", 7),
            new Method("GetAdditionalActions", "ПолучитьДополнительныеДействия", 1),
            new Method("GetVersion", "ПолучитьНомерВерсии", 0),
            new Method("DeviceTest", "ТестУстройства", 2),
            new Method("GetDataKKT", "ПолучитьПараметрыККТ", 2),
            new Method("GetCurrentStatus", "ПолучитьТекущееСостояние", 5),
            new Method("ProcessCheck", "СформироватьЧек", 7),
            new Method("DoAdditionalAction", "ВыполнитьДополнительноеДействие", 1),
            new Method("PrintByCheckFn", "ПечатьЧека", 1),
            new Method("GetLineLength", "ПолучитьШиринуСтроки", 2),
            new Method("PrintXReport", "НапечататьОтчетБезГашения", 2),
        };

        internal const string ExtensionName = "vk_WebCheck";
        internal const string PropertyEnglish = "vkFN";
        internal const string PropertyRussian = "вкФН";

        internal const int SetParameterMethod = 0;
        internal const int GetLastErrorMethod = 3;

        internal const int OtherError = 1;
        internal const int NoConnection = 4;
        internal const string NoAnswer = "Шлюз не відповідає";

        private readonly AnswerClient _service;

        // This object, as the service knows it.
        private readonly string _session = Guid.NewGuid().ToString("D");
        private long _calls;

        // The register 1С set, and whether the service still has to be told.
        private string _register = "";
        private bool _registerToSend;

        // The last call's error. Kept here and not asked for: the service names it in every
        // answer, and it must be there when the service is not.
        private int _errorNumber;
        private string _errorText = "";

        public AnsweringAddIn(AnswerClient service)
        {
            _service = service;
        }

        // ---- IInitDone ----------------------------------------------------------------------

        public void Init(object pConnection)
        {
        }

        public void Done()
        {
        }

        public void GetInfo(ref object[] pInfo)
        {
            if (pInfo == null || pInfo.Length == 0)
            {
                pInfo = new object[1];
            }
            pInfo[0] = "0300";
        }

        // ---- ILanguageExtender: the lookups --------------------------------------------------

        public void RegisterExtensionAs(ref string bstrExtensionName)
        {
            bstrExtensionName = ExtensionName;
        }

        public void GetNProps(ref int plProps)
        {
            plProps = 1;
        }

        public void FindProp(string bstrPropName, ref int plPropNum)
        {
            plPropNum = Same(bstrPropName, PropertyEnglish) || Same(bstrPropName, PropertyRussian) ? 0 : -1;
        }

        public void GetPropName(int lPropNum, int lAliasNum, ref string pbstrPropName)
        {
            pbstrPropName = lPropNum != 0 ? "" : lAliasNum == 0 ? PropertyEnglish : PropertyRussian;
        }

        public void GetPropVal(int lPropNum, ref object pvarPropVal)
        {
            pvarPropVal = lPropNum == 0 ? _register : null;
        }

        public void SetPropVal(int lPropNum, ref object varPropVal)
        {
            if (lPropNum != 0)
            {
                return;
            }
            try
            {
                SetError(0, "");
                _register = (Recorder.Text(varPropVal) ?? "").Trim();
                _registerToSend = true;
                SendRegister();
            }
            catch (Exception e)
            {
                // The register is kept: it goes with the next call.
                NotAnswered(e);
            }
        }

        public void IsPropReadable(int lPropNum, ref bool pboolPropRead)
        {
            pboolPropRead = lPropNum == 0;
        }

        public void IsPropWritable(int lPropNum, ref bool pboolPropWrite)
        {
            pboolPropWrite = lPropNum == 0;
        }

        public void GetNMethods(ref int plMethods)
        {
            plMethods = Methods.Length;
        }

        public void FindMethod(string bstrMethodName, ref int plMethodNum)
        {
            plMethodNum = Array.FindIndex(
                Methods, m => Same(bstrMethodName, m.English) || Same(bstrMethodName, m.Russian));
        }

        public void GetMethodName(int lMethodNum, int lAliasNum, ref string pbstrMethName)
        {
            pbstrMethName = !Known(lMethodNum) ? ""
                : lAliasNum == 0 ? Methods[lMethodNum].English : Methods[lMethodNum].Russian;
        }

        public void GetNParams(int lMethodNum, ref int plParams)
        {
            plParams = Known(lMethodNum) ? Methods[lMethodNum].Parameters : 0;
        }

        public void GetParamDefValue(int lMethodNum, int lParamNum, ref object pvarParamDefValue)
        {
            pvarParamDefValue = null;
        }

        public void HasRetVal(int lMethodNum, ref bool pboolRetValue)
        {
            pboolRetValue = Known(lMethodNum);
        }

        // ---- ILanguageExtender: the calls ----------------------------------------------------

        public void CallAsProc(int lMethodNum, ref Array paParams)
        {
            object ignored = null;
            CallAsFunc(lMethodNum, ref ignored, ref paParams);
        }

        public void CallAsFunc(int lMethodNum, ref object pvarRetValue, ref Array paParams)
        {
            try
            {
                pvarRetValue = Answer(lMethodNum, ref paParams);
            }
            catch (Exception e)
            {
                NotAnswered(e);
                pvarRetValue = false;
            }
        }

        private object Answer(int method, ref Array parameters)
        {
            if (method == GetLastErrorMethod)
            {
                Put(ref parameters, 0, _errorText);
                return _errorNumber;
            }
            SetError(0, "");
            if (!Known(method))
            {
                SetError(OtherError, "Невідомий метод (UNKNOWN_METHOD)");
                return false;
            }

            object[] given = Values(parameters);
            bool register = false;
            if (method == SetParameterMethod)
            {
                string name = NameIn(given);
                if (NamesTheKey(name))
                {
                    return true;
                }
                register = NamesTheRegister(name);
                if (register)
                {
                    _register = given.Length > 1 ? (Recorder.Text(given[1]) ?? "").Trim() : "";
                    _registerToSend = true;
                }
                else if (given.Length > 1)
                {
                    // Whatever it is, the service has no use for it.
                    given[1] = null;
                }
            }
            else
            {
                SendRegister();
            }

            AnswerClient.Reply reply = Ask(method, given);
            if (register)
            {
                _registerToSend = false;
            }
            for (int i = 0; i < given.Length; i++)
            {
                // A parameter the service returned as it came stays the very value 1С passed.
                if (!AnswerClient.SameValue(given[i], reply.Parameters[i]))
                {
                    Put(ref parameters, i, reply.Parameters[i]);
                }
            }
            SetError(reply.ErrorNumber, reply.ErrorText);
            return reply.Returned;
        }

        /// <summary>
        /// The register, if the service has not heard of it yet: 1С rarely looks at what setting
        /// it returned, and calls on.
        /// </summary>
        private void SendRegister()
        {
            if (_registerToSend)
            {
                Ask(SetParameterMethod, new object[] { "fn", _register });
                _registerToSend = false;
            }
        }

        private AnswerClient.Reply Ask(int method, object[] parameters)
        {
            return _service.Call(
                _session, Interlocked.Increment(ref _calls), method, Methods[method].English, parameters);
        }

        private void NotAnswered(Exception e)
        {
            SetError(NoConnection, e is AnswerClient.BadAddressException ? e.Message : NoAnswer);
            // Neither the call nor the answer: only what went wrong.
            Heartbeat.Error(
                Heartbeat.AnswerFailures,
                Heartbeat.AnswerFailed,
                e.GetType().FullName + (e is System.Net.WebException ? ": " + e.Message : ""));
        }

        private void SetError(int number, string text)
        {
            _errorNumber = number;
            _errorText = text ?? "";
        }

        // ---- the parameters ------------------------------------------------------------------

        /// <summary>
        /// Is parameter `index` of this call one that is never written down? Of the settings 1С
        /// sets, everything but the register's number.
        /// </summary>
        internal static bool IsSecret(int method, Array parameters, int index)
        {
            return method == SetParameterMethod
                && index > 0
                && !NamesTheRegister(NameIn(Values(parameters)));
        }

        private static bool NamesTheRegister(string name)
        {
            return Same(name, "fn") || Same(name, "фн");
        }

        private static bool NamesTheKey(string name)
        {
            foreach (string part in new[] { "pass", "path", "парол" })
            {
                if (name.IndexOf(part, StringComparison.OrdinalIgnoreCase) >= 0)
                {
                    return true;
                }
            }
            return false;
        }

        private static string NameIn(object[] parameters)
        {
            return parameters.Length == 0 ? "" : (Recorder.Text(parameters[0]) ?? "").Trim();
        }

        private static bool Same(string one, string other)
        {
            return string.Equals(one == null ? null : one.Trim(), other, StringComparison.OrdinalIgnoreCase);
        }

        private static bool Known(int method)
        {
            return method >= 0 && method < Methods.Length;
        }

        private static object[] Values(Array parameters)
        {
            if (parameters == null || parameters.Rank != 1)
            {
                return new object[0];
            }
            object[] values = new object[parameters.Length];
            for (int i = 0; i < values.Length; i++)
            {
                values[i] = parameters.GetValue(parameters.GetLowerBound(0) + i);
            }
            return values;
        }

        private static void Put(ref Array parameters, int index, object value)
        {
            if (parameters == null || parameters.Rank != 1 || index >= parameters.Length)
            {
                return;
            }
            try
            {
                parameters.SetValue(value, parameters.GetLowerBound(0) + index);
            }
            catch (InvalidCastException)
            {
                // An array of one type (all texts, say) that cannot hold the answer.
                object[] any = Values(parameters);
                any[index] = value;
                parameters = any;
            }
        }
    }
}
