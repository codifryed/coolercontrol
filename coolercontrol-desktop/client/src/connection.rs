// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::net::{IpAddr, Ipv6Addr};

pub const DEFAULT_ADDRESS: &str = "localhost";
pub const DEFAULT_PORT: u16 = 11987;

/// One daemon this app can connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub ssl: bool,
    /// Accept only a certificate that validates normally.
    pub strict_tls: bool,
}

impl Default for Connection {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: DEFAULT_ADDRESS.to_owned(),
            port: DEFAULT_PORT,
            ssl: true,
            strict_tls: false,
        }
    }
}

impl Connection {
    /// `host:port`, the name the window files this daemon's token, pin and sensors under.
    pub fn key(&self) -> String {
        format!("{}:{}", self.url_host(), self.port)
    }

    pub fn display_name(&self) -> String {
        match self.name.trim() {
            "" => self.key(),
            name => name.to_owned(),
        }
    }

    pub fn base_url(&self) -> String {
        let scheme = if self.ssl { "https" } else { "http" };
        format!("{scheme}://{}", self.key())
    }

    pub fn is_loopback(&self) -> bool {
        let host = self.host.to_lowercase();
        host == DEFAULT_ADDRESS || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    /// The same daemon, reached the same way. A new name alone is no reason to reconnect.
    pub fn same_target(&self, other: &Self) -> bool {
        self.key() == other.key() && self.ssl == other.ssl && self.strict_tls == other.strict_tls
    }

    fn url_host(&self) -> String {
        let host = self.host.to_lowercase();
        if host.parse::<Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    fn at(host: &str) -> Connection {
        Connection {
            host: host.to_owned(),
            ..Connection::default()
        }
    }

    #[test]
    fn keys_match_the_ones_the_window_writes() {
        assert_eq!(at("NAS.local").key(), "nas.local:11987");
        assert_eq!(at("::1").key(), "[::1]:11987");
        assert_eq!(at("192.168.1.2").base_url(), "https://192.168.1.2:11987");
    }

    #[test]
    fn only_this_machine_is_loopback() {
        for host in ["localhost", "LOCALHOST", "127.0.0.1", "127.8.0.1", "::1"] {
            assert!(at(host).is_loopback(), "{host}");
        }
        for host in ["nas.local", "192.168.1.2", "localhost.example.com"] {
            assert!(at(host).is_loopback().not(), "{host}");
        }
    }

    #[test]
    fn a_rename_is_the_same_target() {
        let renamed = Connection {
            name: "Office".to_owned(),
            ..at("nas.local")
        };
        assert!(renamed.same_target(&at("nas.local")));
        assert_eq!(renamed.display_name(), "Office");
        let strict = Connection {
            strict_tls: true,
            ..at("nas.local")
        };
        assert!(strict.same_target(&at("nas.local")).not());
    }
}
