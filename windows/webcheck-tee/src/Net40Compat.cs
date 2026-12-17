// Stand-ins for the only two .NET 4.5 APIs the tee's sources use, compiled ONLY into the net40
// build (an old Windows — Vista — may have no .NET newer than 4.0). The net461 build does not
// compile this file at all (PrroWebCheckTee.csproj) and uses the real System.Threading.Volatile
// and System.Runtime.ExceptionServices.ExceptionDispatchInfo exactly as before.
//
// They are declared in the tee's own namespace: in the net40 build the unqualified names in
// Heartbeat.cs, ClassFiscalTee.cs and VkWebCheckTee.cs resolve to them (a type of the enclosing
// namespace is found before one brought in by `using`), so those files are not changed.
//
// The tests compile them too, on .NET 8, with `-p:TeeNet40=true` (tests/PrroWebCheckTee.Tests.csproj).

#if NET40
using System;
using System.Threading;

namespace PrroWebCheckTee
{
    /// <summary>
    /// System.Threading.Volatile (4.5), for the reads and writes Heartbeat.cs makes: the plain
    /// access with a full memory barrier — what 4.0's own Thread.VolatileRead / VolatileWrite do.
    /// A full barrier is stronger than Volatile's acquire / release, never weaker.
    /// </summary>
    internal static class Volatile
    {
        public static int Read(ref int location)
        {
            int value = location;
            Thread.MemoryBarrier();
            return value;
        }

        public static void Write(ref int location, int value)
        {
            Thread.MemoryBarrier();
            location = value;
        }

        public static T Read<T>(ref T location) where T : class
        {
            T value = location;
            Thread.MemoryBarrier();
            return value;
        }

        public static void Write<T>(ref T location, T value) where T : class
        {
            Thread.MemoryBarrier();
            location = value;
        }
    }

    /// <summary>
    /// ExceptionDispatchInfo (4.5), as the tee uses it: <c>Capture(e).Throw()</c> throws WebCheck's
    /// own exception object again. 4.0 cannot keep the original stack trace on a rethrow, so the
    /// same object is thrown with a plain <c>throw</c>. What COM hands 1С of an exception is its
    /// HResult, Message, Source and HelpLink, not its stack trace — and Source is worked out from
    /// the stack trace on its first read and then kept: it is read here once, before the rethrow,
    /// so it still names WebCheck's assembly, as after 4.5's rethrow.
    /// </summary>
    internal sealed class ExceptionDispatchInfo
    {
        private readonly Exception _exception;

        private ExceptionDispatchInfo(Exception exception)
        {
            _exception = exception;
        }

        public static ExceptionDispatchInfo Capture(Exception source)
        {
            if (source == null)
            {
                throw new ArgumentNullException("source");
            }
            return new ExceptionDispatchInfo(source);
        }

        public void Throw()
        {
            try
            {
                _ = _exception.Source;
            }
            catch
            {
                // Source could not be worked out: the exception is thrown all the same.
            }
            throw _exception;
        }
    }
}
#endif
