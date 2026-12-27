//! The configuration file. `docs/server.md` describes every setting.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use kybisis_core::quota::{MIB, allowance_from_mib};
use kybisis_core::wire::password_key;
use serde::Deserialize;

use crate::store::Limits;
use crate::writer::Live;

pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Creation {
    /// With a setup link from the operator.
    #[default]
    Key,
    /// Anyone who reaches the service, up to `storage.open_vaults`.
    Open,
    Closed,
}

impl Creation {
    pub fn name(self) -> &'static str {
        match self {
            Creation::Key => "key",
            Creation::Open => "open",
            Creation::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub enum Tls {
    /// Certificates from an ACME service, renewed without help.
    Acme {
        #[serde(default = "lets_encrypt")]
        directory: String,
        /// Extra trusted certificate for a private ACME service, in PEM.
        directory_ca: Option<PathBuf>,
        /// Where the certificate authority may write to.
        contact: Option<String>,
        /// The operator has read and accepts the certificate authority's terms.
        #[serde(default)]
        agree_tos: bool,
    },
    Files {
        certificate: PathBuf,
        key: PathBuf,
    },
    /// Plain HTTP, for a trial on this machine or behind a proxy that does TLS.
    Off {
        #[serde(default)]
        behind_proxy: bool,
    },
}

fn lets_encrypt() -> String {
    LETS_ENCRYPT.to_owned()
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Storage {
    pub default_vault_mib: i64,
    pub fragment_kib: u32,
    pub snapshot_page_kib: u32,
    pub read_page_kib: u32,
    pub max_tail_entries: u32,
    pub staging_pool_mib: u32,
    pub disk_reserve_mib: u32,
    /// With `create = "open"`, no more are created without a link once there are this many vaults.
    pub open_vaults: u32,
}

impl Default for Storage {
    fn default() -> Storage {
        Storage {
            default_vault_mib: 1,
            fragment_kib: 256,
            snapshot_page_kib: 256,
            read_page_kib: 1024,
            max_tail_entries: 1024,
            staging_pool_mib: 512,
            disk_reserve_mib: 1024,
            open_vaults: 20,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Backup {
    /// Daily copies kept in the data directory. Zero turns them off.
    pub keep: u32,
}

impl Default for Backup {
    fn default() -> Backup {
        Backup { keep: 7 }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// What clients connect to, and what their signatures name.
    pub origin: String,
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    pub tls: Tls,
    #[serde(default)]
    pub create: Creation,
    /// Creates vaults like a link does, but any number of them.
    pub password: Option<String>,
    #[serde(default)]
    pub browser_origins: Vec<String>,
    #[serde(default = "max_connections")]
    pub max_connections: u32,
    #[serde(default)]
    pub log_requests: bool,
    /// Whether devices can meet here to connect.
    #[serde(default = "yes")]
    pub relay: bool,
    #[serde(default)]
    pub storage: Storage,
    #[serde(default)]
    pub backup: Backup,
}

fn yes() -> bool {
    true
}

fn max_connections() -> u32 {
    4096
}

/// Scheme and host of an origin such as `https://sync.example.org` or `http://127.0.0.1:8787`.
pub fn split_origin(origin: &str) -> Option<(&str, &str)> {
    let (scheme, authority) = origin.split_once("://")?;
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || ".-:[]".contains(c);
    if !matches!(scheme, "http" | "https") || !authority.chars().all(allowed) {
        return None;
    }
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => {
            port.parse::<u16>().ok()?;
            host
        }
        _ => authority,
    };
    (!host.is_empty()).then_some((scheme, host))
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse()
            .is_ok_and(|ip: std::net::IpAddr| ip.is_loopback())
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut config = Config::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        // Relative to the file, wherever the command was started.
        let dir = path.parent().unwrap_or(Path::new(""));
        config.data_dir = dir.join(&config.data_dir);
        match &mut config.tls {
            Tls::Files { certificate, key } => {
                *certificate = dir.join(&*certificate);
                *key = dir.join(&*key);
            }
            Tls::Acme { directory_ca, .. } => {
                *directory_ca = directory_ca.take().map(|ca| dir.join(ca));
            }
            Tls::Off { .. } => {}
        }
        Ok(config)
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), String> {
        let (scheme, host) = split_origin(&self.origin).ok_or(
            "origin must look like https://sync.example.org, in lower case and without a path",
        )?;
        if scheme == "http" && !is_loopback(host) {
            return Err("origin must use https, except for a trial on this machine".to_owned());
        }
        match &self.tls {
            Tls::Acme {
                agree_tos,
                directory,
                ..
            } => {
                if scheme != "https" {
                    return Err("tls.mode \"acme\" needs an https origin".to_owned());
                }
                if !agree_tos {
                    return Err(format!(
                        "set tls.agree_tos = true once you accept the terms of {directory}"
                    ));
                }
            }
            Tls::Files { .. } if scheme != "https" => {
                return Err("tls.mode \"files\" needs an https origin".to_owned());
            }
            Tls::Off {
                behind_proxy: false,
            } if !self.listen.ip().is_loopback() => {
                return Err(
                    "without TLS, listen on a loopback address or set tls.behind_proxy = true"
                        .to_owned(),
                );
            }
            Tls::Files { .. } | Tls::Off { .. } => {}
        }
        for origin in &self.browser_origins {
            if origin != "*" && split_origin(origin).is_none() && !is_extension(origin) {
                return Err(format!("browser_origins: {origin} is not an origin"));
            }
        }
        if self.password.is_some() && self.password_key().is_none() {
            let form = "password must have 8 to 200 letters, digits or signs, without accents";
            return Err(form.to_owned());
        }
        let storage = &self.storage;
        allowance_from_mib(storage.default_vault_mib)
            .map_err(|e| format!("storage.default_vault_mib: {e}"))?;
        // Clients rely on 256 KiB. Requests are held in memory, hence the upper end.
        for (name, kib) in [
            ("fragment_kib", storage.fragment_kib),
            ("snapshot_page_kib", storage.snapshot_page_kib),
            ("read_page_kib", storage.read_page_kib),
        ] {
            if !(256..=8192).contains(&kib) {
                return Err(format!("storage.{name} must be from 256 to 8192"));
            }
        }
        if !(16..=65_536).contains(&storage.max_tail_entries) {
            return Err("storage.max_tail_entries must be from 16 to 65536".to_owned());
        }
        if storage.staging_pool_mib == 0 || self.max_connections == 0 {
            return Err("storage.staging_pool_mib and max_connections cannot be zero".to_owned());
        }
        Ok(())
    }

    pub fn live(&self) -> Live {
        let kib = |n: u32| u64::from(n) * 1024;
        let storage = &self.storage;
        Live {
            limits: Limits {
                fragment: kib(storage.fragment_kib),
                snapshot_page: kib(storage.snapshot_page_kib),
                read_entries: 1024,
                read_bytes: kib(storage.read_page_kib),
                tail_entries: u64::from(storage.max_tail_entries),
                staging_pool: u64::from(storage.staging_pool_mib) * MIB,
                // A password that nobody needs would only look like protection.
                open_vaults: match self.create {
                    Creation::Open if self.password.is_none() => u64::from(storage.open_vaults),
                    _ => 0,
                },
                password: self.password_key(),
            },
            disk_reserve: u64::from(storage.disk_reserve_mib) * MIB,
            create: self.create,
            browser_origins: self.browser_origins.clone(),
            log_requests: self.log_requests,
            relay: self.relay,
        }
    }

    fn password_key(&self) -> Option<[u8; 16]> {
        password_key(&self.origin, self.password.as_deref()?)
    }

    /// Who can create vaults, for the operator.
    pub fn creators(&self) -> &'static str {
        match (self.create, &self.password) {
            (Creation::Closed, _) => "nobody",
            (_, Some(_)) => "with the password or a link",
            (Creation::Key, None) => "with a link",
            (Creation::Open, None) => "anyone who has the address",
        }
    }

    /// Settings that differ from `running` and cannot change without a restart.
    pub fn needs_restart(&self, running: &Config) -> Vec<&'static str> {
        [
            ("origin", self.origin != running.origin),
            ("listen", self.listen != running.listen),
            ("data_dir", self.data_dir != running.data_dir),
            ("tls", self.tls != running.tls),
            (
                "max_connections",
                self.max_connections != running.max_connections,
            ),
            ("backup", self.backup != running.backup),
        ]
        .into_iter()
        .filter_map(|(name, differs)| differs.then_some(name))
        .collect()
    }

    pub fn database(&self) -> PathBuf {
        self.data_dir.join("cell-0.db")
    }

    pub fn host(&self) -> &str {
        split_origin(&self.origin).map_or("", |(_, host)| host)
    }
}

/// Browser extensions have origins such as `chrome-extension://abcdef`.
fn is_extension(origin: &str) -> bool {
    origin.split_once("://").is_some_and(|(scheme, id)| {
        matches!(scheme, "chrome-extension" | "moz-extension")
            && !id.is_empty()
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
        origin = "https://sync.example.org"
        listen = "[::]:443"
        data_dir = "/var/lib/kybisis"
        [tls]
        mode = "acme"
        agree_tos = true
        [storage]
        default_vault_mib = 64
    "#;

    #[test]
    fn the_example_is_valid_and_mistakes_are_not() {
        let config = Config::parse(GOOD).unwrap();
        assert_eq!(config.host(), "sync.example.org");
        assert_eq!(config.storage.disk_reserve_mib, 1024);
        assert_eq!(config.live().limits.fragment, 256 * 1024);
        for (from, to, why) in [
            ("= 64", "= 0", "default_vault_mib"),
            ("= 64", "= -1", "default_vault_mib"),
            ("= 64", "= 9223372036854775807", "default_vault_mib"),
            ("= 64", "= 64\nfragment_kib = 255", "fragment_kib"),
            ("default_vault_mib", "default_vault_mb", "default_vault_mb"),
            ("https:", "http:", "https"),
            ("example.org\"", "example.org/\"", "without a path"),
            ("sync.example", "Sync.example", "lower case"),
            ("agree_tos = true", "", "agree_tos"),
            ("\"acme\"", "\"off\"", "agree_tos"),
        ] {
            let text = GOOD.replacen(from, to, 1);
            assert_ne!(text, GOOD);
            let error = Config::parse(&text).unwrap_err();
            assert!(error.contains(why), "{to}: {error}");
        }
    }

    #[test]
    fn paths_are_relative_to_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kybisis.toml");
        let text = GOOD
            .replace("/var/lib/kybisis", "data")
            .replace("\"acme\"", "\"files\"")
            .replace(
                "agree_tos = true",
                "certificate = \"c.pem\"\nkey = \"k.pem\"",
            );
        std::fs::write(&file, text).unwrap();
        let config = Config::load(&file).unwrap();
        assert_eq!(config.data_dir, dir.path().join("data"));
        let (certificate, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
        assert_eq!(config.tls, Tls::Files { certificate, key });
    }

    #[test]
    fn plain_http_stays_on_this_machine_unless_a_proxy_is_declared() {
        let text = |origin: &str, listen: &str, proxy: bool| {
            format!(
                "origin = \"{origin}\"\nlisten = \"{listen}\"\ndata_dir = \"d\"\n\
                 [tls]\nmode = \"off\"\nbehind_proxy = {proxy}"
            )
        };
        assert!(Config::parse(&text("http://127.0.0.1:8787", "127.0.0.1:8787", false)).is_ok());
        assert!(Config::parse(&text("http://[::1]:8787", "[::1]:8787", false)).is_ok());
        assert!(Config::parse(&text("https://a.example", "10.0.0.1:80", false)).is_err());
        assert!(Config::parse(&text("https://a.example", "10.0.0.1:80", true)).is_ok());
        assert!(Config::parse(&text("http://a.example", "127.0.0.1:80", true)).is_err());
    }

    #[test]
    fn a_reload_reports_what_it_cannot_change() {
        let running = Config::parse(GOOD).unwrap();
        let storage = Config::parse(&GOOD.replace("= 64", "= 128")).unwrap();
        assert!(storage.needs_restart(&running).is_empty());
        let moved = Config::parse(&GOOD.replace(":443", ":8443")).unwrap();
        assert_eq!(moved.needs_restart(&running), ["listen"]);
    }
}
