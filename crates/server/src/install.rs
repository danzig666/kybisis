//! Setting the service up on a Linux machine with systemd.

use std::fs;
use std::net::{SocketAddr, TcpListener, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::config::{Config, LETS_ENCRYPT};
use crate::control;
use crate::http::random;

const BINARY: &str = "/usr/local/bin/kybisis";
pub const CONFIG: &str = "/etc/kybisis/kybisis.toml";
const DATA: &str = "/var/lib/kybisis";
const UNIT: &str = "/etc/systemd/system/kybisis.service";
const USER: &str = "kybisis";
/// How long to wait for the first certificate.
const PATIENCE: Duration = Duration::from_secs(240);

#[derive(Clone, Debug)]
pub struct Options {
    pub domain: String,
    /// Another web server does TLS and forwards plain HTTP.
    pub behind_proxy: bool,
    /// Port 443 on every address if there is none, or a local port behind another web server.
    pub listen: Option<SocketAddr>,
    pub agree_tos: bool,
    pub contact: Option<String>,
    pub acme_directory: Option<String>,
    pub acme_ca: Option<PathBuf>,
    pub default_vault_mib: i64,
    /// Only say what would be done.
    pub dry_run: bool,
}

/// Port 443 on every address. `[::]` includes IPv4, but does not exist where IPv6 is turned off.
fn any_address() -> String {
    let all = TcpListener::bind("[::]:0").map_or("0.0.0.0", |_| "[::]");
    format!("{all}:443")
}

/// Twelve letters and digits that nobody mixes up, for a remote control as well.
fn new_password() -> String {
    const SIGNS: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let sign = |byte: u8| char::from(SIGNS[usize::from(byte % 32)]);
    random::<12>().map(sign).iter().collect()
}

/// The configuration a new installation starts with.
pub fn config_text(options: &Options, password: &str) -> Result<String, String> {
    let quote = |text: &str| toml::Value::from(text).to_string();
    let mut text = format!(
        "# Kybisis. Apply changes with: sudo kybisis reload\n\
         origin = {}\n\
         listen = \"{}\"\n\
         data_dir = \"{DATA}\"\n\
         # \"key\": a new vault needs the password, or a link from `sudo kybisis link`.\n\
         # \"closed\": no new vaults.\n\
         create = \"key\"\n\
         # The first device of an app asks for it. Others connect to that one without it.\n\
         password = {}\n\n[tls]\n",
        quote(&format!("https://{}", options.domain)),
        match options.listen {
            Some(address) => address.to_string(),
            None if options.behind_proxy => "127.0.0.1:8787".to_owned(),
            None => any_address(),
        },
        quote(password),
    );
    if options.behind_proxy {
        text += "mode = \"off\"\nbehind_proxy = true\n";
    } else {
        text += &format!("mode = \"acme\"\nagree_tos = {}\n", options.agree_tos);
        let settings = [
            ("contact", options.contact.clone()),
            ("directory", options.acme_directory.clone()),
            (
                "directory_ca",
                options.acme_ca.as_ref().map(|p| p.display().to_string()),
            ),
        ];
        for (name, value) in settings {
            if let Some(value) = value {
                text += &format!("{name} = {}\n", quote(&value));
            }
        }
    }
    text += &format!(
        "\n[storage]\n# For every vault without a setting of its own.\ndefault_vault_mib = {}\n",
        options.default_vault_mib
    );
    Config::parse(&text)?;
    Ok(text)
}

/// The systemd unit. The service can write to its data directory and nowhere else.
pub fn unit_text() -> String {
    format!(
        "[Unit]
Description=Kybisis storage service
Documentation=https://github.com/danzig666/kybisis
Wants=network-online.target
After=network-online.target

[Service]
User={USER}
Group={USER}
ExecStart={BINARY} serve --config {CONFIG}
ExecReload={BINARY} reload --config {CONFIG}
Restart=on-failure
RestartSec=5
TimeoutStopSec=30
LimitNOFILE=65536
UMask=0077
StateDirectory=kybisis
StateDirectoryMode=0700
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
ProtectProc=invisible
ProtectClock=yes
ProtectHostname=yes
ProtectControlGroups=yes
ProtectKernelLogs=yes
ProtectKernelModules=yes
ProtectKernelTunables=yes
PrivateDevices=yes
PrivateTmp=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM

[Install]
WantedBy=multi-user.target
"
    )
}

fn succeeds(program: &str, args: &[&str]) -> bool {
    let run = Command::new(program).args(args).output();
    run.is_ok_and(|o| o.status.success())
}

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let shown = format!("{program} {}", args.join(" "));
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{shown}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{shown} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

fn write(path: &Path, content: &[u8], mode: u32) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(failed)?;
    }
    // A running program cannot be overwritten, but its file can be replaced.
    let temporary = path.with_extension("new");
    fs::write(&temporary, content).map_err(failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(mode)).map_err(failed)?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    fs::rename(&temporary, path).map_err(failed)
}

/// Finds out early what would otherwise fail late.
fn check(options: &Options, listen: SocketAddr) -> Result<(), String> {
    if !cfg!(target_os = "linux") || !Path::new("/run/systemd/system").exists() {
        return Err(
            "install needs Linux with systemd. Elsewhere, write a configuration and \
                    run: kybisis serve --config <file>"
                .to_owned(),
        );
    }
    if !succeeds("sh", &["-c", "test \"$(id -u)\" = 0"]) {
        return Err("install needs administrator rights. Run it with sudo.".to_owned());
    }
    if !options.behind_proxy {
        let found: Vec<String> = (options.domain.as_str(), 443)
            .to_socket_addrs()
            .map_err(|_| {
                format!(
                    "{} has no address in DNS yet. Add an A or AAAA record for this machine first.",
                    options.domain
                )
            })?
            .map(|a| a.ip().to_string())
            .collect();
        println!("{} points to {}", options.domain, found.join(", "));
    }
    let ours = succeeds("systemctl", &["is-active", "--quiet", "kybisis"]);
    if !ours && let Err(error) = TcpListener::bind(listen) {
        return Err(format!(
            "{listen} is not available: {error}. If a web server uses it, put Kybisis behind it \
             with --behind-proxy. If only one address of this machine is taken, name another with \
             --listen."
        ));
    }
    Ok(())
}

/// Installs, or updates the program and restarts it. An existing configuration is kept.
pub fn install(options: &Options) -> Result<(), String> {
    let proxied = options.behind_proxy;
    if !proxied && !options.agree_tos {
        return Err(format!(
            "The certificate comes from {}. Read its terms, then run this again with \
             --agree-tos to accept them.",
            options.acme_directory.as_deref().unwrap_or(LETS_ENCRYPT)
        ));
    }
    let text = config_text(options, &new_password())?;
    let config = Config::parse(&text)?;
    if options.dry_run {
        println!("Would copy this program to {BINARY}");
        println!("Would create the system user {USER} and {DATA}");
        println!("Would write {CONFIG}, unless it exists:\n\n{text}");
        println!("Would write {UNIT}:\n\n{}", unit_text());
        println!("Would start the service now and at every boot");
        return Ok(());
    }
    check(options, config.listen)?;
    let own = std::env::current_exe().map_err(|e| e.to_string())?;
    if own != Path::new(BINARY) {
        let program = fs::read(&own).map_err(|e| format!("{}: {e}", own.display()))?;
        write(Path::new(BINARY), &program, 0o755)?;
    }
    if !succeeds("id", &["-u", USER]) {
        run(
            "useradd",
            &[
                "--system",
                "--user-group",
                "--home-dir",
                DATA,
                "--no-create-home",
                "--shell",
                "/usr/sbin/nologin",
                USER,
            ],
        )?;
    }
    if Path::new(CONFIG).exists() {
        Config::load(Path::new(CONFIG))?;
        println!("Keeping {CONFIG}");
    } else {
        write(Path::new(CONFIG), text.as_bytes(), 0o600)?;
    }
    // Only the service may read the password.
    run("chgrp", &[USER, CONFIG])?;
    run("chmod", &["640", CONFIG])?;
    write(Path::new(UNIT), unit_text().as_bytes(), 0o644)?;
    // A file from before would answer for a service that is no longer there.
    let _ = fs::remove_file(control::file(Path::new(DATA)));
    run("systemctl", &["daemon-reload"])?;
    run("systemctl", &["enable", "--quiet", "kybisis"])?;
    run("systemctl", &["restart", "kybisis"])?;
    let Config {
        origin, password, ..
    } = Config::load(Path::new(CONFIG))?;
    println!("Waiting for {origin}");
    wait_until_ready(Path::new(DATA))?;
    println!("{origin} is ready.\n");
    if let Some(password) = password {
        println!(
            "Enter that address in your apps. The first device of each asks for this password:\n"
        );
        println!("{password}\n\nOr open this link in the first app:\n");
    } else {
        println!("Open this link in the first app:\n");
    }
    print!("{}", control::send(Path::new(DATA), "link")?);
    Ok(())
}

fn wait_until_ready(data_dir: &Path) -> Result<(), String> {
    let begun = Instant::now();
    let mut last = String::new();
    while begun.elapsed() < PATIENCE {
        match control::send(data_dir, "ready") {
            Ok(_) => return Ok(()),
            Err(why) if why.contains("failed") => last = why,
            Err(_) => {}
        }
        if !last.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!(
        "The service is installed but not ready. {last}\nIt keeps trying. Look at: sudo kybisis status"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Tls;

    fn options() -> Options {
        Options {
            domain: "sync.example.org".to_owned(),
            behind_proxy: false,
            listen: None,
            agree_tos: true,
            contact: None,
            acme_directory: None,
            acme_ca: None,
            default_vault_mib: 64,
            dry_run: false,
        }
    }

    #[test]
    fn the_written_configuration_is_valid() {
        let config = Config::parse(&config_text(&options(), &new_password()).unwrap()).unwrap();
        assert_eq!(config.origin, "https://sync.example.org");
        assert_eq!(config.storage.default_vault_mib, 64);
        let Tls::Acme { directory, .. } = config.tls else {
            panic!("certificates come from ACME");
        };
        assert_eq!(directory, LETS_ENCRYPT);
        let proxied = Options {
            behind_proxy: true,
            agree_tos: false,
            ..options()
        };
        let config = Config::parse(&config_text(&proxied, &new_password()).unwrap()).unwrap();
        assert_eq!(config.tls, Tls::Off { behind_proxy: true });
        assert_eq!(config.listen.to_string(), "127.0.0.1:8787");
        for behind_proxy in [false, true] {
            let one = Options {
                behind_proxy,
                listen: Some("127.0.0.1:443".parse().unwrap()),
                ..options()
            };
            let config = Config::parse(&config_text(&one, &new_password()).unwrap()).unwrap();
            assert_eq!(config.listen.to_string(), "127.0.0.1:443");
        }
    }

    #[test]
    fn odd_domains_do_not_get_into_the_file() {
        for domain in ["a b", "x\"\ncreate = \"open", "UPPER.example", "a/b", ""] {
            let bad = Options {
                domain: domain.to_owned(),
                ..options()
            };
            assert!(config_text(&bad, &new_password()).is_err(), "{domain:?}");
        }
    }

    #[test]
    fn terms_are_accepted_by_the_operator() {
        let silent = Options {
            agree_tos: false,
            dry_run: true,
            ..options()
        };
        assert!(install(&silent).unwrap_err().contains("--agree-tos"));
    }
}
