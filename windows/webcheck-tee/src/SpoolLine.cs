// The pure part of the tee: what a recorded call looks like on disk, and what is never
// written. No Windows, no COM, no I/O — so it is unit-tested on any platform
// (windows/webcheck-tee/tests).

using System;
using System.Globalization;
using System.Text;
using System.Text.RegularExpressions;

namespace PrroWebCheckTee
{
    /// <summary>One recorded call of the POS into WebCheck, as one JSON line.</summary>
    public static class SpoolLine
    {
        /// <summary>Version of the line format. The mirror refuses a version it does not know.</summary>
        public const int FormatVersion = 1;

        // The key password. 1С passes it to WebCheck in several verbs and in five spellings
        // (keypass / keyPass / Keypass / KeyPass / KEYPASS — ClassFiscal.cs). It is matched
        // as: any attribute or element whose NAME contains "pass" anywhere — at the start
        // too (`password`, `pass`) — case-insensitively.
        private static readonly Regex PassAttribute = new Regex(
            @"(?<![\w.\-])(?<name>[\w.\-]*pass[\w.\-]*)(?<eq>\s*=\s*)(?<q>[""'])(?<value>.*?)\k<q>",
            RegexOptions.IgnoreCase | RegexOptions.Singleline | RegexOptions.CultureInvariant);

        private static readonly Regex PassElement = new Regex(
            @"<(?<name>[\w.\-]*pass[\w.\-]*)(?<attrs>(\s[^<>]*)?)>(?<value>.*?)</\k<name>\s*>",
            RegexOptions.IgnoreCase | RegexOptions.Singleline | RegexOptions.CultureInvariant);

        /// <summary>The placeholder a secret is replaced with.</summary>
        public const string Redacted = "***";

        /// <summary>
        /// Remove every key password from a call argument before it is written anywhere. Applied
        /// to EVERY argument of EVERY verb — not only to the verbs known to carry one — so a
        /// verb that starts carrying it tomorrow is covered today.
        /// </summary>
        public static string Redact(string argument)
        {
            if (string.IsNullOrEmpty(argument))
            {
                return argument;
            }
            string s = PassAttribute.Replace(argument, m =>
                m.Groups["name"].Value + m.Groups["eq"].Value + m.Groups["q"].Value + Redacted + m.Groups["q"].Value);
            s = PassElement.Replace(s, m =>
                "<" + m.Groups["name"].Value + m.Groups["attrs"].Value + ">" + Redacted + "</" + m.Groups["name"].Value + ">");
            return s;
        }

        /// <summary>
        /// Redact the arguments of one call. `WriteSettingsINI(fn, name, value)` is the one verb
        /// whose secret is positional: the value is dropped when the setting's NAME mentions a
        /// password. The rule goes by the METHOD's name, whichever of WebCheck's classes it was
        /// called on: `Server.WriteSettingsINI` is held to it too — the server class has no such
        /// method today, and one that appears tomorrow is covered today.
        /// </summary>
        public static string[] RedactArguments(string verb, string[] arguments)
        {
            string[] result = new string[arguments == null ? 0 : arguments.Length];
            for (int i = 0; i < result.Length; i++)
            {
                result[i] = Redact(arguments[i]);
            }
            string method = verb != null && verb.StartsWith(ServerPrefix, StringComparison.Ordinal)
                ? verb.Substring(ServerPrefix.Length)
                : verb;
            if (string.Equals(method, "WriteSettingsINI", StringComparison.OrdinalIgnoreCase)
                && result.Length == 3
                && result[1] != null
                && result[1].IndexOf("pass", StringComparison.OrdinalIgnoreCase) >= 0)
            {
                result[2] = Redacted;
            }
            if (verb != null && verb.StartsWith(AddInPrefix, StringComparison.Ordinal))
            {
                RedactNamedValues(result);
            }
            return result;
        }

        /// <summary>
        /// Verbs recorded from the equipment-driver add-in start with this — those of the server
        /// variant's add-in too (<see cref="ServerAddInPrefix"/>), so the named-value redaction
        /// below holds for both.
        /// </summary>
        public const string AddInPrefix = "AddIn.";

        /// <summary>
        /// Verbs recorded from the SERVER variant's class `WebCheckServer.ClassFiscal` start with
        /// this: method `X` is recorded as `Server.X`, so no reader takes it for the client
        /// class's `X` (ClassFiscalServerTee).
        /// </summary>
        public const string ServerPrefix = "Server.";

        /// <summary>
        /// Verbs recorded from the server variant's add-in `AddIn.vk_WebCheckServer` start with
        /// this: `AddIn.Server.Call`, `AddIn.Server.SetProp` (VkWebCheckServerTee). Its method
        /// numbers are its own, not `vk_WebCheck`'s.
        /// </summary>
        public const string ServerAddInPrefix = AddInPrefix + ServerPrefix;

        /// <summary>
        /// The add-in passes settings as two positional parameters, name then value —
        /// `SetP("keypass", "…")` (vk_WebCheck.cs, method 0). So in an add-in call, a short
        /// parameter that NAMES a password hides the parameter that follows it.
        /// </summary>
        private static void RedactNamedValues(string[] values)
        {
            for (int i = 0; i + 1 < values.Length; i++)
            {
                string name = values[i];
                if (name == null || name.Length > 64 || name.IndexOf('<') >= 0)
                {
                    continue;
                }
                if (name.IndexOf("pass", StringComparison.OrdinalIgnoreCase) >= 0
                    || name.IndexOf("парол", StringComparison.OrdinalIgnoreCase) >= 0)
                {
                    values[i + 1] = Redacted;
                }
            }
        }

        /// <summary>
        /// Build the JSON line for one call (no trailing newline). `returned` is the verb's return
        /// value rendered as text (`true` / `false` / the string), or null when the verb threw.
        /// </summary>
        public static string Build(
            DateTimeOffset startedAt,
            int processId,
            long callNumber,
            string verb,
            string[] arguments,
            string returned,
            string error,
            long elapsedMilliseconds)
        {
            return Build(startedAt, processId, callNumber, verb, arguments, null, returned, error, elapsedMilliseconds);
        }

        /// <summary>
        /// The same, with the parameters as they were AFTER the call (`out`) — the add-in hands
        /// results back through its parameters, and so do the server class's `…EX` methods
        /// through their `ref` one. `outArguments == null` leaves the field out.
        /// `terminalSession`, the Windows session of the 1С process, is a field a reader may skip:
        /// on a terminal server a `pid` alone does not say, afterwards, whose 1С it was.
        /// </summary>
        public static string Build(
            DateTimeOffset startedAt,
            int processId,
            long callNumber,
            string verb,
            string[] arguments,
            string[] outArguments,
            string returned,
            string error,
            long elapsedMilliseconds,
            int? terminalSession = null)
        {
            string[] args = RedactArguments(verb, arguments);
            var sb = new StringBuilder(256);
            sb.Append("{\"v\":").Append(FormatVersion.ToString(CultureInfo.InvariantCulture));
            sb.Append(",\"ts\":");
            AppendString(sb, startedAt.ToString("yyyy-MM-ddTHH:mm:ss.fffffffzzz", CultureInfo.InvariantCulture));
            sb.Append(",\"pid\":").Append(processId.ToString(CultureInfo.InvariantCulture));
            sb.Append(",\"n\":").Append(callNumber.ToString(CultureInfo.InvariantCulture));
            sb.Append(",\"verb\":");
            AppendString(sb, verb);
            sb.Append(",\"args\":[");
            for (int i = 0; i < args.Length; i++)
            {
                if (i > 0)
                {
                    sb.Append(',');
                }
                AppendString(sb, args[i]);
            }
            sb.Append(']');
            if (outArguments != null)
            {
                // Redacted against the names in the INPUT too: `SetP("keypass", …)` comes back
                // with the same two parameters.
                string[] outs = RedactArguments(verb, outArguments);
                sb.Append(",\"out\":[");
                for (int i = 0; i < outs.Length; i++)
                {
                    if (i > 0)
                    {
                        sb.Append(',');
                    }
                    AppendString(sb, outs[i]);
                }
                sb.Append(']');
            }
            sb.Append(",\"ret\":");
            // A return value is WebCheck's own output, but `GetSettingsINI` can hand back a
            // stored secret, so it goes through the same filter.
            AppendString(sb, Redact(returned));
            sb.Append(",\"error\":");
            AppendString(sb, error);
            sb.Append(",\"elapsed_ms\":").Append(elapsedMilliseconds.ToString(CultureInfo.InvariantCulture));
            if (terminalSession.HasValue)
            {
                sb.Append(",\"ts_session\":").Append(terminalSession.Value.ToString(CultureInfo.InvariantCulture));
            }
            sb.Append('}');
            return sb.ToString();
        }

        /// <summary>Append a JSON string literal, or `null`.</summary>
        public static void AppendString(StringBuilder sb, string value)
        {
            if (value == null)
            {
                sb.Append("null");
                return;
            }
            sb.Append('"');
            foreach (char c in value)
            {
                switch (c)
                {
                    case '"': sb.Append("\\\""); break;
                    case '\\': sb.Append("\\\\"); break;
                    case '\n': sb.Append("\\n"); break;
                    case '\r': sb.Append("\\r"); break;
                    case '\t': sb.Append("\\t"); break;
                    case '\b': sb.Append("\\b"); break;
                    case '\f': sb.Append("\\f"); break;
                    default:
                        // Control characters, and the two code points that are valid JSON but
                        // break a "one object per line" reader in some languages.
                        if (c < 0x20 || c == (char)0x2028 || c == (char)0x2029)
                        {
                            sb.Append("\\u").Append(((int)c).ToString("x4", CultureInfo.InvariantCulture));
                        }
                        else
                        {
                            sb.Append(c);
                        }
                        break;
                }
            }
            sb.Append('"');
        }
    }
}
