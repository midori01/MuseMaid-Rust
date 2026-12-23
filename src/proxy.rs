//! grammers speaks SOCKS5 only, so an HTTP CONNECT proxy is reached through
//! an in-process SOCKS5 server on localhost.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use base64::prelude::{Engine, BASE64_STANDARD};
use percent_encoding::percent_decode_str;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::util::env_nonempty;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_RESPONSE_HEADER: u64 = 16 * 1024;

const GENERAL_FAILURE: u8 = 1;
const COMMAND_NOT_SUPPORTED: u8 = 7;
const ADDRESS_NOT_SUPPORTED: u8 = 8;

/// SOCKS5 URL for grammers; the bridge, if any, stops on drop.
#[derive(Default)]
pub struct Egress {
    pub url: Option<String>,
    pub description: String,
    _bridge: JoinSet<()>,
}

impl Egress {
    pub fn direct() -> Self {
        Self { description: "direct".into(), ..Self::default() }
    }

    /// Use `configured` (`socks5://` or `http://`), else the proxy
    /// environment variables, else connect directly.
    pub async fn open(configured: Option<&str>) -> Result<Self> {
        let upstream = match configured.map(str::trim) {
            Some(url) if url.starts_with("socks5://") => {
                return Ok(Self { url: Some(url.into()), description: "SOCKS5".into(), ..Self::default() })
            }
            Some(url) => Upstream::parse(url)?,
            None => match Upstream::from_env() {
                Some(upstream) => upstream,
                None => return Ok(Self::direct()),
            },
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.context("cannot start the proxy bridge")?;
        let url = Some(format!("socks5://{}", listener.local_addr()?));
        let description = format!("HTTP CONNECT {}", upstream.addr);
        let mut bridge = JoinSet::new();
        bridge.spawn(serve(listener, upstream));
        Ok(Self { url, description, _bridge: bridge })
    }
}

#[derive(Clone)]
struct Upstream {
    addr: String,
    authorization: String,
}

impl Upstream {
    fn parse(url: &str) -> Result<Self> {
        let rest = url.strip_prefix("http://").context("proxy URL must start with socks5:// or http://")?;
        let authority = rest.split('/').next().unwrap_or_default();
        let (auth, addr) = authority.rsplit_once('@').unwrap_or(("", authority));
        ensure!(!addr.is_empty(), "proxy URL has no host");
        let authorization = if auth.is_empty() {
            String::new()
        } else {
            let (user, password) = auth.split_once(':').unwrap_or((auth, ""));
            let mut credentials: Vec<u8> = percent_decode_str(user).collect();
            credentials.push(b':');
            credentials.extend(percent_decode_str(password));
            format!("Proxy-Authorization: Basic {}\r\n", BASE64_STANDARD.encode(credentials))
        };
        Ok(Self { addr: addr.into(), authorization })
    }

    fn from_env() -> Option<Self> {
        ["https_proxy", "http_proxy", "all_proxy", "HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"]
            .iter()
            .filter_map(|name| env_nonempty(name))
            .find_map(|url| Self::parse(url.trim()).ok())
    }

    /// Open a tunnel. The reader may already hold tunnelled bytes.
    async fn connect(&self, target: &str) -> Result<BufReader<TcpStream>> {
        let mut stream = BufReader::new(TcpStream::connect(&self.addr).await?);
        let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{}\r\n", self.authorization);
        stream.write_all(request.as_bytes()).await?;
        let mut header = (&mut stream).take(MAX_RESPONSE_HEADER);
        let mut status = String::new();
        header.read_line(&mut status).await?;
        let code = status.split_whitespace().nth(1).unwrap_or_default();
        ensure!(code.len() == 3 && code.starts_with('2'), "CONNECT refused: {}", status.trim());
        loop {
            let mut line = String::new();
            header.read_line(&mut line).await?;
            ensure!(line.ends_with('\n'), "incomplete CONNECT response");
            if line.trim().is_empty() {
                return Ok(stream);
            }
        }
    }
}

async fn serve(listener: TcpListener, upstream: Upstream) {
    loop {
        match listener.accept().await {
            Ok((client, _)) => {
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    if let Err(e) = relay(client, &upstream).await {
                        eprintln!("musemaid: proxy bridge: {e:#}");
                    }
                });
            }
            Err(e) => {
                eprintln!("musemaid: proxy bridge accept: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn relay(mut client: TcpStream, upstream: &Upstream) -> Result<()> {
    let target = timeout(HANDSHAKE_TIMEOUT, handshake(&mut client)).await.context("SOCKS5 handshake timed out")??;
    let tunnel = timeout(HANDSHAKE_TIMEOUT, upstream.connect(&target)).await;
    let mut tunnel = match tunnel.context("CONNECT timed out").and_then(|result| result) {
        Ok(tunnel) => tunnel,
        Err(e) => {
            let _ = reply(&mut client, GENERAL_FAILURE).await;
            return Err(e);
        }
    };
    reply(&mut client, 0).await?;
    // Resets are the normal end of a long-lived connection.
    let _ = tokio::io::copy_bidirectional(&mut client, &mut tunnel).await;
    Ok(())
}

async fn reply(client: &mut TcpStream, code: u8) -> std::io::Result<()> {
    client.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

/// Serve a no-auth SOCKS5 CONNECT request and return its `host:port`.
async fn handshake(client: &mut TcpStream) -> Result<String> {
    ensure!(client.read_u8().await? == 5, "not SOCKS5");
    let mut methods = vec![0; client.read_u8().await? as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0) {
        client.write_all(&[5, 0xff]).await?;
        bail!("client requires authentication");
    }
    client.write_all(&[5, 0]).await?;

    let mut request = [0; 4];
    client.read_exact(&mut request).await?;
    if request[1] != 1 {
        reply(client, COMMAND_NOT_SUPPORTED).await?;
        bail!("unsupported SOCKS5 command {}", request[1]);
    }
    let host = match request[3] {
        1 => Ipv4Addr::from(client.read_u32().await?).to_string(),
        3 => {
            let mut name = vec![0; client.read_u8().await? as usize];
            client.read_exact(&mut name).await?;
            let name = String::from_utf8(name)?;
            let valid = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
            ensure!(!name.is_empty() && name.bytes().all(valid), "invalid host name");
            name
        }
        4 => format!("[{}]", Ipv6Addr::from(client.read_u128().await?)),
        kind => {
            reply(client, ADDRESS_NOT_SUPPORTED).await?;
            bail!("unsupported SOCKS5 address type {kind}");
        }
    };
    Ok(format!("{host}:{}", client.read_u16().await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serve one CONNECT request with `response`, then echo.
    async fn proxy(response: &'static str) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            stream.write_all(response.as_bytes()).await.unwrap();
            let (mut read, mut write) = stream.split();
            let _ = tokio::io::copy(&mut read, &mut write).await;
            String::from_utf8(request).unwrap()
        });
        (addr, task)
    }

    async fn dial(egress: &Egress, address: &[u8]) -> (TcpStream, u8) {
        let bridge = egress.url.as_deref().unwrap().strip_prefix("socks5://").unwrap();
        let mut client = TcpStream::connect(bridge).await.unwrap();
        client.write_all(&[5, 1, 0]).await.unwrap();
        assert_eq!(client.read_u16().await.unwrap(), 0x0500);
        client.write_all(&[&[5, 1, 0], address].concat()).await.unwrap();
        let mut reply = [0; 10];
        client.read_exact(&mut reply).await.unwrap();
        (client, reply[1])
    }

    #[tokio::test]
    async fn bridges_connect_and_keeps_early_bytes() {
        let (addr, task) = proxy("HTTP/1.1 200 OK\r\nVia: x\r\n\r\nearly").await;
        let egress = Egress::open(Some(&format!("http://u:p%40@{addr}/"))).await.unwrap();
        let (mut client, code) = dial(&egress, b"\x03\x07example\x01\xbb").await;
        assert_eq!(code, 0);
        client.write_all(b"ping").await.unwrap();
        let mut received = [0; 9];
        client.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"earlyping");
        drop(client);
        let request = task.await.unwrap();
        assert!(request.starts_with("CONNECT example:443 HTTP/1.1\r\n"), "{request}");
        assert!(request.contains(&format!("Basic {}\r\n", BASE64_STANDARD.encode("u:p@"))), "{request}");
    }

    #[tokio::test]
    async fn refused_connect_is_reported() {
        let (addr, _task) = proxy("HTTP/1.1 403 Forbidden\r\n\r\n").await;
        let egress = Egress::open(Some(&format!("http://{addr}"))).await.unwrap();
        assert_eq!(dial(&egress, &[1, 1, 2, 3, 4, 1, 187]).await.1, GENERAL_FAILURE);
    }

    #[tokio::test]
    async fn socks5_is_passed_through_and_other_schemes_fail() {
        let egress = Egress::open(Some("socks5://a:1")).await.unwrap();
        assert_eq!(egress.url.as_deref(), Some("socks5://a:1"));
        assert!(Egress::open(Some("https://a:1")).await.is_err());
    }
}
