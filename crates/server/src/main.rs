use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use kybisis_server::config::Config;
use kybisis_server::serve::Service;
use kybisis_server::{backup, control, home_assistant, install};

/// Storage service for Kybisis. Without a command it starts a trial on this machine.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    /// Configuration file [default: /etc/kybisis/kybisis.toml, then ./kybisis-data/kybisis.toml]
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the service in the foreground
    Serve,
    /// Run as an app of Home Assistant, with its settings
    #[command(hide = true)]
    HomeAssistant,
    /// Set up the service on this Linux machine, or update it
    Install(Install),
    /// Make a link that creates one vault from a device
    Link,
    /// Show what the running service is doing
    Status,
    /// Show or change how much vaults may store
    #[command(subcommand)]
    Quota(Quota),
    /// Apply the configuration file without a restart
    Reload,
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Copy the database and the configuration into a new directory
    Backup { directory: PathBuf },
    /// Start again from a backup. The service must be stopped.
    Restore {
        #[arg(long)]
        from: PathBuf,
    },
}

#[derive(Debug, clap::Args)]
struct Install {
    /// Public name of this machine, such as sync.example.org
    #[arg(long)]
    domain: String,
    /// Accept the terms of the certificate authority
    #[arg(long)]
    agree_tos: bool,
    /// Address the certificate authority may write to
    #[arg(long)]
    contact: Option<String>,
    /// Another web server does HTTPS and forwards to this one
    #[arg(long)]
    behind_proxy: bool,
    /// Address and port [default: port 443 on every address, or 127.0.0.1:8787 behind a proxy]
    #[arg(long)]
    listen: Option<SocketAddr>,
    /// ACME directory [default: Let's Encrypt]
    #[arg(long)]
    acme_directory: Option<String>,
    /// Certificate of a private ACME service
    #[arg(long)]
    acme_ca: Option<PathBuf>,
    /// Allowance of vaults without one of their own
    #[arg(long, default_value_t = 1)]
    default_vault_mib: i64,
    /// Only show what would be done
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Subcommand)]
enum Quota {
    Show {
        #[arg(long)]
        vault: Option<String>,
    },
    Set {
        #[arg(long)]
        vault: String,
        #[arg(long, allow_negative_numbers = true)]
        mib: i64,
    },
    /// Return a vault to the default
    Clear {
        #[arg(long)]
        vault: String,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Say what is wrong with the configuration file, or what a reload would change
    Check,
}

const TRIAL: &str = "kybisis-data/kybisis.toml";
const TRIAL_CONFIG: &str = r#"# A trial that only this machine can reach.
origin = "http://127.0.0.1:8787"
listen = "127.0.0.1:8787"
data_dir = "."
# Apps on this machine need only the address.
create = "open"

[tls]
mode = "off"

[storage]
default_vault_mib = 1
"#;

fn find_config(given: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = given {
        return Ok(path);
    }
    [install::CONFIG, TRIAL]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .ok_or_else(|| "no configuration found. Name one with --config".to_owned())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("kybisis: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let Some(command) = cli.command else {
        let path = cli.config.unwrap_or_else(|| PathBuf::from(TRIAL));
        if !path.exists() {
            let dir = path.parent().unwrap_or(Path::new("."));
            std::fs::create_dir_all(dir)
                .and_then(|()| std::fs::write(&path, TRIAL_CONFIG))
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        return serve(&path, Mode::Trial);
    };
    if let Command::Install(options) = command {
        return install::install(&install::Options {
            domain: options.domain,
            behind_proxy: options.behind_proxy,
            listen: options.listen,
            agree_tos: options.agree_tos,
            contact: options.contact,
            acme_directory: options.acme_directory,
            acme_ca: options.acme_ca,
            default_vault_mib: options.default_vault_mib,
            dry_run: options.dry_run,
        });
    }
    if let Command::HomeAssistant = command {
        let path = home_assistant::prepare(Path::new(home_assistant::DATA))?;
        return serve(&path, Mode::HomeAssistant);
    }
    let path = find_config(cli.config)?;
    if let Command::Serve = command {
        return serve(&path, Mode::Plain);
    }
    let config = Config::load(&path)?;
    let send = |words: &str| {
        print!("{}", control::send(&config.data_dir, words)?);
        Ok(())
    };
    match command {
        Command::Serve | Command::HomeAssistant | Command::Install(_) => {
            unreachable!("handled above")
        }
        Command::Link => send("link"),
        Command::Status => send("status"),
        Command::Reload => send("reload"),
        Command::Quota(Quota::Show { vault: None }) => send("quota show"),
        Command::Quota(Quota::Show { vault: Some(id) }) => send(&format!("quota show {id}")),
        Command::Quota(Quota::Set { vault, mib }) => send(&format!("quota set {vault} {mib}")),
        Command::Quota(Quota::Clear { vault }) => send(&format!("quota clear {vault}")),
        Command::Config(ConfigCommand::Check) => {
            if control::file(&config.data_dir).exists() {
                return send("check");
            }
            println!("The configuration is valid.");
            Ok(())
        }
        Command::Backup { directory } => {
            let made = backup::create(&config.database(), &path, &directory)?;
            println!("{}", made.display());
            Ok(())
        }
        Command::Restore { from } => {
            let done = backup::restore(&from, &config.data_dir, &config.database())?;
            if done.closed > 0 {
                println!(
                    "{} vaults in the backup had been replaced since and stay closed.",
                    done.closed
                );
            }
            if done.wrong > 0 {
                println!(
                    "{} replacements do not fit this backup and were left out. Is it from this \
                     service?",
                    done.wrong
                );
            }
            println!(
                "Restored {} vaults. What was there before is kept in {}.\n\
                 Start the service again. Each vault accepts changes once one of its \
                 administrators confirms it.",
                done.vaults,
                done.old.display()
            );
            Ok(())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Plain,
    Trial,
    HomeAssistant,
}

fn serve(path: &Path, mode: Mode) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let service = Service::start(path).await?;
        let listener = service.bind().await?;
        eprintln!("kybisis serves {}", service.app.origin);
        if mode == Mode::HomeAssistant {
            home_assistant::settle(Path::new(home_assistant::DATA))?;
            let page = SocketAddr::from(([0, 0, 0, 0], 8099));
            home_assistant::show_page(service.clone(), page, home_assistant::SUPERVISOR).await?;
        }
        if mode == Mode::Trial {
            println!("Enter this as the server in an app on this machine:\n");
            println!("{}\n", service.app.origin);
            println!("If it asks for a link:\n");
            println!("{}", service.link(60).await?);
        }
        let stopping = service.clone();
        tokio::spawn(async move {
            stop_signal(&stopping).await;
            stopping.stop();
        });
        service.run(listener).await
    })
}

#[cfg(unix)]
async fn stop_signal(service: &std::sync::Arc<Service>) {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut stop), Ok(mut reload)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        return std::future::pending().await;
    };
    loop {
        tokio::select! {
            _ = stop.recv() => return,
            _ = tokio::signal::ctrl_c() => return,
            _ = reload.recv() => match service.command(&["reload"]).await {
                Ok(text) => eprint!("{text}"),
                Err(error) => eprintln!("reload: {error}"),
            }
        }
    }
}

#[cfg(not(unix))]
async fn stop_signal(_: &std::sync::Arc<Service>) {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}
