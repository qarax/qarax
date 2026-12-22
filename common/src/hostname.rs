//! Hostnames, and the patterns of them that security-group rules allow.

use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr;

/// A DNS name in the form names are compared in: lowercase, without the
/// root's dot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hostname(String);

/// The hosts a rule allows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostnamePattern {
    /// This one.
    Exact(Hostname),
    /// Every one below this one, at any depth, but not it: `*.example.com`.
    Below(Hostname),
}

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidHostname(String);

impl FromStr for Hostname {
    type Err = InvalidHostname;

    fn from_str(name: &str) -> Result<Self, InvalidHostname> {
        let lowercase = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
        let is_label = |label: &str| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        // An address reads as a name, but no lookup or certificate has it.
        if lowercase.len() > 253
            || !lowercase.split('.').all(is_label)
            || lowercase.parse::<Ipv4Addr>().is_ok()
        {
            return Err(InvalidHostname(name.to_string()));
        }
        Ok(Self(lowercase))
    }
}

impl FromStr for HostnamePattern {
    type Err = InvalidHostname;

    fn from_str(pattern: &str) -> Result<Self, InvalidHostname> {
        match pattern.strip_prefix("*.") {
            Some(parent) => parent.parse().map(Self::Below),
            None => pattern.parse().map(Self::Exact),
        }
    }
}

impl HostnamePattern {
    pub fn matches(&self, name: &Hostname) -> bool {
        match self {
            Self::Exact(host) => host == name,
            Self::Below(parent) => name
                .0
                .strip_suffix(&parent.0)
                .is_some_and(|below| below.ends_with('.')),
        }
    }
}

impl fmt::Display for Hostname {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for HostnamePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(host) => host.fmt(f),
            Self::Below(parent) => write!(f, "*.{parent}"),
        }
    }
}

impl fmt::Display for InvalidHostname {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not a hostname", self.0)
    }
}

impl std::error::Error for InvalidHostname {}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, name: &str) -> bool {
        pattern
            .parse::<HostnamePattern>()
            .unwrap()
            .matches(&name.parse().unwrap())
    }

    #[test]
    fn a_name_matches_itself_however_it_is_written() {
        assert!(matches("api.example.com", "API.Example.com."));
        assert!(!matches("api.example.com", "www.api.example.com"));
        assert!(!matches("api.example.com", "example.com"));
    }

    #[test]
    fn a_wildcard_matches_what_is_below_its_name_only() {
        assert!(matches("*.example.com", "a.example.com"));
        assert!(matches("*.example.com", "a.b.example.com"));
        assert!(!matches("*.example.com", "example.com"));
        assert!(!matches("*.example.com", "evilexample.com"));
    }

    #[test]
    fn what_is_not_a_hostname_is_refused() {
        for bad in [
            "", ".", "*", "*.", "a..b", "a.*.com", "**.com", "a b", "a/b", "10.0.0.1", "é.com",
        ] {
            assert!(bad.parse::<HostnamePattern>().is_err(), "{bad:?} parsed");
        }
        assert!("a".repeat(64).parse::<Hostname>().is_err());
    }
}
