//! Writes small MaxMind DB files with a country per network, for the tests of
//! `country_allow` and `country_deny`.
//!
//! The file has an IPv6 search tree with 24 bit records (IPv4 networks sit
//! under `::/96`, as in the MaxMind files), a data section holding one
//! `{ country = { iso_code = "ES" } }` map per country, and the metadata.
//! See <https://maxmind.github.io/MaxMind-DB/>.

use std::collections::HashMap;
use std::net::IpAddr;

/// Bytes between the search tree and the data section.
const SEPARATOR: u32 = 16;

/// Start of the metadata section.
const METADATA_MARKER: &[u8] = b"\xab\xcd\xefMaxMind.com";

/// Data section type numbers.
const STRING: u8 = 2;
const UINT16: u8 = 5;
const UINT32: u8 = 6;
const MAP: u8 = 7;
const UINT64: u8 = 9;
const ARRAY: u8 = 11;

/// One record of a search tree node.
#[derive(Clone, Copy)]
enum Record {
    Empty,
    Node(u32),
    /// Offset in the data section.
    Data(u32),
}

/// Returns a MaxMind DB file that maps each network of `networks` (CIDR like
/// `81.0.0.0/8` or `2a00::/16`) to its two letter country code, like a
/// GeoLite2 Country database.
///
/// # Panics
///
/// Panics on an invalid network, or when a network overlaps another.
#[must_use]
pub fn country_database(networks: &[(&str, &str)]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut offsets: HashMap<&str, u32> = HashMap::new();
    let mut nodes = vec![[Record::Empty; 2]];

    for &(network, country) in networks {
        let offset = *offsets.entry(country).or_insert_with(|| {
            let offset = u32::try_from(data.len()).expect("small data section");
            control(&mut data, MAP, 1);
            string(&mut data, "country");
            control(&mut data, MAP, 1);
            string(&mut data, "iso_code");
            string(&mut data, country);
            offset
        });
        let (bits, prefix) = parse(network);
        insert(&mut nodes, bits, prefix, offset);
    }

    let node_count = u32::try_from(nodes.len()).expect("small tree");
    let mut file = Vec::new();
    for node in &nodes {
        for record in node {
            let value = match *record {
                Record::Empty => node_count,
                Record::Node(index) => index,
                Record::Data(offset) => node_count + SEPARATOR + offset,
            };
            assert!(value < 1 << 24, "record {value} does not fit in 24 bits");
            file.extend_from_slice(&value.to_be_bytes()[1..]);
        }
    }
    file.extend_from_slice(&[0; SEPARATOR as usize]);
    file.extend_from_slice(&data);
    file.extend_from_slice(METADATA_MARKER);
    metadata(&mut file, node_count);
    file
}

/// The 128 bits of `network` and its prefix length in the IPv6 tree.
fn parse(network: &str) -> (u128, u32) {
    let (address, prefix) = network
        .split_once('/')
        .unwrap_or_else(|| panic!("{network:?} needs a /prefix"));
    let prefix: u32 = prefix.parse().expect("numeric prefix");
    match address.parse::<IpAddr>().expect("valid address") {
        IpAddr::V4(address) => {
            assert!((1..=32).contains(&prefix), "bad IPv4 prefix in {network}");
            (u128::from(u32::from(address)), 96 + prefix)
        }
        IpAddr::V6(address) => {
            assert!((1..=128).contains(&prefix), "bad IPv6 prefix in {network}");
            (u128::from(address), prefix)
        }
    }
}

/// Adds the path of the first `prefix` bits of `bits`, ending in `offset`.
fn insert(nodes: &mut Vec<[Record; 2]>, bits: u128, prefix: u32, offset: u32) {
    let bit = |depth: u32| usize::from((bits >> (127 - depth)) & 1 == 1);
    let mut node = 0;
    for depth in 0..prefix - 1 {
        node = match nodes[node][bit(depth)] {
            Record::Node(next) => next as usize,
            Record::Empty => {
                nodes.push([Record::Empty; 2]);
                let next = nodes.len() - 1;
                nodes[node][bit(depth)] = Record::Node(u32::try_from(next).expect("small tree"));
                next
            }
            Record::Data(_) => panic!("networks overlap"),
        };
    }
    match nodes[node][bit(prefix - 1)] {
        Record::Empty => nodes[node][bit(prefix - 1)] = Record::Data(offset),
        _ => panic!("networks overlap"),
    }
}

/// Writes the metadata map.
fn metadata(out: &mut Vec<u8>, node_count: u32) {
    control(out, MAP, 9);
    string(out, "binary_format_major_version");
    unsigned(out, UINT16, 2);
    string(out, "binary_format_minor_version");
    unsigned(out, UINT16, 0);
    string(out, "build_epoch");
    unsigned(out, UINT64, 1_700_000_000);
    string(out, "database_type");
    string(out, "RXH-Test-Country");
    string(out, "description");
    control(out, MAP, 0);
    string(out, "ip_version");
    unsigned(out, UINT16, 6);
    string(out, "languages");
    control(out, ARRAY, 0);
    string(out, "node_count");
    unsigned(out, UINT32, u64::from(node_count));
    string(out, "record_size");
    unsigned(out, UINT16, 24);
}

/// Writes a control byte for `kind` and `size`, below 29.
fn control(out: &mut Vec<u8>, kind: u8, size: usize) {
    let size = u8::try_from(size)
        .ok()
        .filter(|&size| size < 29)
        .expect("only short values are written");
    if kind <= 7 {
        out.push(kind << 5 | size);
    } else {
        // Extended types: type 0 in the control byte, then the type minus 7.
        out.push(size);
        out.push(kind - 7);
    }
}

fn string(out: &mut Vec<u8>, text: &str) {
    control(out, STRING, text.len());
    out.extend_from_slice(text.as_bytes());
}

/// Writes `value` big-endian, in as few bytes as it takes.
fn unsigned(out: &mut Vec<u8>, kind: u8, value: u64) {
    let bytes = value.to_be_bytes();
    let skip = bytes.iter().take_while(|&&byte| byte == 0).count();
    control(out, kind, bytes.len() - skip);
    out.extend_from_slice(&bytes[skip..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maxminddb_reads_the_countries_back() {
        let file = country_database(&[
            ("81.0.0.0/8", "ES"),
            ("82.1.2.0/24", "FR"),
            ("127.0.0.0/8", "ES"),
            ("2a00::/16", "DE"),
        ]);
        let reader = maxminddb::Reader::from_source(file).expect("valid database");
        let country = |ip: &str| -> Option<String> {
            let result = reader.lookup(ip.parse().unwrap()).unwrap();
            result
                .decode_path(&maxminddb::path!["country", "iso_code"])
                .unwrap()
        };
        assert_eq!(country("81.200.3.4").as_deref(), Some("ES"));
        assert_eq!(country("127.0.0.1").as_deref(), Some("ES"));
        assert_eq!(country("82.1.2.255").as_deref(), Some("FR"));
        assert_eq!(country("82.1.3.0"), None);
        assert_eq!(country("2a00:1450::1").as_deref(), Some("DE"));
        assert_eq!(country("2a01::1"), None);
        assert_eq!(country("8.8.8.8"), None);
    }
}
