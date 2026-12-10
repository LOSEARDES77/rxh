//! Country codes for `country_allow` and `country_deny`, checked against the
//! country a GeoIP database gives for the client IP.

use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// An ISO 3166-1 alpha-2 country code such as `ES`, stored in uppercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct CountryCode([u8; 2]);

/// Returns true if a client in `country` passes the `country_allow` and
/// `country_deny` lists: `country` is in no `deny` entry, and in `allow`
/// unless `allow` is empty. A client without a known country (private and
/// loopback addresses, or ranges the database does not cover) fails a
/// non-empty `allow` and passes `deny`.
#[must_use]
pub fn permitted(
    country: Option<CountryCode>,
    allow: &[CountryCode],
    deny: &[CountryCode],
) -> bool {
    let listed = |list: &[CountryCode]| country.is_some_and(|code| list.contains(&code));
    !listed(deny) && (allow.is_empty() || listed(allow))
}

impl FromStr for CountryCode {
    type Err = String;

    /// Parses two ASCII letters, in any case.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.as_bytes() {
            &[first, second] if first.is_ascii_alphabetic() && second.is_ascii_alphabetic() => {
                Ok(Self([
                    first.to_ascii_uppercase(),
                    second.to_ascii_uppercase(),
                ]))
            }
            _ => Err(format!(
                "invalid country {text:?}, expected a two letter ISO 3166-1 code like \"ES\""
            )),
        }
    }
}

impl TryFrom<String> for CountryCode {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<CountryCode> for String {
    fn from(value: CountryCode) -> Self {
        value.to_string()
    }
}

impl fmt::Display for CountryCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", char::from(self.0[0]), char::from(self.0[1]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(list: &[&str]) -> Vec<CountryCode> {
        list.iter().map(|code| code.parse().unwrap()).collect()
    }

    #[test]
    fn parses_two_letters_in_any_case() {
        assert_eq!("es".parse::<CountryCode>().unwrap().to_string(), "ES");
        assert_eq!("Fr".parse::<CountryCode>().unwrap().to_string(), "FR");
        for bad in ["", "E", "ESP", "E1", "é", "--", " ES"] {
            assert!(
                bad.parse::<CountryCode>().is_err(),
                "{bad:?} should be invalid"
            );
        }
    }

    #[test]
    fn deny_wins_and_unknown_fails_allow_only() {
        let es = "ES".parse().ok();
        let us = "US".parse().ok();
        let allow = codes(&["ES", "FR"]);
        let deny = codes(&["ES"]);

        assert!(permitted(es, &allow, &[]));
        assert!(!permitted(us, &allow, &[]));
        assert!(
            !permitted(None, &allow, &[]),
            "an unknown country fails allow"
        );
        assert!(!permitted(es, &allow, &deny), "deny wins over allow");
        assert!(permitted(us, &[], &deny));
        assert!(
            permitted(None, &[], &deny),
            "an unknown country passes deny"
        );
        assert!(permitted(None, &[], &[]));
    }
}
