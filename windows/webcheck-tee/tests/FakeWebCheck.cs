// The hand-written half of the stand-in WebCheck: what it remembers and what it answers.

using System;
using System.Collections.Generic;

public partial class FakeWebCheck
{
    public sealed class Seen
    {
        public string Verb;
        public string[] Arguments;
    }

    public readonly List<Seen> Calls = new List<Seen>();

    /// <summary>What each verb returns; a verb not listed returns `true` / "" by its type.</summary>
    public readonly Dictionary<string, object> Returns = new Dictionary<string, object>();

    /// <summary>A verb listed here throws instead of returning.</summary>
    public readonly Dictionary<string, Exception> Throws = new Dictionary<string, Exception>();

    // WebCheck's two public fields.
    public object CheckLine = "check-line";
    public object ServerSetGet = "server-set-get";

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
        return typeof(FakeWebCheck).GetMethod(verb).ReturnType == typeof(bool) ? (object)true : "";
    }
}
