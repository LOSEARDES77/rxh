//! Backend address forms: `host:port`, `http://host[:port]`, `https://host[:port]`
//! and `unix//absolute/path.sock` (Caddy syntax).

use std::net::{Ipv4Addr, SocketAddr};

use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

/// Parses an address to listen on: `ip:port`, or `:port` for every IPv4
/// address, `0.0.0.0:port`.
///
/// # Errors
///
/// Returns a message with the accepted forms when `text` is neither.
pub fn parse_listen(text: &str) -> Result<SocketAddr, String> {
    if let Ok(address) = text.parse() {
        return Ok(address);
    }
    let port = text.strip_prefix(':').and_then(|port| {
        // `u16` also takes a `+` in front.
        let is_number = port.bytes().all(|byte| byte.is_ascii_digit());
        port.parse().ok().filter(|_| is_number)
    });
    match port {
        Some(port) => Ok(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port))),
        None => Err(format!(
            "invalid listen address {text:?}, expected an IP address and a port like \
             127.0.0.1:8080 or [::1]:8080, or :8080 for every IPv4 address"
        )),
    }
}

/// Deserializes with [`parse_listen`].
pub(crate) fn deserialize_listen<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<SocketAddr, D::Error> {
    parse_listen(&String::deserialize(deserializer)?).map_err(D::Error::custom)
}

/// URL scheme written in front of a backend address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    /// No scheme: `host:port`.
    Bare,

    /// `http://`, default port 80.
    Http,

    /// `https://`, default port 443.
    Https,
}

/// A parsed backend address. Borrows from the string it was parsed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendAddress<'a> {
    /// TCP endpoint.
    Tcp {
        /// Host name or IP; IPv6 literals keep their brackets.
        host: &'a str,

        /// Port, with the scheme default applied.
        port: u16,

        /// Scheme as written.
        scheme: Scheme,
    },

    /// Unix domain socket at this absolute path.
    Unix(&'a str),
}

impl<'a> BackendAddress<'a> {
    /// Parses one address. Port ranges must be expanded first.
    ///
    /// # Errors
    ///
    /// Returns a message when the address has none of the accepted forms.
    pub fn parse(address: &'a str) -> Result<Self, String> {
        let invalid = || {
            format!(
                "invalid backend address {address:?}, expected host:port, http://host[:port], \
                 https://host[:port] or unix//absolute/path"
            )
        };

        if let Some(path) = address.strip_prefix("unix/") {
            return if path.len() > 1 && path.starts_with('/') {
                Ok(Self::Unix(path))
            } else {
                Err(invalid())
            };
        }

        let (scheme, rest) = split_scheme(address);
        let (host, port) = split_host_port(rest).ok_or_else(invalid)?;
        let port = match (port, scheme) {
            (Some(port), _) => port.parse().map_err(|_| invalid())?,
            (None, Scheme::Http) => 80,
            (None, Scheme::Https) => 443,
            (None, Scheme::Bare) => return Err(invalid()),
        };
        if port == 0 {
            return Err(format!(
                "invalid backend address {address:?}, nothing listens on port 0"
            ));
        }
        Ok(Self::Tcp { host, port, scheme })
    }

    /// `host:port` of a TCP address.
    #[must_use]
    pub fn host_port(&self) -> Option<String> {
        match self {
            Self::Tcp { host, port, .. } => Some(format!("{host}:{port}")),
            Self::Unix(_) => None,
        }
    }
}

/// Splits `rest` into the scheme and what follows it.
pub(crate) fn split_scheme(address: &str) -> (Scheme, &str) {
    if let Some(rest) = address.strip_prefix("https://") {
        (Scheme::Https, rest)
    } else if let Some(rest) = address.strip_prefix("http://") {
        (Scheme::Http, rest)
    } else {
        (Scheme::Bare, address)
    }
}

/// Splits `host[:port]`, understanding `[v6]:port`. The host is non-empty and
/// has no `/`.
pub(crate) fn split_host_port(text: &str) -> Option<(&str, Option<&str>)> {
    let (host, port) = if text.starts_with('[') {
        let end = text.find(']')?;
        let port = match &text[end + 1..] {
            "" => None,
            after => Some(after.strip_prefix(':')?),
        };
        (&text[..=end], port)
    } else {
        match text.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        }
    };
    (!host.is_empty() && !host.contains('/')).then_some((host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_form() {
        let tcp = |host, port, scheme| BackendAddress::Tcp { host, port, scheme };
        assert_eq!(
            BackendAddress::parse("a:80"),
            Ok(tcp("a", 80, Scheme::Bare))
        );
        assert_eq!(
            BackendAddress::parse("https://a"),
            Ok(tcp("a", 443, Scheme::Https))
        );
        assert_eq!(
            BackendAddress::parse("http://a"),
            Ok(tcp("a", 80, Scheme::Http))
        );
        assert_eq!(
            BackendAddress::parse("https://[::1]:8443"),
            Ok(tcp("[::1]", 8443, Scheme::Https))
        );
        assert_eq!(
            BackendAddress::parse("unix//run/app.sock"),
            Ok(BackendAddress::Unix("/run/app.sock"))
        );
    }

    #[test]
    fn port_0_is_refused() {
        for address in ["a:0", "http://a:0", "https://[::1]:0", "127.0.0.1:00"] {
            let err = BackendAddress::parse(address).expect_err(address);
            assert!(err.contains("nothing listens on port 0"), "{err}");
            assert!(err.contains(&format!("{address:?}")), "{err}");
        }
    }

    #[test]
    fn listen_addresses() {
        for (text, address) in [
            ("127.0.0.1:8080", "127.0.0.1:8080"),
            ("[::]:8080", "[::]:8080"),
            (":8080", "0.0.0.0:8080"),
            (":0", "0.0.0.0:0"),
        ] {
            let address: SocketAddr = address.parse().expect(address);
            assert_eq!(parse_listen(text), Ok(address), "{text}");
        }
        for text in [
            "",
            ":",
            "8080",
            ":+80",
            ":99999",
            "localhost:8080",
            "::1:80x",
            "*:80",
        ] {
            let err = parse_listen(text).expect_err(text);
            assert!(err.contains(":8080 for every IPv4 address"), "{err}");
            assert!(err.contains(&format!("{text:?}")), "{err}");
        }
    }

    #[test]
    fn rejects_bad_forms() {
        for bad in [
            "a",
            ":80",
            "https://",
            "http://a/x",
            "unix/rel",
            "unix//",
            "a:x",
        ] {
            assert!(BackendAddress::parse(bad).is_err(), "{bad}");
        }
    }
}
