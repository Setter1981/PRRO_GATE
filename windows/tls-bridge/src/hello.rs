//! The client's first flight: is it a TLS ClientHello, which versions does it offer, which name
//! (SNI) and which application protocols (ALPN). Parsed from bytes the bridge PEEKED at — they
//! stay on the socket for whoever reads the stream next (the upstream in `pass`, the bridge's
//! own TLS server in `bridge`).
//!
//! Only what the decision needs is read; everything else in the ClientHello is skipped. A
//! ClientHello may arrive in several TCP segments, and (rarely) span several TLS records: the
//! parser says [`Parsed::NeedMore`] until it has the whole message.

/// TLS 1.3 in `supported_versions` (RFC 8446 §4.2.1).
pub const TLS13: u16 = 0x0304;
/// The most bytes (record headers included) the bridge looks at for one ClientHello. A real
/// one is well under 2 KiB.
pub const MAX_HELLO_BYTES: usize = 32 * 1024;

const RECORD_HANDSHAKE: u8 = 22;
const HANDSHAKE_CLIENT_HELLO: u8 = 1;
/// A record body may not be longer (RFC 8446 §5.1).
const MAX_RECORD_BODY: usize = 16_384;
const EXT_SERVER_NAME: u16 = 0;
const EXT_ALPN: u16 = 16;
const EXT_SUPPORTED_VERSIONS: u16 = 43;
const SNI_HOST_NAME: u8 = 0;

/// What the bridge needs from a ClientHello.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// `legacy_version` (`client_version` in TLS 1.2): the highest version a client WITHOUT
    /// `supported_versions` offers.
    pub legacy_version: u16,
    /// The `supported_versions` extension as offered; `None` when absent (a TLS ≤ 1.2 client).
    pub supported_versions: Option<Vec<u16>>,
    /// The SNI host name; `None` when absent.
    pub server_name: Option<String>,
    /// ALPN protocols in the client's order; empty when absent.
    pub alpn: Vec<Vec<u8>>,
}

impl Hello {
    /// Does it offer TLS 1.3 — `0x0304` in `supported_versions`?
    pub fn offers_tls13(&self) -> bool {
        self.supported_versions
            .as_ref()
            .is_some_and(|versions| versions.contains(&TLS13))
    }

    /// The highest real TLS version offered (GREASE and draft values left out), for the log.
    pub fn max_offered(&self) -> u16 {
        self.supported_versions
            .as_ref()
            .and_then(|versions| {
                versions
                    .iter()
                    .copied()
                    .filter(|v| v >> 8 == 3 && !is_grease(*v))
                    .max()
            })
            .unwrap_or(self.legacy_version)
    }
}

/// `TLS1.2`, `TLS1.3`, … for the log.
pub fn version_name(version: u16) -> String {
    match version {
        0x0300 => "SSL3".to_owned(),
        0x0301 => "TLS1.0".to_owned(),
        0x0302 => "TLS1.1".to_owned(),
        0x0303 => "TLS1.2".to_owned(),
        TLS13 => "TLS1.3".to_owned(),
        other => format!("0x{other:04x}"),
    }
}

/// RFC 8701 GREASE values: 0x0a0a, 0x1a1a, … 0xfafa.
fn is_grease(value: u16) -> bool {
    value & 0x0f0f == 0x0a0a && value >> 8 == value & 0xff
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// So far a well-formed start of a ClientHello; more bytes are needed.
    NeedMore,
    Hello(Hello),
    /// Not a TLS ClientHello (or a broken one): the connection is refused.
    NotHello(String),
}

/// Parse the bytes seen so far at the start of a connection.
pub fn parse(wire: &[u8]) -> Parsed {
    let mut handshake: Vec<u8> = Vec::new();
    let mut at = 0;
    loop {
        let header = &wire[at..wire.len().min(at + 5)];
        if let Some(&kind) = header.first() {
            if kind != RECORD_HANDSHAKE {
                return Parsed::NotHello(format!("record type {kind} is not a TLS handshake"));
            }
        }
        if let Some(&major) = header.get(1) {
            if major != 3 {
                return Parsed::NotHello("record version is not TLS".to_owned());
            }
        }
        if header.len() < 5 {
            return Parsed::NeedMore;
        }
        let length = usize::from(u16::from_be_bytes([header[3], header[4]]));
        if length == 0 || length > MAX_RECORD_BODY {
            return Parsed::NotHello(format!("bad TLS record length {length}"));
        }
        let end = at + 5 + length;
        if end > MAX_HELLO_BYTES {
            return Parsed::NotHello(format!(
                "ClientHello larger than {} KiB",
                MAX_HELLO_BYTES / 1024
            ));
        }
        if wire.len() < end {
            return Parsed::NeedMore;
        }
        handshake.extend_from_slice(&wire[at + 5..end]);
        at = end;
        if handshake[0] != HANDSHAKE_CLIENT_HELLO {
            return Parsed::NotHello(format!(
                "the first handshake message (type {}) is not a ClientHello",
                handshake[0]
            ));
        }
        if handshake.len() >= 4 {
            let body = (usize::from(handshake[1]) << 16)
                | (usize::from(handshake[2]) << 8)
                | usize::from(handshake[3]);
            if 4 + body > MAX_HELLO_BYTES {
                return Parsed::NotHello(format!(
                    "ClientHello larger than {} KiB",
                    MAX_HELLO_BYTES / 1024
                ));
            }
            if handshake.len() >= 4 + body {
                return match parse_body(&handshake[4..4 + body]) {
                    Ok(hello) => Parsed::Hello(hello),
                    Err(why) => Parsed::NotHello(why),
                };
            }
        }
    }
}

/// A cursor over a ClientHello's bytes; running out is "truncated".
struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.rest.len() < n {
            return Err("truncated ClientHello".to_owned());
        }
        let (taken, rest) = self.rest.split_at(n);
        self.rest = rest;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    /// A vector with a one-byte length.
    fn vec8(&mut self) -> Result<&'a [u8], String> {
        let n = self.u8()?;
        self.take(usize::from(n))
    }

    /// A vector with a two-byte length.
    fn vec16(&mut self) -> Result<&'a [u8], String> {
        let n = self.u16()?;
        self.take(usize::from(n))
    }

    fn end(&self, what: &str) -> Result<(), String> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(format!("bytes after the {what}"))
        }
    }
}

/// The ClientHello body (RFC 8446 §4.1.2; the TLS 1.2 form is the same shape).
fn parse_body(body: &[u8]) -> Result<Hello, String> {
    let mut r = Reader::new(body);
    let legacy_version = r.u16()?;
    r.take(32)?; // random
    if r.vec8()?.len() > 32 {
        return Err("session id longer than 32 bytes".to_owned());
    }
    let suites = r.vec16()?;
    if suites.is_empty() || suites.len() % 2 != 0 {
        return Err("bad cipher suite list".to_owned());
    }
    if r.vec8()?.is_empty() {
        return Err("no compression method".to_owned());
    }
    let mut hello = Hello {
        legacy_version,
        supported_versions: None,
        server_name: None,
        alpn: Vec::new(),
    };
    if r.is_empty() {
        return Ok(hello); // no extensions at all: an old client
    }
    let mut extensions = Reader::new(r.vec16()?);
    r.end("extensions")?;
    let mut seen: Vec<u16> = Vec::new();
    while !extensions.is_empty() {
        let kind = extensions.u16()?;
        let mut data = Reader::new(extensions.vec16()?);
        if seen.contains(&kind) {
            return Err(format!("extension {kind} offered twice"));
        }
        seen.push(kind);
        match kind {
            EXT_SERVER_NAME => hello.server_name = server_name(&mut data)?,
            EXT_ALPN => hello.alpn = alpn(&mut data)?,
            EXT_SUPPORTED_VERSIONS => hello.supported_versions = Some(versions(&mut data)?),
            _ => {}
        }
    }
    Ok(hello)
}

/// RFC 6066 §3: a list of (type, name); one `host_name` at most.
fn server_name(data: &mut Reader<'_>) -> Result<Option<String>, String> {
    let mut list = Reader::new(data.vec16()?);
    data.end("server name list")?;
    if list.is_empty() {
        return Err("empty server name list".to_owned());
    }
    let mut host = None;
    while !list.is_empty() {
        let kind = list.u8()?;
        let name = list.vec16()?;
        if kind != SNI_HOST_NAME {
            continue;
        }
        if host.is_some() {
            return Err("more than one host name in SNI".to_owned());
        }
        if name.is_empty() || name.len() > 255 || !name.iter().all(u8::is_ascii_graphic) {
            return Err("SNI host name is not a plain ASCII name".to_owned());
        }
        host = Some(String::from_utf8_lossy(name).into_owned());
    }
    Ok(host)
}

/// RFC 7301 §3.1: a non-empty list of non-empty protocol names.
fn alpn(data: &mut Reader<'_>) -> Result<Vec<Vec<u8>>, String> {
    let mut list = Reader::new(data.vec16()?);
    data.end("ALPN list")?;
    if list.is_empty() {
        return Err("empty ALPN list".to_owned());
    }
    let mut protocols = Vec::new();
    while !list.is_empty() {
        let protocol = list.vec8()?;
        if protocol.is_empty() {
            return Err("empty ALPN protocol name".to_owned());
        }
        protocols.push(protocol.to_vec());
    }
    Ok(protocols)
}

/// RFC 8446 §4.2.1, the ClientHello form: a one-byte length, then two-byte versions.
fn versions(data: &mut Reader<'_>) -> Result<Vec<u16>, String> {
    let list = data.vec8()?;
    data.end("supported versions")?;
    if list.is_empty() || list.len() % 2 != 0 {
        return Err("bad supported_versions list".to_owned());
    }
    Ok(list
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect())
}

/// An ALPN protocol for the log: its name when it is plain ASCII, else hex.
pub fn protocol_text(protocol: &[u8]) -> String {
    if !protocol.is_empty() && protocol.iter().all(u8::is_ascii_graphic) {
        String::from_utf8_lossy(protocol).into_owned()
    } else {
        let hex: String = protocol.iter().map(|b| format!("{b:02x}")).collect();
        format!("0x{hex}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore, SupportedProtocolVersion};

    /// The first flight a real rustls client writes.
    fn rustls_hello(
        versions: &[&'static SupportedProtocolVersion],
        alpn: &[&[u8]],
        sni: Option<&str>,
    ) -> Vec<u8> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        config.enable_sni = sni.is_some();
        let name = ServerName::try_from(sni.unwrap_or("cabinet.tax.gov.ua").to_owned()).unwrap();
        let mut connection = ClientConnection::new(Arc::new(config), name).unwrap();
        let mut wire = Vec::new();
        connection.write_tls(&mut wire).unwrap();
        wire
    }

    fn hello_of(wire: &[u8]) -> Hello {
        match parse(wire) {
            Parsed::Hello(hello) => hello,
            other => panic!("not a hello: {other:?}"),
        }
    }

    /// A ClientHello put together by hand, for the shapes rustls never writes.
    fn handmade(legacy_version: u16, extensions: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&legacy_version.to_be_bytes());
        body.extend_from_slice(&[7; 32]); // random
        body.push(0); // no session id
        body.extend_from_slice(&[0, 2, 0xc0, 0x2b]); // one cipher suite
        body.extend_from_slice(&[1, 0]); // null compression
        if !extensions.is_empty() {
            let mut all = Vec::new();
            for (kind, data) in extensions {
                all.extend_from_slice(&kind.to_be_bytes());
                all.extend_from_slice(&u16::try_from(data.len()).unwrap().to_be_bytes());
                all.extend_from_slice(data);
            }
            body.extend_from_slice(&u16::try_from(all.len()).unwrap().to_be_bytes());
            body.extend_from_slice(&all);
        }
        frame(&handshake_message(&body), usize::MAX)
    }

    fn handshake_message(body: &[u8]) -> Vec<u8> {
        let mut message = vec![HANDSHAKE_CLIENT_HELLO];
        message.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes()[1..]);
        message.extend_from_slice(body);
        message
    }

    /// Handshake bytes in TLS records of at most `size` bytes each.
    fn frame(handshake: &[u8], size: usize) -> Vec<u8> {
        let mut wire = Vec::new();
        for piece in handshake.chunks(size.min(MAX_RECORD_BODY)) {
            wire.extend_from_slice(&[RECORD_HANDSHAKE, 3, 1]);
            wire.extend_from_slice(&u16::try_from(piece.len()).unwrap().to_be_bytes());
            wire.extend_from_slice(piece);
        }
        wire
    }

    fn versions_ext(versions: &[u16]) -> (u16, Vec<u8>) {
        let mut data = vec![u8::try_from(versions.len() * 2).unwrap()];
        for v in versions {
            data.extend_from_slice(&v.to_be_bytes());
        }
        (EXT_SUPPORTED_VERSIONS, data)
    }

    #[test]
    fn a_tls13_client_hello_from_rustls() {
        let wire = rustls_hello(
            &[&rustls::version::TLS13, &rustls::version::TLS12],
            &[b"h2"],
            Some("cabinet.tax.gov.ua"),
        );
        let hello = hello_of(&wire);
        assert!(hello.offers_tls13(), "{hello:?}");
        assert_eq!(hello.max_offered(), TLS13);
        assert_eq!(hello.server_name.as_deref(), Some("cabinet.tax.gov.ua"));
        assert_eq!(hello.alpn, vec![b"h2".to_vec()]);
    }

    #[test]
    fn a_tls12_only_client_hello_from_rustls() {
        let wire = rustls_hello(
            &[&rustls::version::TLS12],
            &[b"grpc-exp", b"h2"],
            Some("cabinet.tax.gov.ua"),
        );
        let hello = hello_of(&wire);
        assert!(!hello.offers_tls13(), "{hello:?}");
        // rustls lists 1.2 alone; an older library sends no list at all (`handmade` below).
        assert_eq!(hello.supported_versions, Some(vec![0x0303]));
        assert_eq!(hello.max_offered(), 0x0303);
        assert_eq!(version_name(hello.max_offered()), "TLS1.2");
        assert_eq!(hello.alpn, vec![b"grpc-exp".to_vec(), b"h2".to_vec()]);
    }

    /// What a library whose maximum is TLS 1.2 sends: SNI and ALPN, no `supported_versions`.
    #[test]
    fn a_tls12_hello_without_supported_versions() {
        let name = b"cabinet.tax.gov.ua";
        let mut sni = u16::try_from(name.len() + 3)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        sni.push(SNI_HOST_NAME);
        sni.extend_from_slice(&u16::try_from(name.len()).unwrap().to_be_bytes());
        sni.extend_from_slice(name);
        let mut alpn = vec![0, 12, 8];
        alpn.extend_from_slice(b"grpc-exp");
        alpn.push(2);
        alpn.extend_from_slice(b"h2");
        let wire = handmade(0x0303, &[(EXT_SERVER_NAME, sni), (EXT_ALPN, alpn)]);
        let hello = hello_of(&wire);
        assert_eq!(hello.supported_versions, None);
        assert!(!hello.offers_tls13());
        assert_eq!(version_name(hello.max_offered()), "TLS1.2");
        assert_eq!(hello.server_name.as_deref(), Some("cabinet.tax.gov.ua"));
        assert_eq!(hello.alpn, vec![b"grpc-exp".to_vec(), b"h2".to_vec()]);
    }

    #[test]
    fn no_sni_and_no_alpn() {
        let wire = rustls_hello(&[&rustls::version::TLS13], &[], None);
        let hello = hello_of(&wire);
        assert_eq!(hello.server_name, None);
        assert!(hello.alpn.is_empty());
        assert!(hello.offers_tls13());
    }

    /// Every cut of a real ClientHello is "need more", never "not a hello"; the whole is the
    /// hello. This is what a ClientHello arriving in several TCP segments looks like.
    #[test]
    fn every_prefix_needs_more_and_the_whole_is_the_hello() {
        for versions in [
            &[&rustls::version::TLS13][..],
            &[&rustls::version::TLS12][..],
        ] {
            let wire = rustls_hello(versions, &[b"h2"], Some("cabinet.tax.gov.ua"));
            for cut in 0..wire.len() {
                assert_eq!(parse(&wire[..cut]), Parsed::NeedMore, "cut at {cut}");
            }
            let whole = hello_of(&wire);
            // Bytes after the ClientHello (more of the client's flight) change nothing.
            let mut more = wire.clone();
            more.extend_from_slice(&[23, 3, 3, 0, 1, 0]);
            assert_eq!(hello_of(&more), whole);
        }
    }

    /// The same ClientHello in several TLS records (allowed, rare) parses to the same hello.
    #[test]
    fn a_client_hello_spread_over_records() {
        let wire = rustls_hello(
            &[&rustls::version::TLS13],
            &[b"h2"],
            Some("cabinet.tax.gov.ua"),
        );
        let whole = hello_of(&wire);
        let message = &wire[5..];
        for size in [1, 7, 50, 100] {
            let reframed = frame(message, size);
            assert_eq!(hello_of(&reframed), whole, "records of {size}");
            for cut in 0..reframed.len() {
                assert_eq!(
                    parse(&reframed[..cut]),
                    Parsed::NeedMore,
                    "{size}: cut {cut}"
                );
            }
        }
    }

    #[test]
    fn grease_and_drafts_do_not_count() {
        let tls13_with_grease = handmade(0x0303, &[versions_ext(&[0x3a3a, TLS13, 0x0303])]);
        let hello = hello_of(&tls13_with_grease);
        assert!(hello.offers_tls13());
        assert_eq!(hello.max_offered(), TLS13);

        let draft_only = handmade(0x0303, &[versions_ext(&[0x7f1c, 0x0303])]);
        let hello = hello_of(&draft_only);
        assert!(!hello.offers_tls13());
        assert_eq!(hello.max_offered(), 0x0303);

        let tls12_listed = handmade(0x0303, &[versions_ext(&[0x0303, 0x0302])]);
        assert!(!hello_of(&tls12_listed).offers_tls13());

        let no_extensions = handmade(0x0301, &[]);
        let hello = hello_of(&no_extensions);
        assert!(!hello.offers_tls13());
        assert_eq!(version_name(hello.max_offered()), "TLS1.0");
    }

    #[test]
    fn garbage_is_not_a_hello_at_the_first_byte() {
        for garbage in [
            &b"G"[..],
            b"GET / HTTP/1.1\r\nHost: cabinet.tax.gov.ua\r\n\r\n",
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
            &[0x80, 0x2e, 0x01, 0x00, 0x02][..], // an SSLv2-style hello
            &[21, 3, 3, 0, 2, 2, 40][..],        // an alert record
        ] {
            assert!(
                matches!(parse(garbage), Parsed::NotHello(_)),
                "{garbage:?}: {:?}",
                parse(garbage)
            );
        }
        assert!(matches!(parse(&[22, 2]), Parsed::NotHello(_)));
        assert_eq!(parse(&[22]), Parsed::NeedMore);
        assert_eq!(parse(&[22, 3, 1]), Parsed::NeedMore);
    }

    #[test]
    fn broken_hellos_are_refused() {
        let server_hello = frame(&[2, 0, 0, 1, 0], usize::MAX);
        assert!(
            matches!(parse(&server_hello), Parsed::NotHello(why) if why.contains("not a ClientHello"))
        );

        let empty_record = [22, 3, 1, 0, 0];
        assert!(matches!(parse(&empty_record), Parsed::NotHello(_)));

        let oversized_record = [22, 3, 1, 0x40, 0x01];
        assert!(matches!(parse(&oversized_record), Parsed::NotHello(_)));

        let huge_message = frame(&[1, 0x01, 0x00, 0x00, 0], usize::MAX);
        assert!(matches!(parse(&huge_message), Parsed::NotHello(why) if why.contains("larger")));

        let truncated_body = frame(&handshake_message(&[3, 3, 1, 2]), usize::MAX);
        assert!(
            matches!(parse(&truncated_body), Parsed::NotHello(why) if why.contains("truncated"))
        );

        let twice = handmade(0x0303, &[versions_ext(&[TLS13]), versions_ext(&[TLS13])]);
        assert!(matches!(parse(&twice), Parsed::NotHello(why) if why.contains("twice")));

        let mut two_names = Vec::new();
        for name in [&b"cabinet.tax.gov.ua"[..], b"prro.tax.gov.ua"] {
            two_names.push(SNI_HOST_NAME);
            two_names.extend_from_slice(&u16::try_from(name.len()).unwrap().to_be_bytes());
            two_names.extend_from_slice(name);
        }
        let mut sni = u16::try_from(two_names.len())
            .unwrap()
            .to_be_bytes()
            .to_vec();
        sni.extend_from_slice(&two_names);
        let two_sni = handmade(0x0303, &[(EXT_SERVER_NAME, sni)]);
        assert!(matches!(parse(&two_sni), Parsed::NotHello(why) if why.contains("more than one")));
    }

    #[test]
    fn protocols_print_safely() {
        assert_eq!(protocol_text(b"h2"), "h2");
        assert_eq!(protocol_text(b"grpc-exp"), "grpc-exp");
        assert_eq!(protocol_text(b"a b"), "0x612062");
        assert_eq!(protocol_text(&[0, 255]), "0x00ff");
    }
}
