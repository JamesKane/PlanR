//! `lib/ndb`: Plan 9 `ndb(6)` network database parser and query engine.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

/// One `ndb(6)` tuple: an ordered list of `(attribute, value)` pairs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tuple {
    pub pairs: Vec<(String, String)>,
}

impl Tuple {
    #[must_use]
    pub fn matches(&self, attr: &str, val: &str) -> bool {
        self.pairs.iter().any(|(a, v)| a == attr && v == val)
    }

    #[must_use]
    pub fn get(&self, attr: &str) -> Option<&str> {
        self.pairs.iter().find(|(a, _)| a == attr).map(|(_, v)| v.as_str())
    }

    #[must_use]
    pub fn get_all(&self, attr: &str) -> Vec<&str> {
        self.pairs
            .iter()
            .filter(|(a, _)| a == attr)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

/// Parsed collection of `ndb(6)` tuples.
#[derive(Debug, Clone, Default)]
pub struct Database {
    pub tuples: Vec<Tuple>,
}

impl Database {
    #[must_use]
    pub const fn new() -> Self {
        Self { tuples: Vec::new() }
    }

    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut db = Self::default();
        db.append(text);
        db
    }

    /// Parses `ndb(6)` text and appends its tuples to `self`.
    pub fn append(&mut self, text: &str) {
        let mut current: Option<Tuple> = None;
        for raw_line in text.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let continued = line.starts_with(' ') || line.starts_with('\t');
            let pairs = parse_pairs(trimmed);
            if pairs.is_empty() {
                continue;
            }
            if continued {
                if let Some(cur) = current.as_mut() {
                    cur.pairs.extend(pairs);
                } else {
                    current = Some(Tuple { pairs });
                }
            } else {
                if let Some(prev) = current.take() {
                    self.tuples.push(prev);
                }
                current = Some(Tuple { pairs });
            }
        }
        if let Some(last) = current {
            self.tuples.push(last);
        }
    }

    /// Returns all tuples containing `attr=val`.
    #[must_use]
    pub fn find(&self, attr: &str, val: &str) -> Vec<&Tuple> {
        self.tuples.iter().filter(|t| t.matches(attr, val)).collect()
    }

    /// Returns the first `want` value from any tuple containing `attr=val`.
    #[must_use]
    pub fn lookup(&self, attr: &str, val: &str, want: &str) -> Option<&str> {
        self.tuples
            .iter()
            .find(|t| t.matches(attr, val))
            .and_then(|t| t.get(want))
    }

    /// Returns all `want` values across all tuples containing `attr=val`.
    #[must_use]
    pub fn lookup_all(&self, attr: &str, val: &str, want: &str) -> Vec<&str> {
        let mut out = Vec::new();
        for t in &self.tuples {
            if t.matches(attr, val) {
                for v in t.get_all(want) {
                    if !out.contains(&v) {
                        out.push(v);
                    }
                }
            }
        }
        out
    }

    /// Resolves a host name (`sys` or `dom`) to all configured IP addresses.
    #[must_use]
    pub fn resolve_host(&self, host: &str) -> Vec<&str> {
        let mut ips = self.lookup_all("sys", host, "ip");
        for ip in self.lookup_all("dom", host, "ip") {
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
        ips
    }

    /// Resolves a service name (or decimal port) for `proto` (`"tcp"` or `"udp"`).
    #[must_use]
    pub fn resolve_service(&self, proto: &str, svc: &str) -> Option<u16> {
        if let Ok(port) = svc.parse::<u16>() {
            return Some(port);
        }
        for t in &self.tuples {
            if t.matches(proto, svc)
                && let Some(p) = t.get("port").and_then(|s| s.parse::<u16>().ok())
            {
                return Some(p);
            }
        }
        default_port(svc)
    }

    /// Lists all `file=...` entries from `database=` tuples.
    #[must_use]
    pub fn database_files(&self) -> Vec<&str> {
        let mut out = Vec::new();
        for t in &self.tuples {
            if t.get("database").is_some() {
                for f in t.get_all("file") {
                    out.push(f);
                }
            }
        }
        out
    }
}

/// Well-known Plan 9 / Internet port table.
#[must_use]
pub fn default_port(svc: &str) -> Option<u16> {
    match svc {
        "ssh" => Some(22),
        "dns" | "domain" => Some(53),
        "bootps" | "dhcp" => Some(67),
        "bootpc" => Some(68),
        "http" | "www" => Some(80),
        "https" => Some(443),
        "9fs" => Some(564),
        "ticket" => Some(567),
        "secstore" => Some(5356),
        "exportfs" => Some(17007),
        "rexexec" => Some(17009),
        "ncpu" => Some(17010),
        "rcpu" => Some(17019),
        _ => None,
    }
}

fn parse_pairs(line: &str) -> Vec<(String, String)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'#' {
            break;
        }
        let attr_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() && bytes[i] != b'#' {
            i += 1;
        }
        let attr = &line[attr_start..i];
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1; // skip '='
        let val = if i < bytes.len() && bytes[i] == b'\'' {
            i += 1;
            let mut s = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        s.push('\'');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    let ch = line[i..].chars().next().expect("valid utf8");
                    s.push(ch);
                    i += ch.len_utf8();
                }
            }
            s
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'#' {
                i += 1;
            }
            String::from(&line[val_start..i])
        };
        if !attr.is_empty() {
            out.push((String::from(attr), val));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r"
# Plan R local network database
database=
    file=/lib/ndb/local
    file=/lib/ndb/common

ipnet=planr ip=10.0.2.0 ipmask=255.255.255.0
    ipgw=10.0.2.2
    dns=10.0.2.3
    auth=server
    authdom=planr.local

sys=server dom=server.planr.local
    ip=10.0.2.10
    ip=fd00::10
    ether=525400123456
    desc='main ''cpu'' server'

tcp=custom port=19001
";

    #[test]
    fn parses_tuples_continuations_quotes_and_queries() {
        let db = Database::parse(SAMPLE);
        assert_eq!(db.database_files(), ["/lib/ndb/local", "/lib/ndb/common"]);
        assert_eq!(db.resolve_host("server"), ["10.0.2.10", "fd00::10"]);
        assert_eq!(db.resolve_host("server.planr.local"), ["10.0.2.10", "fd00::10"]);
        assert_eq!(db.lookup("sys", "server", "desc"), Some("main 'cpu' server"));
        assert_eq!(db.lookup("ipnet", "planr", "authdom"), Some("planr.local"));
        assert_eq!(db.resolve_service("tcp", "rcpu"), Some(17019));
        assert_eq!(db.resolve_service("tcp", "custom"), Some(19001));
        assert_eq!(db.resolve_service("tcp", "8080"), Some(8080));
    }
}
