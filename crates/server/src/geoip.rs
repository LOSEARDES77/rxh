//! Country of a client IP from the `[geoip]` database, for `country_allow`
//! and `country_deny`.

use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

use maxminddb::Reader;
use rxh_core::country::{self, CountryCode};

/// An open MaxMind DB file, loaded in memory.
#[derive(Debug)]
pub(crate) struct GeoIp(Reader<Vec<u8>>);

impl GeoIp {
    /// Reads and checks the database at `path`.
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        Reader::open_readfile(path)
            .map(Self)
            .map_err(|err| format!("geoip: cannot read {}: {err}", path.display()))
    }

    /// The `country.iso_code` of `ip`, if the database has one.
    fn country(&self, ip: IpAddr) -> Option<CountryCode> {
        // IPv4 clients of a dual stack listener arrive as `::ffff:a.b.c.d`.
        let result = self.0.lookup(ip.to_canonical()).ok()?;
        let code: &str = result
            .decode_path(&maxminddb::path!["country", "iso_code"])
            .ok()??;
        code.parse().ok()
    }
}

/// The `country_allow` and `country_deny` lists of a server or an entry.
#[derive(Debug, Clone, Default)]
pub(crate) struct CountryLists {
    allow: Vec<CountryCode>,
    deny: Vec<CountryCode>,
    /// Validation requires `[geoip]` when a list is not empty.
    geoip: Option<Arc<GeoIp>>,
}

impl CountryLists {
    pub(crate) fn new(
        allow: &[CountryCode],
        deny: &[CountryCode],
        geoip: Option<&Arc<GeoIp>>,
    ) -> Self {
        Self {
            allow: allow.to_vec(),
            deny: deny.to_vec(),
            geoip: geoip.cloned(),
        }
    }

    /// Returns true if both lists are empty: no lookup is needed.
    pub(crate) fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty()
    }

    /// Returns true if the country of `ip` passes the lists, see
    /// [`country::permitted`].
    pub(crate) fn permits(&self, ip: IpAddr) -> bool {
        if self.is_empty() {
            return true;
        }
        let country = self.geoip.as_ref().and_then(|geoip| geoip.country(ip));
        country::permitted(country, &self.allow, &self.deny)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_the_country_of_ipv4_ipv6_and_mapped_addresses() {
        let file = rxh_test_util::country_database(&[("81.0.0.0/8", "ES"), ("2a00::/16", "de")]);
        let geoip = Arc::new(GeoIp(Reader::from_source(file).expect("valid database")));
        let country = |ip: &str| geoip.country(ip.parse().unwrap()).map(|c| c.to_string());
        assert_eq!(country("81.1.2.3").as_deref(), Some("ES"));
        assert_eq!(country("::ffff:81.1.2.3").as_deref(), Some("ES"));
        assert_eq!(country("2a00::1").as_deref(), Some("DE"));
        assert_eq!(country("8.8.8.8"), None);

        let es = ["ES".parse().unwrap()];
        let allow = CountryLists::new(&es, &[], Some(&geoip));
        assert!(allow.permits("81.1.2.3".parse().unwrap()));
        assert!(!allow.permits("8.8.8.8".parse().unwrap()));
        let deny = CountryLists::new(&[], &es, Some(&geoip));
        assert!(!deny.permits("81.1.2.3".parse().unwrap()));
        assert!(deny.permits("2a00::1".parse().unwrap()));
        assert!(CountryLists::default().permits("81.1.2.3".parse().unwrap()));
    }

    #[test]
    fn a_missing_or_corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = GeoIp::open(&dir.path().join("none.mmdb")).unwrap_err();
        assert!(missing.contains("geoip: cannot read"), "{missing}");
        let corrupt = dir.path().join("corrupt.mmdb");
        std::fs::write(&corrupt, b"not a database").unwrap();
        assert!(GeoIp::open(&corrupt).is_err());
    }
}
