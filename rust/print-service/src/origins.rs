//! The web pages that may call the service: the settings' `allowed_origins` and the flag
//! `--allow-origin`. A page is known by its origin — `scheme://host[:port]` — which the browser puts
//! into the header `Origin` and the page cannot change.

use std::net::Ipv6Addr;

/// Any page: the owner's explicit choice.
pub const ANY: &str = "*";

/// The origins that are allowed; none by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Origins {
    any: bool,
    /// Each once, in the form [`form`] gives.
    listed: Vec<String>,
}

impl Origins {
    /// These, and those of `entries`. `Err` names the entry that is not an origin.
    pub fn and(mut self, entries: &[String]) -> Result<Origins, String> {
        for entry in entries {
            if entry == ANY {
                self.any = true;
                continue;
            }
            let origin = form(entry).map_err(|why| format!("{entry:?} is not an origin: {why}"))?;
            if !self.listed.contains(&origin) {
                self.listed.push(origin);
            }
        }
        if self.any && !self.listed.is_empty() {
            return Err(format!(
                "\"{ANY}\" allows every page, so it must be the only entry (there is also {})",
                self.listed.join(", ")
            ));
        }
        Ok(self)
    }

    /// Whether every page may call.
    pub fn any(&self) -> bool {
        self.any
    }

    /// How many entries there are.
    pub fn count(&self) -> usize {
        self.listed.len() + usize::from(self.any)
    }

    /// Whether a request with this `Origin` may be served.
    pub fn allow(&self, origin: &str) -> bool {
        self.any || form(origin).is_ok_and(|o| self.listed.contains(&o))
    }
}

/// An origin as browsers write it: scheme and host in lower case, a scheme's usual port left out.
/// `Err` says what is wrong with it.
fn form(origin: &str) -> Result<String, String> {
    const SHAPE: &str = "it must be scheme://host or scheme://host:port";
    let (scheme, rest) = origin.split_once("://").ok_or(SHAPE)?;
    let scheme = scheme.to_ascii_lowercase();
    let mut letters = scheme.chars();
    if !letters.next().is_some_and(|c| c.is_ascii_lowercase())
        || !letters.all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return Err(SHAPE.into());
    }
    if rest.contains('*') {
        return Err("there are no patterns, only whole origins (or \"*\" alone)".into());
    }
    if rest.contains(['/', '?', '#']) {
        return Err("it must end with the host or the port, without a path or a \"/\"".into());
    }
    // An IPv6 address has colons of its own, inside its brackets.
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, Some(port)),
        _ => (rest, None),
    };
    let of_a_name = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
    let host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => {
            let v6: Ipv6Addr = v6.parse().map_err(|_| "its IPv6 address is wrong")?;
            format!("[{v6}]")
        }
        None if !host.is_empty() && host.chars().all(of_a_name) => host.to_ascii_lowercase(),
        None => {
            return Err(
                "its host must be a name or an address (a name with other than Latin letters: as \
                 the browser sends it, \"xn--…\")"
                    .into(),
            )
        }
    };
    let port = match port {
        Some(p) => match p.parse::<u16>() {
            Ok(n) if n != 0 && p.bytes().all(|b| b.is_ascii_digit()) => Some(n),
            _ => return Err(format!("its port {p:?} is not one of 1 to 65535")),
        },
        None => None,
    };
    let usual = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    Ok(match port.filter(|_| port != usual) {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_origin_has_one_form() {
        for (origin, want) in [
            ("https://shop.example", "https://shop.example"),
            ("HTTPS://Shop.Example:443", "https://shop.example"),
            ("http://shop.example:80", "http://shop.example"),
            ("http://shop.example:443", "http://shop.example:443"),
            ("http://192.0.2.7:8080", "http://192.0.2.7:8080"),
            ("http://[2001:DB8::0:1]:8080", "http://[2001:db8::1]:8080"),
            ("http://[::1]", "http://[::1]"),
            ("chrome-extension://abcdef", "chrome-extension://abcdef"),
        ] {
            assert_eq!(form(origin).as_deref(), Ok(want), "{origin}");
        }
    }

    #[test]
    fn what_is_not_an_origin_has_none() {
        for wrong in [
            "",
            "null",
            "shop.example",
            "https:shop.example",
            "://shop.example",
            "1s://shop.example",
            "https://",
            "https://:443",
            "https://shop.example/",
            "https://shop.example/till",
            "https://shop.example?x",
            "https://*.shop.example",
            "https://user@shop.example",
            "https://shop example",
            "https://крамниця.example",
            "https://shop.example:",
            "https://shop.example:0",
            "https://shop.example:+80",
            "https://shop.example:65536",
            "http://[::1",
            "http://[shop]",
            "https://a:1:2",
        ] {
            assert!(form(wrong).is_err(), "{wrong:?}: {:?}", form(wrong));
        }
    }
}
