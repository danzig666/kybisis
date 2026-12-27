//! Running as an app of Home Assistant.
//!
//! Home Assistant writes the user's settings to `options.json`, shows a page of this app to its
//! administrators, and copies the data directory for its backups. It never needs to be asked for
//! anything.

use std::convert::Infallible;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use rusqlite::Connection;
use serde::Deserialize;
use tokio::net::TcpListener;

use crate::backup;
use crate::config::Config;
use crate::files::write_private;
use crate::serve::Service;

/// Where Home Assistant's own programs are in its network. It passes on what its administrators do.
pub const SUPERVISOR: IpAddr = IpAddr::V4(Ipv4Addr::new(172, 30, 32, 2));
pub const DATA: &str = "/data";
const CONFIG: &str = "kybisis.toml";
/// Not part of Home Assistant's backups, so a data directory without it comes from one.
const HERE: &str = "here";

/// `config.yaml` of the app describes each to the user.
#[derive(Debug, Deserialize)]
struct Settings {
    origin: String,
    create: String,
    #[serde(default)]
    password: String,
    relay: bool,
    default_vault_mib: i64,
    staging_pool_mib: u32,
    disk_reserve_mib: u32,
    daily_backups: u32,
    log_requests: bool,
}

impl Settings {
    fn config(self) -> String {
        let table = |entries: Vec<(&str, toml::Value)>| {
            let entries = entries.into_iter().map(|(k, v)| (k.to_owned(), v));
            entries.collect::<toml::Table>()
        };
        let mut config = table(vec![
            ("origin", self.origin.trim_end_matches('/').into()),
            ("listen", "0.0.0.0:8787".into()),
            ("data_dir", ".".into()),
            ("create", self.create.into()),
            ("relay", self.relay.into()),
            ("log_requests", self.log_requests.into()),
            (
                "tls",
                table(vec![("mode", "off".into()), ("behind_proxy", true.into())]).into(),
            ),
            (
                "storage",
                table(vec![
                    ("default_vault_mib", self.default_vault_mib.into()),
                    ("staging_pool_mib", self.staging_pool_mib.into()),
                    ("disk_reserve_mib", self.disk_reserve_mib.into()),
                ])
                .into(),
            ),
            (
                "backup",
                table(vec![("keep", self.daily_backups.into())]).into(),
            ),
        ]);
        let password = self.password.trim();
        if !password.is_empty() {
            config.insert("password".to_owned(), password.into());
        }
        format!("# Made from the settings in Home Assistant at every start.\n{config}")
    }
}

/// Makes the configuration, and notices if Home Assistant has put back a backup. Then every vault
/// waits for one of its administrators, as after `kybisis restore`.
pub fn prepare(data: &Path) -> Result<PathBuf, String> {
    let options = data.join("options.json");
    let failed = |path: &Path, e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let text = fs::read_to_string(&options).map_err(|e| failed(&options, &e))?;
    let settings: Settings = serde_json::from_str(&text).map_err(|e| failed(&options, &e))?;
    if settings.origin.is_empty() {
        return Err(
            "set \"origin\" to the address that apps will use, such as https://sync.example.org"
                .to_owned(),
        );
    }
    let text = settings.config();
    let config = Config::parse(&text)?;
    let path = data.join(CONFIG);
    write_private(&path, text.as_bytes()).map_err(|e| failed(&path, &e))?;

    let database = data.join(config.database().file_name().expect("it has a name"));
    if database.exists() && !data.join(HERE).exists() {
        // What the last run may have left in the log belongs to the database.
        Connection::open(&database)
            .and_then(|db| db.pragma_update(None, "journal_mode", "DELETE"))
            .map_err(|e| failed(&database, &e))?;
        let done = backup::restore(&database, data, &database)?;
        // The same content as in Home Assistant's backup.
        fs::remove_file(&done.old).map_err(|e| failed(&done.old, &e))?;
        eprintln!(
            "This is a backup of Home Assistant. {} vaults accept changes once one of their \
             administrators confirms it.",
            done.vaults
        );
    }
    Ok(path)
}

/// From now on the data directory is known. Before this, a new one would be taken for a backup, which
/// does no harm while it is empty.
pub fn settle(data: &Path) -> Result<(), String> {
    let path = data.join(HERE);
    write_private(
        &path,
        b"This file is not in backups. See home_assistant.rs.\n",
    )
    .map_err(|e| format!("{}: {e}", path.display()))
}

// The page ---------------------------------------------------------------------------------------

/// Serves the page for administrators, to `only` and nobody else.
pub async fn show_page(
    service: Arc<Service>,
    address: SocketAddr,
    only: IpAddr,
) -> Result<SocketAddr, String> {
    let failed = |e| format!("cannot listen on {address}: {e}");
    let listener = TcpListener::bind(address).await.map_err(failed)?;
    let at = listener.local_addr().map_err(failed)?;
    tokio::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            };
            if peer.ip() != only {
                continue;
            }
            let service = service.clone();
            tokio::spawn(async move {
                let answer = service_fn(move |request| {
                    let service = service.clone();
                    async move { Ok::<_, Infallible>(answer(&service, request).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .serve_connection(TokioIo::new(stream), answer)
                    .await;
            });
        }
    });
    Ok(at)
}

async fn answer(service: &Arc<Service>, request: Request<Incoming>) -> Response<Full<Bytes>> {
    let path = request.uri().path().trim_start_matches('/').to_owned();
    let (status, news) = match (request.method(), path.as_str()) {
        (&Method::GET, "") => (StatusCode::OK, String::new()),
        (&Method::POST, "link" | "quota") => match act(service, &path, request).await {
            Ok(news) => (StatusCode::OK, news),
            Err(error) => (
                StatusCode::BAD_REQUEST,
                format!("<p class=\"bad\" role=\"alert\">{}</p>", escape(&error)),
            ),
        },
        _ => (
            StatusCode::NOT_FOUND,
            "<p>There is no such page.</p>".into(),
        ),
    };
    let text = |answer: Result<String, String>| escape(&answer.unwrap_or_else(|error| error));
    let page = PAGE
        .replace("{status}", &text(service.command(&["status"]).await))
        .replace("{vaults}", &text(service.command(&["quota", "show"]).await))
        // Last, so that nothing in it is replaced.
        .replace("{news}", &news);
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        // A link on it lets somebody in.
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'self'",
        )
        .body(Full::new(page.into()))
        .expect("the parts are valid")
}

async fn act(
    service: &Arc<Service>,
    path: &str,
    request: Request<Incoming>,
) -> Result<String, String> {
    if path == "link" {
        let text = service.command(&["link"]).await?;
        let (link, rest) = text.split_once('\n').unwrap_or((&text, ""));
        return Ok(format!(
            "<p>Open the sync settings of an app and enter this link:</p>\
             <p><input readonly aria-label=\"Link\" value=\"{}\"></p><p>{}</p>",
            escape(link),
            escape(rest)
        ));
    }
    let body = Limited::new(request.into_body(), 1024).collect().await;
    let body = body.map_err(|e| e.to_string())?.to_bytes();
    let form = String::from_utf8_lossy(&body);
    // Neither an ID nor a number has characters that a form changes.
    let field = |name: &str| {
        let mut fields = form.split('&').filter_map(|pair| pair.split_once('='));
        fields
            .find(|(n, _)| *n == name)
            .map_or("", |(_, value)| value)
    };
    let (vault, mib) = (field("vault"), field("mib"));
    let text = match mib {
        "" => service.command(&["quota", "clear", vault]).await?,
        mib => service.command(&["quota", "set", vault, mib]).await?,
    };
    Ok(format!("<pre role=\"status\">{}</pre>", escape(&text)))
}

fn escape(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => safe.push_str("&amp;"),
            '<' => safe.push_str("&lt;"),
            '>' => safe.push_str("&gt;"),
            '"' => safe.push_str("&quot;"),
            c => safe.push(c),
        }
    }
    safe
}

const PAGE: &str = r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width">
<title>Kybisis</title>
<style>
:root { color-scheme: light dark }
body { font: 16px/1.5 system-ui, sans-serif; max-width: 45rem; margin: 0 auto; padding: 1rem }
pre { overflow-x: auto }
input, button { font: inherit; padding: .5rem }
input[readonly] { width: 100%; box-sizing: border-box }
form { display: flex; flex-wrap: wrap; gap: .75rem; align-items: end }
label { display: grid }
.bad { font-weight: bold }
</style>
<h1>Kybisis</h1>
{news}
<h2>First device</h2>
<p>A link creates one vault from an app. Other devices then connect to that one.</p>
<form method="post" action="link"><button>Make a link</button></form>
<h2>Status</h2>
<pre>{status}</pre>
<h2>Vaults</h2>
<pre>{vaults}</pre>
<form method="post" action="quota">
<label>Vault ID <input name="vault" required pattern="[A-Za-z0-9_\-]+" autocomplete="off"></label>
<label>MiB, or empty for the default <input name="mib" type="number" min="1"></label>
<button>Change allowance</button>
</form>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    const OPTIONS: &str = r#"{"origin": "https://sync.example.org/", "create": "key", "relay": true,
        "default_vault_mib": 64, "staging_pool_mib": 512, "disk_reserve_mib": 1, "daily_backups": 7,
        "log_requests": false}"#;

    #[test]
    fn settings_become_a_configuration_and_mistakes_are_told() {
        let dir = tempfile::tempdir().unwrap();
        let prepare = |options: &str| {
            fs::write(dir.path().join("options.json"), options).unwrap();
            prepare(dir.path())
        };
        let config = Config::load(&prepare(OPTIONS).unwrap()).unwrap();
        assert_eq!(config.origin, "https://sync.example.org");
        assert_eq!(config.storage.default_vault_mib, 64);
        assert_eq!(config.password, None);
        let with = OPTIONS.replacen("\"relay\"", "\"password\": \"correct horse\", \"relay\"", 1);
        let config = Config::load(&prepare(&with).unwrap()).unwrap();
        assert_eq!(config.password.as_deref(), Some("correct horse"));
        for (from, to, why) in [
            ("https://sync.example.org/", "", "such as https://"),
            ("https:", "http:", "https"),
            ("\"key\"", "\"nobody\"", "nobody"),
            (
                "example.org/",
                "example.org\\\"\\ncreate = \\\"open",
                "origin",
            ),
            ("64", "0", "default_vault_mib"),
            (
                "\"relay\"",
                "\"password\": \"short\", \"relay\"",
                "password must",
            ),
        ] {
            let error = prepare(&OPTIONS.replacen(from, to, 1)).unwrap_err();
            assert!(error.contains(why), "{to}: {error}");
        }
    }

    fn held(service: &str) -> &str {
        let line = service.lines().find(|l| l.starts_with("awaiting")).unwrap();
        line.split_whitespace().last().unwrap()
    }

    /// A client in few words. Gives the whole answer.
    async fn ask(address: SocketAddr, request: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let _ = stream.write_all(request.as_bytes()).await;
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer).await;
        answer
    }

    fn post(path: &str, body: &str) -> String {
        let length = body.len();
        format!(
            "POST /{path} HTTP/1.1\r\nhost: a\r\nconnection: close\r\ncontent-length: {length}\r\n\r\n{body}"
        )
    }

    #[tokio::test]
    async fn the_page_is_for_home_assistant_only() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("options.json"), OPTIONS).unwrap();
        let service = Service::start(&prepare(dir.path()).unwrap()).await.unwrap();
        let local = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let page = show_page(service.clone(), local, local.ip()).await.unwrap();
        let get = "GET / HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\r\n";
        let shown = ask(page, get).await;
        assert!(shown.starts_with("HTTP/1.1 200"), "{shown}");
        assert!(shown.contains("There are no vaults yet."));
        assert!(!shown.contains("setup="), "only after asking for it");
        let linked = ask(page, &post("link", "")).await;
        assert!(linked.contains("value=\"https://sync.example.org/c#setup="));
        let wrong = ask(page, &post("quota", "vault=<b>&mib=5")).await;
        assert!(wrong.starts_with("HTTP/1.1 400"), "{wrong}");
        assert!(wrong.contains("&lt;b&gt; is not a vault ID"));
        let other = show_page(service.clone(), local, SUPERVISOR).await.unwrap();
        assert_eq!(ask(other, get).await, "");
        service.stop();
    }

    #[test]
    fn a_backup_of_home_assistant_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        fs::write(data.join("options.json"), OPTIONS).unwrap();
        let run = || {
            let path = prepare(data).unwrap();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let id = runtime.block_on(async {
                let service = Service::start(&path).await.unwrap();
                settle(data).unwrap();
                let status = service.command(&["status"]).await.unwrap();
                assert_eq!(held(&status), "0");
                let id = service.app.identity;
                let app = service.app.clone();
                tokio::task::spawn_blocking(move || app.writer.stop())
                    .await
                    .unwrap();
                id
            });
            drop(runtime);
            (id.service, id.restore_id)
        };
        let first = run();
        // An ordinary restart.
        assert_eq!(run(), first);
        fs::remove_file(data.join(HERE)).unwrap();
        let restored = run();
        assert_eq!(restored.0, first.0);
        assert_ne!(restored.1, first.1, "devices have to hear about it");
        assert_eq!(run(), restored);
        let left = fs::read_dir(data).unwrap().flatten();
        let names: Vec<_> = left.map(|e| e.file_name().into_string().unwrap()).collect();
        assert!(!names.iter().any(|n| n.contains("before")), "{names:?}");
    }
}
