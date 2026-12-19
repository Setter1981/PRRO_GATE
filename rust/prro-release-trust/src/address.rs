//! An address as it is shown, logged or recorded — without a user name or password — moved
//! unchanged from the gateway's `config` (which re-exports these at their old paths): the
//! download names its source by them, and a release's package address that carries one is
//! refused.

/// An address's authority (`user:password@host:port`) without its user-info part — THE one
/// place an address loses a user name or password before it is shown, logged or recorded
/// ([`shown_address`], [`without_credentials`]).
fn host_part(authority: &str) -> &str {
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

/// An address as it is shown, logged or recorded: without a `user@` / `user:password@` part
/// (with or without a scheme).
pub fn shown_address(url: &str) -> String {
    let url = url.trim();
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (format!("{s}://"), r),
        None => (String::new(), url),
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    format!("{scheme}{}{tail}", host_part(authority))
}

/// `text` with the user-info part of every `scheme://` address in it removed — for a message
/// that names an address (a failed request's error may quote it more than once).
pub fn without_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let authority_end = tail
            .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace())
            .unwrap_or(tail.len());
        out.push_str(host_part(&tail[..authority_end]));
        rest = &tail[authority_end..];
    }
    out.push_str(rest);
    out
}

/// Does `url` carry a user name or a password?
pub fn carries_credentials(url: &str) -> bool {
    shown_address(url) != url.trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every address named in a message loses its user-info part — and only that: an `@` past
    /// the end of the host (in a path, a query, a fragment, the next word) stays.
    #[test]
    fn every_address_in_a_message_loses_its_credentials_and_nothing_else() {
        assert_eq!(
            without_credentials(
                "GET http://u:p@h:9/x@y: refused; https://a@b?q=c@d, x://g@h#i@j and \
                 ftp://k@l said m@n"
            ),
            "GET http://h:9/x@y: refused; https://b?q=c@d, x://h#i@j and ftp://l said m@n"
        );
        assert_eq!(without_credentials("http://u:p@h"), "http://h");
        assert_eq!(
            without_credentials("no address here, user@host"),
            "no address here, user@host"
        );
        assert!(carries_credentials("https://u@h/x"));
        assert!(carries_credentials(" user:pw@h/x "));
        assert!(!carries_credentials(" https://h/x@y "));
        assert!(!carries_credentials("prro-0.2.0.exe"));
    }
}
