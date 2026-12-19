// The hand-written half of the stand-in WebCheckServer.ClassFiscal: what it remembers, what it
// answers and what it leaves in a `ref` parameter.

using System;
using System.Collections.Generic;

public partial class FakeWebCheckServer
{
    public sealed class Seen
    {
        public string Verb;
        public string[] Arguments;
    }

    public readonly List<Seen> Calls = new List<Seen>();

    /// <summary>What each method returns; a method not listed returns `true` / "" by its type.</summary>
    public readonly Dictionary<string, object> Returns = new Dictionary<string, object>();

    /// <summary>A method listed here throws instead of returning (after setting its `ref` parameter).</summary>
    public readonly Dictionary<string, Exception> Throws = new Dictionary<string, Exception>();

    /// <summary>
    /// What a `ref` parameter is set to, by `"Method.parameter"` (`"GetCheckEX.xmlS"`); one not
    /// listed is left as it came in.
    /// </summary>
    public readonly Dictionary<string, string> Sets = new Dictionary<string, string>();

    private string Output(string verb, string parameter, string current)
    {
        return Sets.TryGetValue(verb + "." + parameter, out string value) ? value : current;
    }

    private object Answer(string verb, string[] arguments)
    {
        Calls.Add(new Seen { Verb = verb, Arguments = arguments });
        if (Throws.TryGetValue(verb, out Exception e))
        {
            throw e;
        }
        if (Returns.TryGetValue(verb, out object value))
        {
            return value;
        }
        return typeof(FakeWebCheckServer).GetMethod(verb).ReturnType == typeof(bool) ? (object)true : "";
    }
}
