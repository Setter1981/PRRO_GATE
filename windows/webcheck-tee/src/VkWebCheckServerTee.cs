// The fourth way 1С reaches WebCheck: the SERVER variant's equipment-driver add-in
// `AddIn.vk_WebCheckServer`. It implements the same two classic 1С add-in interfaces as
// `vk_WebCheck` (the same IIDs), so the tee for it is VkWebCheckTee itself — the same
// forwarding, the same by-ref handling, no fallback, never breaking a call — with its own
// CLSID and ProgID, the real add-in found under its own registry value, and its own verbs:
//
//     AddIn.Server.Call      a method call   (args / out as AddIn.Call's)
//     AddIn.Server.SetProp   a property write (as AddIn.SetProp)
//
// Its own verbs, because its method NUMBERS are not known to be vk_WebCheck's: the mirror
// translates `AddIn.Call` method 14 as ProcessCheck, and must not do so for this add-in until
// its numbers are known.

using System.Runtime.InteropServices;

namespace PrroWebCheckTee
{
    [ComVisible(true)]
    [Guid("3B462E66-CAAE-4886-9587-579FA15C31AF")]
    [ProgId("PrroWebCheckTee.VkWebCheckServer")]
    [ClassInterface(ClassInterfaceType.AutoDispatch)]
    public class VkWebCheckServerTee : VkWebCheckTee
    {
        /// <summary>The verb a method call of the server add-in is recorded under.</summary>
        public new const string CallVerb = SpoolLine.ServerAddInPrefix + "Call";

        /// <summary>The verb a property write of the server add-in is recorded under.</summary>
        public new const string SetPropVerb = SpoolLine.ServerAddInPrefix + "SetProp";

        public VkWebCheckServerTee()
            : this(RealWebCheck.Create(RealWebCheck.ServerAddInValue, typeof(VkWebCheckServerTee).GUID))
        {
        }

        /// <summary>For tests: wrap an object that is already there. Not visible to COM.</summary>
        internal VkWebCheckServerTee(object real)
            : base(real, CallVerb, SetPropVerb)
        {
        }
    }
}
