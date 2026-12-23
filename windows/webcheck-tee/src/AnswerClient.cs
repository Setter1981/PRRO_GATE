// One call of 1С to the answering service (`prro-webcheck-mirror answer`) and its answer: the JSON
// of the contract and the HTTP under it. The contract is in windows/webcheck-mirror/README.md,
// "Answering in WebCheck's place". Only .NET 4.0's own classes: this is built for net40 too.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Net;
using System.Runtime.Serialization.Json;
using System.Text;
using System.Threading;
using System.Xml;
using System.Xml.Linq;

namespace PrroWebCheckTee
{
    internal sealed class AnswerClient
    {
        /// <summary>Where the service listens unless AnswerUrl says otherwise.</summary>
        public const string DefaultUrl = "http://127.0.0.1:18090";

        /// <summary>
        /// When a call is given up: later than the service can answer at the latest (it waits up to
        /// 180 s for a document in progress, and has the earlier document and the status to ask
        /// about). A document given up on earlier would be one 1С was not told of.
        /// </summary>
        public const int TimeoutMilliseconds = 330000;

        /// <summary>What the service answered.</summary>
        internal sealed class Reply
        {
            /// <summary>true / false, a number or a text.</summary>
            public object Returned;

            /// <summary>The parameters after the call, as many as were sent.</summary>
            public object[] Parameters;

            /// <summary>0: no error.</summary>
            public int ErrorNumber;
            public string ErrorText;
        }

        /// <summary>AnswerUrl is not an address the calls may go to. The message is for the cashier.</summary>
        internal sealed class BadAddressException : Exception
        {
            public BadAddressException()
                : base("Адреса служби шлюзу має бути на цьому комп'ютері (AnswerUrl)")
            {
            }
        }

        private readonly Uri _call;
        private readonly int _timeout;

        public AnswerClient(string url)
            : this(url, TimeoutMilliseconds)
        {
        }

        internal AnswerClient(string url, int timeoutMilliseconds)
        {
            _call = CallAddress(url);
            _timeout = timeoutMilliseconds;
        }

        /// <summary>
        /// The address of the calls, or null when `url` is not plain HTTP on this PC: receipts go
        /// there unprotected, and nobody else's service may answer 1С.
        /// </summary>
        internal static Uri CallAddress(string url)
        {
            if (string.IsNullOrEmpty(url) || url.Trim().Length == 0)
            {
                url = DefaultUrl;
            }
            Uri service;
            return Uri.TryCreate(url.Trim(), UriKind.Absolute, out service)
                && service.Scheme == Uri.UriSchemeHttp
                && service.IsLoopback
                    ? new Uri(service, "/v1/addin/call")
                    : null;
        }

        /// <summary>Ask the service. Throws whenever there is no answer that can be trusted.</summary>
        public Reply Call(string session, long number, int method, string name, object[] parameters)
        {
            if (_call == null)
            {
                throw new BadAddressException();
            }
            Process process = Process.GetCurrentProcess();
            string body = Body(session, process.Id, process.SessionId, number, method, name, parameters);
            return Read(Post(Encoding.UTF8.GetBytes(body)), parameters.Length);
        }

        private byte[] Post(byte[] body)
        {
#pragma warning disable SYSLIB0014 // .NET 8 (the tests) prefers HttpClient, which .NET 4.0 has not.
            HttpWebRequest request = (HttpWebRequest)WebRequest.Create(_call);
#pragma warning restore SYSLIB0014
            request.Method = "POST";
            request.ContentType = "application/json";
            request.ContentLength = body.Length;
            request.Timeout = _timeout;
            request.ReadWriteTimeout = _timeout;
            request.KeepAlive = false;
            request.AllowAutoRedirect = false;
            // The PC's proxy settings are 1С's user's; this never leaves the PC.
            request.Proxy = null;
            request.ServicePoint.Expect100Continue = false;
            try
            {
                using (Stream stream = request.GetRequestStream())
                {
                    stream.Write(body, 0, body.Length);
                }
                using (var response = (HttpWebResponse)request.GetResponse())
                using (Stream stream = response.GetResponseStream())
                using (var bytes = new MemoryStream())
                {
                    if (response.StatusCode != HttpStatusCode.OK)
                    {
                        throw new FormatException("not the service's answer");
                    }
                    stream.CopyTo(bytes);
                    return bytes.ToArray();
                }
            }
            catch (WebException e)
            {
                if (e.Response != null)
                {
                    e.Response.Close();
                }
                throw;
            }
        }

        // ---- the JSON ------------------------------------------------------------------------

        internal static string Body(
            string session, int processId, int terminalSession, long number, int method, string name, object[] parameters)
        {
            var sb = new StringBuilder(256);
            sb.Append("{\"v\":1,\"session\":");
            SpoolLine.AppendString(sb, session);
            sb.Append(",\"pid\":").Append(processId.ToString(CultureInfo.InvariantCulture));
            sb.Append(",\"ts_session\":").Append(terminalSession.ToString(CultureInfo.InvariantCulture));
            sb.Append(",\"n\":").Append(number.ToString(CultureInfo.InvariantCulture));
            sb.Append(",\"method\":").Append(method.ToString(CultureInfo.InvariantCulture));
            sb.Append(",\"name\":");
            SpoolLine.AppendString(sb, name);
            sb.Append(",\"params\":[");
            for (int i = 0; i < parameters.Length; i++)
            {
                if (i > 0)
                {
                    sb.Append(',');
                }
                object value = Plain(parameters[i]);
                if (value is bool)
                {
                    sb.Append((bool)value ? "true" : "false");
                }
                else if (value is double)
                {
                    sb.Append(((double)value).ToString("R", CultureInfo.InvariantCulture));
                }
                else if (value is decimal)
                {
                    sb.Append(((decimal)value).ToString(CultureInfo.InvariantCulture));
                }
                else
                {
                    SpoolLine.AppendString(sb, (string)value);
                }
            }
            return sb.Append("]}").ToString();
        }

        /// <summary>
        /// A parameter as the contract carries it: a text, a boolean, a number (decimal, or double
        /// for a binary one) or null.
        /// </summary>
        internal static object Plain(object value)
        {
            if (value == null || value is DBNull || value == Type.Missing)
            {
                return null;
            }
            if (value is string || value is bool || value is decimal)
            {
                return value;
            }
            if (value is double)
            {
                double number = (double)value;
                return double.IsNaN(number) || double.IsInfinity(number) ? null : value;
            }
            if (value is float)
            {
                // By its own digits: 0.1f is 0.1, not 0.10000000149.
                return Plain(double.Parse(
                    ((float)value).ToString("R", CultureInfo.InvariantCulture), CultureInfo.InvariantCulture));
            }
            if (value is sbyte || value is byte || value is short || value is ushort
                || value is int || value is uint || value is long || value is ulong)
            {
                return Convert.ToDecimal(value, CultureInfo.InvariantCulture);
            }
            return Convert.ToString(value, CultureInfo.InvariantCulture);
        }

        /// <summary>Is what came back the value that was sent?</summary>
        internal static bool SameValue(object sent, object received)
        {
            object one = Plain(sent);
            object other = Plain(received);
            if (one == null || other == null || one is string || other is string || one is bool || other is bool)
            {
                return Equals(one, other);
            }
            return Convert.ToDouble(one, CultureInfo.InvariantCulture)
                .Equals(Convert.ToDouble(other, CultureInfo.InvariantCulture));
        }

        /// <summary>The service's answer; anything that is not one throws.</summary>
        internal static Reply Read(byte[] answer, int parameters)
        {
            XElement root;
            using (XmlDictionaryReader reader =
                JsonReaderWriterFactory.CreateJsonReader(answer, XmlDictionaryReaderQuotas.Max))
            {
                root = XElement.Load(reader, LoadOptions.PreserveWhitespace);
            }
            object version = Value(root.Element("v"));
            if (!(version is int) || (int)version != 1)
            {
                throw new FormatException("not the service's answer");
            }
            var after = new List<object>();
            XElement list = root.Element("params");
            if (list != null)
            {
                foreach (XElement item in list.Elements())
                {
                    after.Add(Value(item));
                }
            }
            var reply = new Reply { Returned = Value(root.Element("ret")), Parameters = after.ToArray(), ErrorText = "" };
            if (after.Count != parameters || reply.Returned == null)
            {
                throw new FormatException("not the service's answer");
            }
            XElement error = root.Element("error");
            if (error != null && TypeOf(error) == "object")
            {
                object number = Value(error.Element("code"));
                if (!(number is int))
                {
                    throw new FormatException("not the service's answer");
                }
                reply.ErrorNumber = (int)number;
                reply.ErrorText = Value(error.Element("text")) as string ?? "";
            }
            return reply;
        }

        private static string TypeOf(XElement element)
        {
            return (string)element.Attribute("type");
        }

        private static object Value(XElement element)
        {
            if (element == null)
            {
                throw new FormatException("not the service's answer");
            }
            switch (TypeOf(element))
            {
                case "null":
                    return null;
                case "boolean":
                    return element.Value == "true";
                case "number":
                    int whole;
                    return int.TryParse(element.Value, NumberStyles.AllowLeadingSign, CultureInfo.InvariantCulture, out whole)
                        ? (object)whole
                        : double.Parse(element.Value, NumberStyles.Float, CultureInfo.InvariantCulture);
                case "object":
                case "array":
                    throw new FormatException("not the service's answer");
                default:
                    return element.Value;
            }
        }
    }
}
