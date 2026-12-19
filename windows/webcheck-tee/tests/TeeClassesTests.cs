// The tee's four COM classes as COM and the installer see them: their identities, the guard that
// none of them is ever created as "the real WebCheck", and the scripts' table of entries.

using System;
using System.IO;
using System.Linq;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text.RegularExpressions;
using PrroWebCheckTee;
using Xunit;

public class TeeClassesTests
{
    /// <summary>WebCheck's ProgID, the tee class answering instead, its CLSID and ProgID, the registry value of the real class.</summary>
    private static readonly (string WebCheckProgId, Type Tee, string Clsid, string TeeProgId, string Value)[] Entries =
    {
        ("WebCheck.ClassFiscal", typeof(ClassFiscalTee), "7B0E6C1A-3F5D-4E9B-9C2A-51D4E8A7F013", "PrroWebCheckTee.ClassFiscal", "RealClsid"),
        ("AddIn.vk_WebCheck", typeof(VkWebCheckTee), "C4D9A2E6-8B31-4F70-A5C8-2E6F0B9D7A14", "PrroWebCheckTee.VkWebCheck", "RealAddInClsid"),
        ("WebCheckServer.ClassFiscal", typeof(ClassFiscalServerTee), "BC537C5E-6C47-4F49-9F0D-CDC1F78B3BC1", "PrroWebCheckTee.ClassFiscalServer", "RealServerClsid"),
        ("AddIn.vk_WebCheckServer", typeof(VkWebCheckServerTee), "3B462E66-CAAE-4886-9587-579FA15C31AF", "PrroWebCheckTee.VkWebCheckServer", "RealServerAddInClsid"),
    };

    [Fact]
    public void The_four_classes_keep_their_COM_identity()
    {
        foreach (var entry in Entries)
        {
            Type t = entry.Tee;
            Assert.Equal(new Guid(entry.Clsid), t.GUID);
            Assert.Equal(entry.TeeProgId, ((ProgIdAttribute)Attribute.GetCustomAttribute(t, typeof(ProgIdAttribute), false)).Value);
            Assert.Equal(
                ClassInterfaceType.AutoDispatch,
                ((ClassInterfaceAttribute)Attribute.GetCustomAttribute(t, typeof(ClassInterfaceAttribute), false)).Value);
            Assert.True(((ComVisibleAttribute)Attribute.GetCustomAttribute(t, typeof(ComVisibleAttribute), false)).Value);
            Assert.NotNull(t.GetConstructor(Type.EmptyTypes));
        }
        // The client add-in's tee is what it was; the server add-in's tee is it.
        Assert.Equal(typeof(object), typeof(VkWebCheckTee).BaseType);
        Assert.Equal(typeof(VkWebCheckTee), typeof(VkWebCheckServerTee).BaseType);
        Assert.Equal(
            Entries.Select(e => new Guid(e.Clsid)).ToArray(),
            RealWebCheck.TeeClasses);
        Assert.Equal(
            new[] { "RealClsid", "RealAddInClsid", "RealServerClsid", "RealServerAddInClsid" },
            new[] { RealWebCheck.ClassFiscalValue, RealWebCheck.AddInValue, RealWebCheck.ServerValue, RealWebCheck.ServerAddInValue });
    }

    [Fact]
    public void A_recorded_CLSID_that_is_any_of_the_tees_own_is_refused_whichever_class_asks()
    {
        foreach (var asking in Entries)
        {
            foreach (var recorded in Entries)
            {
                foreach (string spelling in new[] { "{" + recorded.Clsid + "}", recorded.Clsid.ToLowerInvariant() })
                {
                    InvalidOperationException refused = Assert.Throws<InvalidOperationException>(
                        () => RealWebCheck.RealClass(spelling, asking.Value, asking.Tee.GUID));
                    Assert.Contains("one of the tee's own", refused.Message, StringComparison.Ordinal);
                }
            }
            // WebCheck's own class is created; nothing recorded is refused as before.
            const string webCheck = "{0F2E8C47-1D3B-4A5E-9C6F-7B8A9D0E1F23}";
            Assert.Equal(new Guid(webCheck), RealWebCheck.RealClass(webCheck, asking.Value, asking.Tee.GUID));
            Assert.Contains(
                "is not recorded",
                Assert.Throws<InvalidOperationException>(() => RealWebCheck.RealClass(null, asking.Value, asking.Tee.GUID)).Message,
                StringComparison.Ordinal);
        }
    }

    private static string Here([CallerFilePath] string path = "")
    {
        return Path.GetDirectoryName(path);
    }

    [Theory]
    [InlineData("install.ps1")]
    [InlineData("uninstall.ps1")]
    [InlineData("status.ps1")]
    public void Each_script_knows_the_four_entries_as_the_classes_declare_them(string script)
    {
        string text = File.ReadAllText(Path.Combine(Here(), "..", script));
        foreach (var entry in Entries)
        {
            string row = @"@\{\s*ProgId\s*=\s*'" + Regex.Escape(entry.WebCheckProgId) + @"';\s*TeeClsid\s*=\s*'\{"
                         + entry.Clsid + @"\}';\s*Value\s*=\s*'" + entry.Value + @"'\s*\}";
            Assert.Matches(new Regex(row, RegexOptions.IgnoreCase), text);
        }
        Assert.Equal(4, Regex.Matches(text, @"@\{\s*ProgId\s*=").Count);
    }
}
