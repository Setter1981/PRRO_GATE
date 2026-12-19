//! A small reader of the XML a task scheduler answers with — exactly what [`super::parse_task_xml`]
//! needs, and strict about it: elements, their text, comments, processing instructions (the
//! declaration among them, whatever encoding it names: the text is already decoded), CDATA and
//! the five predefined entities and character references. Attributes are read past (their
//! quoting is checked, their values are not used); namespace prefixes are dropped. A document
//! type declaration, an unknown entity, a tag closed by another name, anything after the root —
//! an error, never a guess.

/// One element: its local name (any `prefix:` dropped), its child elements in order, and the
/// text directly inside it (entities decoded, line ends normalised to `\n`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    pub name: String,
    pub children: Vec<Element>,
    pub text: String,
}

/// Deeper than this is not a task definition.
const MAX_DEPTH: usize = 32;

impl Element {
    /// The one child named `name`: `None` when there is none, an error when there are several
    /// (an element found twice where once is expected is never "the first wins").
    pub fn child(&self, name: &str) -> Result<Option<&Element>, String> {
        let mut found = self.children.iter().filter(|c| c.name == name);
        let first = found.next();
        if found.next().is_some() {
            return Err(format!("<{}> has more than one <{name}>", self.name));
        }
        Ok(first)
    }
}

/// Parse a whole document: at most one byte-order mark, then the prolog, exactly one root
/// element, and nothing but comments, processing instructions and white space after it.
pub fn parse(text: &str) -> Result<Element, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut r = Reader { s: text, i: 0 };
    r.misc()?;
    if !r.rest().starts_with('<') {
        return Err("no root element".into());
    }
    let root = r.element(0)?;
    r.misc()?;
    if !r.rest().is_empty() {
        return Err("something follows the root element".into());
    }
    Ok(root)
}

struct Reader<'a> {
    s: &'a str,
    i: usize,
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn is_name_char(c: char) -> bool {
    !is_space(c) && !matches!(c, '<' | '>' | '/' | '=' | '"' | '\'' | '&' | '?' | '!')
}

impl<'a> Reader<'a> {
    fn rest(&self) -> &'a str {
        &self.s[self.i..]
    }

    /// Skip white space; true when there was some.
    fn skip_space(&mut self) -> bool {
        let rest = self.rest();
        let trimmed = rest.trim_start_matches(is_space);
        self.i += rest.len() - trimmed.len();
        rest.len() != trimmed.len()
    }

    /// Skip past the next `end` (the current construct's closing mark).
    fn skip_past(&mut self, what: &str, end: &str) -> Result<(), String> {
        match self.rest().find(end) {
            Some(at) => {
                self.i += at + end.len();
                Ok(())
            }
            None => Err(format!("{what} is not closed")),
        }
    }

    /// White space, comments and processing instructions between elements.
    fn misc(&mut self) -> Result<(), String> {
        loop {
            self.skip_space();
            let rest = self.rest();
            if rest.starts_with("<?") {
                self.skip_past("a processing instruction", "?>")?;
            } else if rest.starts_with("<!--") {
                self.skip_past("a comment", "-->")?;
            } else if rest.starts_with("<!") {
                return Err("a document type declaration or another <! construct".into());
            } else {
                return Ok(());
            }
        }
    }

    fn name(&mut self) -> Result<&'a str, String> {
        let rest = self.rest();
        let end = rest.find(|c| !is_name_char(c)).unwrap_or(rest.len());
        if end == 0 {
            return Err("a name was expected".into());
        }
        self.i += end;
        Ok(&rest[..end])
    }

    fn expect(&mut self, c: char) -> Result<(), String> {
        if self.rest().starts_with(c) {
            self.i += c.len_utf8();
            Ok(())
        } else {
            Err(format!("{c:?} was expected"))
        }
    }

    /// One element, the reader at its `<`.
    fn element(&mut self, depth: usize) -> Result<Element, String> {
        if depth >= MAX_DEPTH {
            return Err(format!("elements nested deeper than {MAX_DEPTH}"));
        }
        self.expect('<')?;
        let qname = self.name()?;
        let name = local(qname).to_string();
        loop {
            let spaced = self.skip_space();
            let rest = self.rest();
            if rest.starts_with("/>") {
                self.i += 2;
                return Ok(Element {
                    name,
                    children: Vec::new(),
                    text: String::new(),
                });
            }
            if rest.starts_with('>') {
                self.i += 1;
                break;
            }
            if !spaced {
                return Err(format!("<{qname}>: malformed start tag"));
            }
            self.attribute()
                .map_err(|e| format!("<{qname}>: an attribute: {e}"))?;
        }
        let mut element = Element {
            name,
            children: Vec::new(),
            text: String::new(),
        };
        loop {
            let rest = self.rest();
            if rest.is_empty() {
                return Err(format!("<{qname}> is not closed"));
            }
            if rest.starts_with("</") {
                self.i += 2;
                let closing = self.name()?;
                self.skip_space();
                self.expect('>')?;
                if closing != qname {
                    return Err(format!("<{qname}> is closed by </{closing}>"));
                }
                return Ok(element);
            } else if rest.starts_with("<!--") {
                self.skip_past("a comment", "-->")?;
            } else if let Some(cdata) = rest.strip_prefix("<![CDATA[") {
                let end = cdata
                    .find("]]>")
                    .ok_or_else(|| "a CDATA section is not closed".to_string())?;
                element.text.push_str(&normalise_line_ends(&cdata[..end]));
                self.i += "<![CDATA[".len() + end + "]]>".len();
            } else if rest.starts_with("<?") {
                self.skip_past("a processing instruction", "?>")?;
            } else if rest.starts_with("<!") {
                return Err(format!("<{qname}>: a <! construct inside an element"));
            } else if rest.starts_with('<') {
                element.children.push(self.element(depth + 1)?);
            } else {
                let end = rest.find('<').unwrap_or(rest.len());
                let text = &rest[..end];
                if text.contains("]]>") {
                    return Err(format!("<{qname}>: \"]]>\" in text"));
                }
                element
                    .text
                    .push_str(&normalise_line_ends(&decode_entities(text)?));
                self.i += end;
            }
        }
    }

    /// `name = "value"` or `name = 'value'`; the value is checked, not kept.
    fn attribute(&mut self) -> Result<(), String> {
        self.name()?;
        self.skip_space();
        self.expect('=')?;
        self.skip_space();
        let quote = match self.rest().chars().next() {
            Some(q @ ('"' | '\'')) => q,
            _ => return Err("its value is not quoted".into()),
        };
        self.i += 1;
        let rest = self.rest();
        let end = rest
            .find(quote)
            .ok_or_else(|| "its value is not closed".to_string())?;
        let value = &rest[..end];
        if value.contains('<') {
            return Err("its value holds a '<'".into());
        }
        decode_entities(value)?;
        self.i += end + 1;
        Ok(())
    }
}

/// The name without its namespace prefix.
fn local(qname: &str) -> &str {
    qname.rsplit(':').next().unwrap_or(qname)
}

/// XML's end-of-line handling: `\r\n` and a lone `\r` become `\n`.
fn normalise_line_ends(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// The five predefined entities and character references; anything else after `&` is an error.
pub fn decode_entities(text: &str) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let end = after
            .find(';')
            .ok_or_else(|| "an '&' without its ';'".to_string())?;
        let entity = &after[..end];
        let c = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    None
                };
                code.and_then(char::from_u32)
                    .ok_or_else(|| format!("an unknown entity &{entity};"))?
            }
        };
        out.push(c);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_reads_into_elements_and_their_text() {
        let doc = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<!-- a comment -->\r\n\
                   <t:Task version='1.2' xmlns:t=\"urn:x\">\r\n  <A x=\"a&amp;b > c\">one &lt;&#65;&#x42;&gt;</A>\r\n\
                   <B/><C><![CDATA[<raw> & ]]></C><?pi inside?></t:Task>\r\n<!-- after -->\r\n";
        let root = parse(doc).unwrap();
        assert_eq!(root.name, "Task");
        assert_eq!(root.children.len(), 3);
        assert_eq!(root.child("A").unwrap().unwrap().text, "one <AB>");
        assert_eq!(root.child("B").unwrap().unwrap().text, "");
        assert_eq!(root.child("C").unwrap().unwrap().text, "<raw> & ");
        assert_eq!(root.child("D").unwrap(), None);
        // The text directly inside an element, line ends normalised.
        assert_eq!(root.text, "\n  \n");
    }

    #[test]
    fn an_element_found_twice_is_an_error_not_the_first() {
        let root = parse("<R><X>1</X><X>2</X></R>").unwrap();
        assert_eq!(
            root.child("X").unwrap_err(),
            "<R> has more than one <X>".to_string()
        );
    }

    #[test]
    fn malformed_documents_are_errors() {
        for (doc, why) in [
            ("", "no root element"),
            ("text", "no root element"),
            ("<R>", "<R> is not closed"),
            ("<R></S>", "<R> is closed by </S>"),
            ("<R/><S/>", "something follows the root element"),
            ("<R/>text", "something follows the root element"),
            ("<!DOCTYPE R><R/>", "a document type declaration"),
            ("<R>&nbsp;</R>", "an unknown entity &nbsp;"),
            ("<R>a & b</R>", "an '&' without its ';'"),
            ("<R>&#xD800;</R>", "an unknown entity &#xD800;"),
            ("<R a=b/>", "<R>: an attribute: its value is not quoted"),
            ("<R a=\"b/>", "<R>: an attribute: its value is not closed"),
            ("<R a=\"<\"/>", "<R>: an attribute: its value holds a '<'"),
            ("<R a=\"1\"b=\"2\"/>", "<R>: malformed start tag"),
            ("<R><!-- open </R>", "a comment is not closed"),
            ("<R><![CDATA[ open</R>", "a CDATA section is not closed"),
            (
                "<R><!ENTITY x></R>",
                "<R>: a <! construct inside an element",
            ),
            ("<R>]]></R>", "<R>: \"]]>\" in text"),
            ("<?xml open", "a processing instruction is not closed"),
            ("< R/>", "a name was expected"),
        ] {
            let got = parse(doc).unwrap_err();
            assert!(got.starts_with(why), "{doc:?}: {got}");
        }
        // 32 levels are read, the 33rd is refused.
        let deep = "<a>".repeat(33) + &"</a>".repeat(33);
        assert!(parse(&deep).unwrap_err().contains("nested deeper than 32"));
        let ok = "<a>".repeat(32) + &"</a>".repeat(32);
        assert!(parse(&ok).is_ok());
    }

    #[test]
    fn entities_decode_and_unknown_ones_are_refused() {
        assert_eq!(
            decode_entities("&amp;&lt;&gt;&quot;&apos;&#48;&#x31;").unwrap(),
            "&<>\"'01"
        );
        assert_eq!(decode_entities("plain").unwrap(), "plain");
        assert!(decode_entities("&#xZZ;").is_err());
        assert!(decode_entities("&#;").is_err());
        assert!(decode_entities("&AMP;").is_err());
    }
}
