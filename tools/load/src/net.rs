//! Devices: signed requests, each device over a connection of its own.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper_util::rt::TokioIo;
use kybisis_core::sign::{Params, Role, Target, content_digest, sign_request};
use kybisis_core::wire::{Failure, to_text};
use tokio::net::TcpSocket;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::vaults::Vault;

/// Connections from one address to one other address are limited by the number of ports.
const PER_ADDRESS: u64 = 20_000;

#[derive(Debug)]
pub enum Fault {
    /// The service answered with this code.
    Refused(String),
    Network(String),
}

impl Fault {
    pub fn name(&self) -> String {
        match self {
            Fault::Refused(code) => code.clone(),
            Fault::Network(text) => format!("network: {text}"),
        }
    }
}

fn network(error: impl std::fmt::Display) -> Fault {
    Fault::Network(error.to_string())
}

#[derive(Clone)]
pub struct Network {
    pub origin: String,
    pub port: u16,
    pub tls: Option<TlsConnector>,
    pub count: Arc<AtomicU64>,
}

impl Network {
    pub async fn connect(&self) -> Result<Connection, Fault> {
        let n = self.count.fetch_add(1, Ordering::Relaxed);
        let from = Ipv4Addr::new(127, 0, 0, 1 + (n / PER_ADDRESS % 250) as u8);
        let socket = TcpSocket::new_v4().map_err(network)?;
        socket.bind(SocketAddr::from((from, 0))).map_err(network)?;
        let stream = socket
            .connect(SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)))
            .await
            .map_err(network)?;
        stream.set_nodelay(true).map_err(network)?;
        let sender = match &self.tls {
            None => start(TokioIo::new(stream)).await?,
            Some(tls) => {
                let name = ServerName::try_from("localhost").expect("a name");
                start(TokioIo::new(
                    tls.connect(name, stream).await.map_err(network)?,
                ))
                .await?
            }
        };
        Ok(Connection {
            sender,
            origin: self.origin.clone(),
        })
    }
}

async fn start<S>(stream: S) -> Result<SendRequest<Full<Bytes>>, Fault>
where
    S: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (sender, connection) = handshake(stream).await.map_err(network)?;
    tokio::spawn(connection);
    Ok(sender)
}

pub struct Connection {
    sender: SendRequest<Full<Bytes>>,
    origin: String,
}

impl Connection {
    /// One request of a member below `/v1/vaults/{vault}`.
    pub async fn call(
        &mut self,
        vault: Vault,
        method: &str,
        rest: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Bytes, Fault> {
        let path = format!("/v1/vaults/{}{rest}", to_text(&vault.id().0));
        let uri = format!("{}{path}", self.origin);
        let digest = body.as_deref().map(content_digest);
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let created = now.map_err(network)?.as_secs();
        let params = Params {
            created,
            expires: created + 60,
            nonce: kybisis_server::http::random(),
            role: Role::Member,
        };
        let target = Target {
            method,
            uri: &uri,
            digest: digest.as_deref(),
        };
        let (input, signature) = sign_request(&vault.member(), &target, &params);
        let host = self.origin.split("://").nth(1).unwrap_or_default();
        let mut request = Request::builder()
            .method(method)
            .uri(&path)
            .header("host", host)
            .header("signature-input", input)
            .header("signature", signature);
        if let Some(digest) = digest {
            request = request
                .header("content-digest", digest)
                .header("content-type", "application/cbor");
        }
        let request = request
            .body(Full::new(Bytes::from(body.unwrap_or_default())))
            .map_err(network)?;
        self.sender.ready().await.map_err(network)?;
        let answer = self.sender.send_request(request).await.map_err(network)?;
        let status = answer.status();
        let body = answer.into_body().collect().await.map_err(network)?;
        let body = body.to_bytes();
        if status.is_success() {
            return Ok(body);
        }
        Err(match Failure::decode(&body) {
            Ok(failure) => Fault::Refused(failure.code.name().to_owned()),
            Err(_) => Fault::Refused(status.to_string()),
        })
    }
}
