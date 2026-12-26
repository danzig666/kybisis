//! Operator commands to the running service.
//!
//! The service listens on a random loopback port and writes the port and a random secret to a
//! file only its own user and the administrator can read. A command is one line of text, and so
//! is the secret before it. The answer is `ok` or `error`, then text.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use crate::files::write_private;
use crate::http::random;
use crate::serve::Service;

const FILE: &str = "control";

pub fn file(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

/// Sends a command. Returns the text of the answer.
pub fn send(data_dir: &Path, command: &str) -> Result<String, String> {
    let path = file(data_dir);
    let text = std::fs::read_to_string(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            format!("kybisis is not running with {}", data_dir.display())
        }
        _ => format!("{}: {e}", path.display()),
    })?;
    let (port, secret) = text
        .trim()
        .split_once(' ')
        .ok_or("the control file is damaged")?;
    let port: u16 = port.parse().map_err(|_| "the control file is damaged")?;
    let gone = |e: std::io::Error| format!("kybisis does not answer: {e}");
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).map_err(gone)?;
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .map_err(gone)?;
    write!(stream, "{secret}\n{command}\n").map_err(gone)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).map_err(gone)?;
    match answer.split_once('\n') {
        Some(("ok", text)) => Ok(text.to_owned()),
        Some(("error", text)) => Err(text.trim_end().to_owned()),
        _ => Err("kybisis closed the connection".to_owned()),
    }
}

pub async fn listen(service: Arc<Service>, data_dir: &Path) -> std::io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let secret: String = random::<32>().iter().map(|b| format!("{b:02x}")).collect();
    let content = format!("{} {secret}\n", listener.local_addr()?.port());
    write_private(&file(data_dir), content.as_bytes())?;
    // Comparing digests takes the same time wherever the first difference is.
    let expected = Sha256::digest(&secret);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let service = service.clone();
            tokio::spawn(async move {
                let exchange = async {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read.take(4096)).lines();
                    let secret = lines.next_line().await?.unwrap_or_default();
                    if Sha256::digest(&secret) != expected {
                        return Ok(());
                    }
                    let command = lines.next_line().await?.unwrap_or_default();
                    let words: Vec<&str> = command.split(' ').collect();
                    let answer = match service.command(&words).await {
                        Ok(text) => format!("ok\n{text}"),
                        Err(text) => format!("error\n{text}\n"),
                    };
                    write.write_all(answer.as_bytes()).await?;
                    write.shutdown().await
                };
                let _: Result<std::io::Result<()>, _> =
                    tokio::time::timeout(Duration::from_secs(60), exchange).await;
            });
        }
    });
    Ok(())
}
