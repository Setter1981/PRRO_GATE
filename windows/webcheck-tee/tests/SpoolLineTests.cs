// What the tee writes — and what it must never write.

using System;
using System.Text;
using System.Text.Json;
using PrroWebCheckTee;
using Xunit;

public class RedactionTests
{
    private const string Secret = "S3cr3t-P@ss";

    [Theory]
    [InlineData("keypass")]
    [InlineData("keyPass")]
    [InlineData("Keypass")]
    [InlineData("KeyPass")]
    [InlineData("KEYPASS")]
    public void The_key_password_attribute_is_removed_in_every_spelling_1C_uses(string name)
    {
        string xml = "<InputParameters><Parameters fn='4000000001' keypath='C:\\keys\\k.jks' "
                     + name + "='" + Secret + "' /></InputParameters>";

        string redacted = SpoolLine.Redact(xml);

        Assert.DoesNotContain(Secret, redacted);
        Assert.Contains(name + "='***'", redacted);
        // Everything else is kept exactly: the mirror needs the FN and the key path is not a secret.
        Assert.Contains("fn='4000000001'", redacted);
        Assert.Contains("keypath='C:\\keys\\k.jks'", redacted);
    }

    [Fact]
    public void Double_quotes_spaces_around_the_equals_sign_and_repeats_are_handled()
    {
        string xml = "<P KeyPass = \"" + Secret + "\" a=\"1\" keypass='" + Secret + "' password=\"" + Secret + "\"/>";

        string redacted = SpoolLine.Redact(xml);

        Assert.DoesNotContain(Secret, redacted);
        Assert.Equal("<P KeyPass = \"***\" a=\"1\" keypass='***' password=\"***\"/>", redacted);
    }

    [Fact]
    public void A_password_containing_the_other_quote_character_is_removed_whole()
    {
        string xml = "<P keypass=\"it's-" + Secret + "\" fn='1'/>";

        string redacted = SpoolLine.Redact(xml);

        Assert.Equal("<P keypass=\"***\" fn='1'/>", redacted);
    }

    // A name that STARTS with "pass" — the first version of the rule required a character in
    // front of it and let `password="..."` through.
    [Theory]
    [InlineData("password")]
    [InlineData("pass")]
    [InlineData("Passwd")]
    [InlineData("PASS")]
    [InlineData("jks_password")]
    [InlineData("pass.word")]
    public void A_name_that_starts_with_pass_is_caught_too(string name)
    {
        string asAttribute = SpoolLine.Redact("<P fn='1' " + name + "=\"" + Secret + "\"/>");
        Assert.DoesNotContain(Secret, asAttribute, StringComparison.Ordinal);
        Assert.Equal("<P fn='1' " + name + "=\"***\"/>", asAttribute);

        string asElement = SpoolLine.Redact("<S><" + name + ">" + Secret + "</" + name + "></S>");
        Assert.DoesNotContain(Secret, asElement, StringComparison.Ordinal);
        Assert.Equal("<S><" + name + ">***</" + name + "></S>", asElement);
    }

    // The rule is about the attribute NAME: a value that merely mentions the word is data.
    [Fact]
    public void A_value_that_mentions_the_word_is_not_a_password()
    {
        string xml = "<good name=\"Compass\" note='bypass valve' passenger_count=\"2\"/>";
        // `passenger_count` DOES contain "pass" in its name, so its value goes — over-redaction
        // is the safe direction; the other two are untouched.
        Assert.Equal("<good name=\"Compass\" note='bypass valve' passenger_count=\"***\"/>", SpoolLine.Redact(xml));
    }

    [Fact]
    public void An_empty_password_and_a_multi_line_one_are_both_replaced()
    {
        Assert.Equal("<P keypass='***'/>", SpoolLine.Redact("<P keypass=''/>"));
        Assert.Equal("<P keypass='***'/>", SpoolLine.Redact("<P keypass='line1\nline2'/>"));
    }

    [Fact]
    public void The_element_form_is_removed_too()
    {
        string xml = "<Settings><KeyPath>C:\\k.jks</KeyPath><KeyPass>" + Secret + "</KeyPass></Settings>";

        string redacted = SpoolLine.Redact(xml);

        Assert.DoesNotContain(Secret, redacted);
        Assert.Equal("<Settings><KeyPath>C:\\k.jks</KeyPath><KeyPass>***</KeyPass></Settings>", redacted);
    }

    [Fact]
    public void Text_without_a_password_is_returned_unchanged()
    {
        string receipt = "<check fn=\"4000000001\" operationtype=\"0\"><good name=\"Compass &amp; map\" "
                         + "price=\"12.50\" quantity=\"1\"/><payment id=\"1\" sum=\"12.50\"/></check>";

        Assert.Equal(receipt, SpoolLine.Redact(receipt));
        Assert.Null(SpoolLine.Redact(null));
        Assert.Equal("", SpoolLine.Redact(""));
    }

    [Fact]
    public void WriteSettingsINI_drops_the_value_of_a_setting_whose_name_mentions_a_password()
    {
        string[] secret = SpoolLine.RedactArguments("WriteSettingsINI", new[] { "4000000001", "KeyPassword", Secret });
        Assert.Equal(new[] { "4000000001", "KeyPassword", "***" }, secret);

        string[] plain = SpoolLine.RedactArguments("WriteSettingsINI", new[] { "4000000001", "OfflineMax", "500" });
        Assert.Equal(new[] { "4000000001", "OfflineMax", "500" }, plain);

        // Only that verb is positional: the same three strings to another verb are left alone.
        string[] other = SpoolLine.RedactArguments("CreateRow", new[] { "4000000001", "KeyPassword", "x" });
        Assert.Equal(new[] { "4000000001", "KeyPassword", "x" }, other);

        Assert.Empty(SpoolLine.RedactArguments("StatusBarXML", null));
    }

    [Fact]
    public void The_server_entries_verbs_are_redacted_as_the_client_ones()
    {
        // The positional rule goes by the method's name, on either class.
        Assert.Equal(
            new[] { "4000000001", "KeyPassword", "***" },
            SpoolLine.RedactArguments("Server.WriteSettingsINI", new[] { "4000000001", "KeyPassword", Secret }));

        // The server add-in's settings: a short parameter naming a password hides the next one —
        // in the parameters going in and in the ones coming out.
        Assert.Equal(
            new[] { "0", null, "keypass", "***" },
            SpoolLine.RedactArguments("AddIn.Server.Call", new[] { "0", null, "keypass", Secret }));
        Assert.Equal(
            new[] { "Пароль", "***" },
            SpoolLine.RedactArguments("AddIn.Server.Call", new[] { "Пароль", Secret }));

        // And the pattern rule, whatever the verb.
        string line = SpoolLine.Build(
            new DateTimeOffset(2026, 12, 7, 10, 30, 15, TimeSpan.Zero), 1, 1, "Server.GetCheckEX",
            new[] { "<P keypass='" + Secret + "'/>", "<in/>" },
            new[] { "<P keypass='" + Secret + "'/>", "<KeyPass>" + Secret + "</KeyPass>" },
            "<r Pass='" + Secret + "'/>", null, 1);
        Assert.DoesNotContain(Secret, line, StringComparison.Ordinal);
    }
}

public class LineFormatTests
{
    private static readonly DateTimeOffset At = new DateTimeOffset(2026, 12, 7, 10, 30, 15, 123, TimeSpan.FromHours(2));

    private static JsonElement Parse(string line)
    {
        using (JsonDocument doc = JsonDocument.Parse(line))
        {
            return doc.RootElement.Clone();
        }
    }

    [Fact]
    public void A_call_becomes_one_line_of_valid_json_with_every_field()
    {
        string xml = "<check fn=\"4000000001\" operationtype=\"0\">\r\n\t<good name=\"Хліб «Дарницький»\" price=\"12.50\"/>\r\n</check>";

        string line = SpoolLine.Build(At, 4242, 7, "FiscalReceipt", new[] { xml }, "true", null, 412);

        Assert.DoesNotContain("\n", line);
        Assert.DoesNotContain("\r", line);
        JsonElement j = Parse(line);
        Assert.Equal(1, j.GetProperty("v").GetInt32());
        Assert.Equal("2026-12-07T10:30:15.1230000+02:00", j.GetProperty("ts").GetString());
        Assert.Equal(4242, j.GetProperty("pid").GetInt32());
        Assert.Equal(7, j.GetProperty("n").GetInt64());
        Assert.Equal("FiscalReceipt", j.GetProperty("verb").GetString());
        Assert.Equal(1, j.GetProperty("args").GetArrayLength());
        // The argument survives the round trip byte for byte — the mirror re-parses it as XML.
        Assert.Equal(xml, j.GetProperty("args")[0].GetString());
        Assert.Equal("true", j.GetProperty("ret").GetString());
        Assert.Equal(JsonValueKind.Null, j.GetProperty("error").ValueKind);
        Assert.Equal(412, j.GetProperty("elapsed_ms").GetInt64());
    }

    [Fact]
    public void The_Windows_session_is_one_more_field_at_the_end_of_the_same_line()
    {
        string without = SpoolLine.Build(At, 4242, 7, "OpenShift", new[] { "<x/>" }, null, "true", null, 412);
        string with = SpoolLine.Build(At, 4242, 7, "OpenShift", new[] { "<x/>" }, null, "true", null, 412, 3);

        Assert.DoesNotContain("ts_session", without);
        Assert.Equal(without.Substring(0, without.Length - 1) + ",\"ts_session\":3}", with);
        Assert.Equal(1, Parse(with).GetProperty("v").GetInt32());
    }

    [Fact]
    public void A_call_that_threw_has_no_return_value_and_carries_the_error()
    {
        string line = SpoolLine.Build(At, 1, 1, "OpenShift", new[] { "<x/>" }, null, "System.Exception: boom \"quoted\"", 3);

        JsonElement j = Parse(line);
        Assert.Equal(JsonValueKind.Null, j.GetProperty("ret").ValueKind);
        Assert.Equal("System.Exception: boom \"quoted\"", j.GetProperty("error").GetString());
    }

    [Fact]
    public void A_verb_without_arguments_has_an_empty_array()
    {
        JsonElement j = Parse(SpoolLine.Build(At, 1, 2, "StatusBarXML", new string[0], "<OutputParameters/>", null, 0));
        Assert.Equal(0, j.GetProperty("args").GetArrayLength());
        Assert.Equal("<OutputParameters/>", j.GetProperty("ret").GetString());
    }

    [Fact]
    public void The_key_password_never_reaches_the_line_whichever_field_it_arrives_in()
    {
        const string secret = "S3cr3t-P@ss";

        string asArgument = SpoolLine.Build(At, 1, 1, "SetSignSettings",
            new[] { "<P keypath='C:\\k.jks' KEYPASS='" + secret + "'/>" }, "true", null, 1);
        Assert.DoesNotContain(secret, asArgument);
        Assert.Contains("***", asArgument);

        string asReturnValue = SpoolLine.Build(At, 1, 2, "GetSettingsINI",
            new[] { "4000000001", "all" }, "keypath=C:\\k.jks keypass='" + secret + "'", null, 1);
        Assert.DoesNotContain(secret, asReturnValue);

        string positional = SpoolLine.Build(At, 1, 3, "WriteSettingsINI",
            new[] { "4000000001", "keypass", secret }, "true", null, 1);
        Assert.DoesNotContain(secret, positional);
    }

    [Fact]
    public void Control_characters_and_line_separators_are_escaped()
    {
        string nasty = "a\u0001b\u2028c\u2029d\be\ff\\g/h\"i";

        var sb = new StringBuilder();
        SpoolLine.AppendString(sb, nasty);
        string literal = sb.ToString();

        Assert.DoesNotContain("\u2028", literal, StringComparison.Ordinal);
        Assert.DoesNotContain("\u2029", literal, StringComparison.Ordinal);
        Assert.DoesNotContain("\u0001", literal, StringComparison.Ordinal);
        Assert.Equal(nasty, JsonSerializer.Deserialize<string>(literal));

        sb.Clear();
        SpoolLine.AppendString(sb, null);
        Assert.Equal("null", sb.ToString());
    }
}
