//! SOCKS5 server -> HTTP CONNECT bridge.
//!
//! grammers speaks SOCKS5 only; the Muse VM egress path is an HTTP
//! CONNECT proxy (`hatch-egress-proxy:3128`). This module listens on a
//! local SOCKS5 endpoint, and for each CONNECT request dials the
//! target through the upstream HTTP CONNECT proxy, then relays bytes
//! in both directions until either side closes.
//!
//! Scope / non-goals:
//! - SOCKS5 no-auth only (what grammers sends for a plain
//!   `socks5://127.0.0.1:port` proxy URL). Username/password SOCKS5
//!   auth is rejected with "no acceptable methods" rather than being
//!   silently ignored.
//! - CONNECT only; BIND / UDP ASSOCIATE get reply 0x07.
//! - IPv4, IPv6 and domain-name targets. Domain names are passed to
//!   the upstream proxy unresolved, so DNS happens on the egress side.
//! - Optional HTTP Basic `Proxy-Authorization` for the upstream.
//!   Verified 2026-12-17 that `hatch-egress-proxy:3128` accepts
//!   unauthenticated CONNECT to a Telegram DC address
//!   (149.154.167.50:443 -> `200 Connection Established`), but the
//!   environment's proxy URL carries credentials, so support them.
//!
//! Long-lived MTProto connections are the design case: relay uses
//! `tokio::io::copy_bidirectional`, which propagates half-closes, and
//! any bytes the upstream pipelined after its CONNECT response header
//! are forwarded to the client before relaying starts (dropping them
//! would corrupt the MTProto stream).

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::ProxyBridge;

/// Default timeout for the SOCKS5 handshake and for dialling /
/// negotiating with the upstream proxy. Relay itself has no timeout:
/// MTProto connections idle for long stretches by design.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

const SOCKS_VERSION: u8 = 0x05;
const AUTH_NO_AUTH: u8 = 0x00;
const AUTH_NO_ACCEPTABLE: u8 = 0xFF;
const CMD_CONNECT: u8 = 0x01;
const ATYP_IPV4: u8 = 0x01;
const ATYP_DOMAIN: u8 = 0x03;
const ATYP_IPV6: u8 = 0x04;

const REP_SUCCESS: u8 = 0x00;
const REP_GENERAL_FAILURE: u8 = 0x01;
const REP_COMMAND_NOT_SUPPORTED: u8 = 0x07;
const REP_ADDR_TYPE_NOT_SUPPORTED: u8 = 0x08;

/// Cap on the upstream CONNECT response header. Real proxies answer
/// with a status line and a handful of headers; anything larger is a
/// broken or hostile upstream.
const MAX_CONNECT_RESPONSE_HEADER: usize = 16 * 1024;

/// Upstream HTTP CONNECT proxy endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct UpstreamProxy {
    /// `host:port` (host may be a name, IPv4, or bracketed IPv6).
    pub addr: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl fmt::Debug for UpstreamProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamProxy")
            .field("addr", &self.addr)
            .field("username", &self.username.as_ref().map(|_| "<set>"))
            .field("password", &self.password.as_ref().map(|_| "<set>"))
            .finish()
    }
}

impl UpstreamProxy {
    pub fn new(addr: impl Into<String>) -> Self {
        Self { addr: addr.into(), username: None, password: None }
    }

    pub fn with_auth(
        addr: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            addr: addr.into(),
            username: Some(username.into()),
            password: Some(password.into()),
        }
    }

    /// Parse a proxy URL of the form
    /// `http://[user[:pass]@]host:port[/...]`, as found in the
    /// `http_proxy` / `https_proxy` environment variables. Only the
    /// authority is kept; scheme must be `http` (CONNECT proxies are
    /// spoken to in plain HTTP regardless of the target scheme).
    pub fn from_proxy_url(url: &str) -> io::Result<Self> {
        let rest = url
            .strip_prefix("http://")
            .ok_or_else(|| invalid("proxy URL must start with http://"))?;
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(invalid("proxy URL has no authority"));
        }
        let (auth, host_port) = match authority.rsplit_once('@') {
            Some((auth, host_port)) => (Some(auth), host_port),
            None => (None, authority),
        };
        if host_port.is_empty() {
            return Err(invalid("proxy URL has no host:port"));
        }
        let (username, password) = match auth {
            Some(auth) => match auth.split_once(':') {
                Some((u, p)) => (
                    Some(percent_decode(u)),
                    Some(percent_decode(p)),
                ),
                None => (Some(percent_decode(auth)), None),
            },
            None => (None, None),
        };
        Ok(Self { addr: host_port.to_string(), username, password })
    }

    /// First set of `https_proxy`, `http_proxy`, `all_proxy`
    /// (lowercase, then uppercase), if any parses.
    pub fn from_env() -> Option<Self> {
        for key in [
            "https_proxy",
            "http_proxy",
            "all_proxy",
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "ALL_PROXY",
        ] {
            if let Ok(url) = std::env::var(key) {
                if let Ok(proxy) = Self::from_proxy_url(url.trim()) {
                    return Some(proxy);
                }
            }
        }
        None
    }

    fn authorization_header(&self) -> Option<String> {
        let user = self.username.as_ref()?;
        let pass = self.password.as_deref().unwrap_or("");
        Some(format!(
            "Proxy-Authorization: Basic {}\r\n",
            base64_encode(format!("{user}:{pass}").as_bytes())
        ))
    }
}

/// A running bridge. Dropping the handle does not stop the listener;
/// call [`BridgeHandle::shutdown`] (or abort via the join handle).
pub struct BridgeHandle {
    local_addr: SocketAddr,
    task: JoinHandle<io::Result<()>>,
}

impl BridgeHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// SOCKS5 endpoint string for grammers, e.g. `127.0.0.1:11080`.
    pub fn socks5_endpoint(&self) -> String {
        self.local_addr.to_string()
    }

    pub fn shutdown(self) {
        self.task.abort();
    }

    pub async fn join(self) -> io::Result<()> {
        match self.task.await {
            Ok(result) => result,
            Err(e) if e.is_cancelled() => Ok(()),
            Err(e) => Err(io::Error::other(e)),
        }
    }
}

/// Bind `listen` (e.g. `127.0.0.1:0` for an ephemeral port) and serve
/// SOCKS5 -> HTTP CONNECT through `upstream` in a spawned task.
pub async fn start_bridge(
    listen: &str,
    upstream: UpstreamProxy,
) -> io::Result<BridgeHandle> {
    start_bridge_with_timeout(listen, upstream, DEFAULT_HANDSHAKE_TIMEOUT)
        .await
}

pub async fn start_bridge_with_timeout(
    listen: &str,
    upstream: UpstreamProxy,
    handshake_timeout: Duration,
) -> io::Result<BridgeHandle> {
    let listener = TcpListener::bind(listen).await?;
    let local_addr = listener.local_addr()?;
    let task = tokio::spawn(serve(listener, upstream, handshake_timeout));
    Ok(BridgeHandle { local_addr, task })
}

/// Start a bridge from the config-level [`ProxyBridge`] settings,
/// picking up upstream credentials from the proxy environment
/// variables when they point at the same upstream address.
pub async fn start_bridge_from_config(
    cfg: &ProxyBridge,
) -> io::Result<BridgeHandle> {
    let upstream = match UpstreamProxy::from_env() {
        Some(env) if env.addr == cfg.upstream_http_connect => env,
        _ => UpstreamProxy::new(cfg.upstream_http_connect.clone()),
    };
    start_bridge(&cfg.listen, upstream).await
}

/// Accept loop. Each connection is handled in its own task; a failed
/// connection never takes the listener down.
pub async fn serve(
    listener: TcpListener,
    upstream: UpstreamProxy,
    handshake_timeout: Duration,
) -> io::Result<()> {
    loop {
        let (client, _peer) = listener.accept().await?;
        let upstream = upstream.clone();
        tokio::spawn(async move {
            // Errors are per-connection (bad handshake, upstream
            // refusal, client vanishing). The SOCKS5 reply, where one
            // was still possible, has already been sent inside.
            let _ = handle_client(client, &upstream, handshake_timeout).await;
        });
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// A target as requested by the SOCKS5 client, rendered for the HTTP
/// CONNECT authority form (`host:port`, IPv6 bracketed).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    authority: String,
}

async fn handle_client(
    mut client: TcpStream,
    upstream: &UpstreamProxy,
    timeout: Duration,
) -> io::Result<()> {
    let target = match tokio::time::timeout(
        timeout,
        socks5_handshake(&mut client),
    )
    .await
    {
        Ok(Ok(target)) => target,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "socks5 handshake")),
    };

    let (mut remote, leftover) =
        match tokio::time::timeout(timeout, dial_upstream(upstream, &target))
            .await
        {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                let _ = write_reply(&mut client, REP_GENERAL_FAILURE).await;
                return Err(e);
            }
            Err(_) => {
                let _ = write_reply(&mut client, REP_GENERAL_FAILURE).await;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "upstream CONNECT",
                ));
            }
        };

    write_reply(&mut client, REP_SUCCESS).await?;
    if !leftover.is_empty() {
        client.write_all(&leftover).await?;
    }
    // Propagates half-closes in both directions; returns when both
    // directions are done.
    tokio::io::copy_bidirectional(&mut client, &mut remote).await?;
    Ok(())
}

/// Read the greeting + CONNECT request. On protocol errors where a
/// SOCKS5 reply is still meaningful, send it before returning Err.
async fn socks5_handshake(client: &mut TcpStream) -> io::Result<Target> {
    // Greeting: VER, NMETHODS, METHODS...
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != SOCKS_VERSION {
        return Err(invalid("not SOCKS5"));
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&AUTH_NO_AUTH) {
        client.write_all(&[SOCKS_VERSION, AUTH_NO_ACCEPTABLE]).await?;
        return Err(invalid("client does not offer no-auth"));
    }
    client.write_all(&[SOCKS_VERSION, AUTH_NO_AUTH]).await?;

    // Request: VER, CMD, RSV, ATYP, DST.ADDR, DST.PORT
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    if req[0] != SOCKS_VERSION {
        return Err(invalid("not SOCKS5 request"));
    }
    if req[1] != CMD_CONNECT {
        let _ = write_reply(client, REP_COMMAND_NOT_SUPPORTED).await;
        return Err(invalid("only CONNECT is supported"));
    }
    let host = match req[3] {
        ATYP_IPV4 => {
            let mut octets = [0u8; 4];
            client.read_exact(&mut octets).await?;
            std::net::Ipv4Addr::from(octets).to_string()
        }
        ATYP_IPV6 => {
            let mut octets = [0u8; 16];
            client.read_exact(&mut octets).await?;
            format!("[{}]", std::net::Ipv6Addr::from(octets))
        }
        ATYP_DOMAIN => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            client.read_exact(&mut name).await?;
            let name = String::from_utf8(name)
                .map_err(|_| invalid("domain target is not UTF-8"))?;
            if name.is_empty()
                || name.bytes().any(|b| b.is_ascii_whitespace() || b == b'/')
            {
                return Err(invalid("bad domain target"));
            }
            name
        }
        _ => {
            let _ = write_reply(client, REP_ADDR_TYPE_NOT_SUPPORTED).await;
            return Err(invalid("unsupported address type"));
        }
    };
    let mut port = [0u8; 2];
    client.read_exact(&mut port).await?;
    let port = u16::from_be_bytes(port);
    Ok(Target { authority: format!("{host}:{port}") })
}

async fn write_reply(client: &mut TcpStream, rep: u8) -> io::Result<()> {
    // VER, REP, RSV, ATYP=IPv4, BND.ADDR=0.0.0.0, BND.PORT=0.
    // grammers does not use the bound address for CONNECT.
    client
        .write_all(&[SOCKS_VERSION, rep, 0x00, ATYP_IPV4, 0, 0, 0, 0, 0, 0])
        .await
}

/// Dial the upstream proxy and negotiate CONNECT to `target`.
/// Returns the tunnel stream plus any bytes that arrived after the
/// response header (already part of the tunnelled stream).
async fn dial_upstream(
    upstream: &UpstreamProxy,
    target: &Target,
) -> io::Result<(TcpStream, Vec<u8>)> {
    let mut stream = TcpStream::connect(&upstream.addr).await?;
    let mut request = format!(
        "CONNECT {auth} HTTP/1.1\r\nHost: {auth}\r\nProxy-Connection: Keep-Alive\r\n",
        auth = target.authority
    );
    if let Some(header) = upstream.authorization_header() {
        request.push_str(&header);
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;

    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_CONNECT_RESPONSE_HEADER {
            return Err(invalid("upstream CONNECT response header too large"));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "upstream closed during CONNECT",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header = String::from_utf8_lossy(&buf[..header_end]);
    let status_line = header.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| invalid("malformed upstream CONNECT response"))?;
    if !(200..300).contains(&status) {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("upstream CONNECT refused: {status_line}"),
        ));
    }
    let leftover = buf.split_off(header_end);
    Ok((stream, leftover))
}

/// Index just past the blank line ending an HTTP header block.
/// Accepts CRLF (standard) and bare LF (some minimal proxies).
fn find_header_end(buf: &[u8]) -> Option<usize> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(pos + 4);
    }
    buf.windows(2).position(|w| w == b"\n\n").map(|pos| pos + 2)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
            match (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                (Some(hi), Some(lo)) => Some(hi * 16 + lo),
                _ => None,
            }
        } else {
            None
        };
        if let Some(byte) = decoded {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Standard base64 with padding; small enough not to warrant a crate.
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(TABLE[(b[0] >> 2) as usize] as char);
        out.push(TABLE[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b[2] & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// What the mock upstream saw, for assertions.
    #[derive(Default)]
    struct Captured {
        requests: Vec<String>,
    }

    /// Mock HTTP CONNECT proxy. Behaviour per accepted connection is
    /// chosen by `mode`:
    /// - `Echo`: answer 200, then echo tunnel bytes itself.
    /// - `Forward`: answer 200, dial the requested target, relay.
    /// - `Refuse`: answer 403 and close.
    /// - `Pipelined`: answer 200 with tunnel bytes in the same write,
    ///   then echo.
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Echo,
        Forward,
        Refuse,
        Pipelined,
    }

    async fn start_mock_upstream(
        mode: Mode,
    ) -> (String, Arc<Mutex<Captured>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let captured = Arc::new(Mutex::new(Captured::default()));
        let seen = captured.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let seen = seen.clone();
                tokio::spawn(async move {
                    // Read the CONNECT header.
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    let header_end = loop {
                        if let Some(pos) = find_header_end(&buf) {
                            break pos;
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let header =
                        String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    seen.lock().unwrap().requests.push(header.clone());
                    match mode {
                        Mode::Refuse => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
                                )
                                .await;
                        }
                        Mode::Echo => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 200 Connection Established\r\n\r\n",
                                )
                                .await;
                            echo(&mut stream).await;
                        }
                        Mode::Pipelined => {
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 200 Connection Established\r\n\r\nHELLO",
                                )
                                .await;
                            echo(&mut stream).await;
                        }
                        Mode::Forward => {
                            let authority = header
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("")
                                .to_string();
                            let Ok(mut target) =
                                TcpStream::connect(&authority).await
                            else {
                                let _ = stream
                                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n")
                                    .await;
                                return;
                            };
                            let _ = stream
                                .write_all(
                                    b"HTTP/1.1 200 Connection Established\r\n\r\n",
                                )
                                .await;
                            let _ = tokio::io::copy_bidirectional(
                                &mut stream,
                                &mut target,
                            )
                            .await;
                        }
                    }
                });
            }
        });
        (addr, captured)
    }

    async fn echo(stream: &mut TcpStream) {
        let mut buf = [0u8; 8192];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if stream.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    async fn start_echo_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move { echo(&mut stream).await });
            }
        });
        addr
    }

    /// Minimal SOCKS5 client: greeting + one request, returns the
    /// stream and the reply code.
    async fn socks5_connect(
        bridge_addr: SocketAddr,
        request_tail: &[u8],
    ) -> (TcpStream, u8) {
        let mut stream = TcpStream::connect(bridge_addr).await.unwrap();
        stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greeting = [0u8; 2];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [0x05, 0x00]);
        let mut req = vec![0x05, 0x01, 0x00];
        req.extend_from_slice(request_tail);
        stream.write_all(&req).await.unwrap();
        let mut reply = [0u8; 10];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[0], 0x05);
        (stream, reply[1])
    }

    fn ipv4_tail(addr: SocketAddr) -> Vec<u8> {
        let SocketAddr::V4(v4) = addr else { panic!("ipv4 expected") };
        let mut tail = vec![ATYP_IPV4];
        tail.extend_from_slice(&v4.ip().octets());
        tail.extend_from_slice(&v4.port().to_be_bytes());
        tail
    }

    #[tokio::test]
    async fn ipv4_connect_relays_through_mock_upstream_to_echo() {
        let echo_addr = start_echo_server().await;
        let (upstream, captured) = start_mock_upstream(Mode::Forward).await;
        let bridge = start_bridge("127.0.0.1:0", UpstreamProxy::new(upstream))
            .await
            .unwrap();

        let (mut client, rep) =
            socks5_connect(bridge.local_addr(), &ipv4_tail(echo_addr)).await;
        assert_eq!(rep, REP_SUCCESS);

        // Larger than one relay buffer, both directions.
        let payload: Vec<u8> =
            (0..128 * 1024u32).map(|i| (i % 251) as u8).collect();
        client.write_all(&payload).await.unwrap();
        let mut got = vec![0u8; payload.len()];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(got, payload);

        let requests = captured.lock().unwrap().requests.clone();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].starts_with(&format!("CONNECT {echo_addr} HTTP/1.1\r\n")),
            "unexpected CONNECT request: {:?}",
            requests[0]
        );
        bridge.shutdown();
    }

    #[tokio::test]
    async fn domain_target_passed_unresolved_to_upstream() {
        let (upstream, captured) = start_mock_upstream(Mode::Echo).await;
        let bridge = start_bridge("127.0.0.1:0", UpstreamProxy::new(upstream))
            .await
            .unwrap();

        let mut tail = vec![ATYP_DOMAIN, 11];
        tail.extend_from_slice(b"example.com");
        tail.extend_from_slice(&443u16.to_be_bytes());
        let (mut client, rep) =
            socks5_connect(bridge.local_addr(), &tail).await;
        assert_eq!(rep, REP_SUCCESS);
        client.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");

        let requests = captured.lock().unwrap().requests.clone();
        assert!(requests[0].starts_with("CONNECT example.com:443 HTTP/1.1\r\n"));
        bridge.shutdown();
    }

    #[tokio::test]
    async fn ipv6_target_bracketed_in_connect_authority() {
        let (upstream, captured) = start_mock_upstream(Mode::Echo).await;
        let bridge = start_bridge("127.0.0.1:0", UpstreamProxy::new(upstream))
            .await
            .unwrap();

        let mut tail = vec![ATYP_IPV6];
        tail.extend_from_slice(
            &"2001:db8::1".parse::<std::net::Ipv6Addr>().unwrap().octets(),
        );
        tail.extend_from_slice(&443u16.to_be_bytes());
        let (_client, rep) = socks5_connect(bridge.local_addr(), &tail).await;
        assert_eq!(rep, REP_SUCCESS);

        let requests = captured.lock().unwrap().requests.clone();
        assert!(
            requests[0].starts_with("CONNECT [2001:db8::1]:443 HTTP/1.1\r\n"),
            "unexpected: {:?}",
            requests[0]
        );
        bridge.shutdown();
    }

    #[tokio::test]
    async fn upstream_refusal_maps_to_general_failure() {
        let (upstream, _captured) = start_mock_upstream(Mode::Refuse).await;
        let bridge = start_bridge("127.0.0.1:0", UpstreamProxy::new(upstream))
            .await
            .unwrap();

        let echo_addr: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let (_client, rep) =
            socks5_connect(bridge.local_addr(), &ipv4_tail(echo_addr)).await;
        assert_eq!(rep, REP_GENERAL_FAILURE);
        bridge.shutdown();
    }

    #[tokio::test]
    async fn upstream_unreachable_maps_to_general_failure() {
        // Bind then drop to get a port nothing listens on.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = listener.local_addr().unwrap().to_string();
        drop(listener);
        let bridge = start_bridge("127.0.0.1:0", UpstreamProxy::new(dead))
            .await
            .unwrap();

        let echo_addr: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let (_client, rep) =
            socks5_connect(bridge.local_addr(), &ipv4_tail(echo_addr)).await;
        assert_eq!(rep, REP_GENERAL_FAILURE);
        bridge.shutdown();
    }

    #[tokio::test]
    async fn pipelined_tunnel_bytes_after_connect_header_are_kept() {
        let (upstream, _captured) =
            start_mock_upstream(Mode::Pipelined).await;
        let bridge = start_bridge("127.0.0.1:0", UpstreamProxy::new(upstream))
            .await
            .unwrap();

        let echo_addr: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let (mut client, rep) =
            socks5_connect(bridge.local_addr(), &ipv4_tail(echo_addr)).await;
        assert_eq!(rep, REP_SUCCESS);
        let mut got = [0u8; 5];
        client.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"HELLO");
        bridge.shutdown();
    }

    #[tokio::test]
    async fn half_close_still_receives_echo() {
        let echo_addr = start_echo_server().await;
        let (upstream, _captured) = start_mock_upstream(Mode::Forward).await;
        let bridge = start_bridge("127.0.0.1:0", UpstreamProxy::new(upstream))
            .await
            .unwrap();

        let (mut client, rep) =
            socks5_connect(bridge.local_addr(), &ipv4_tail(echo_addr)).await;
        assert_eq!(rep, REP_SUCCESS);
        client.write_all(b"bye").await.unwrap();
        client.shutdown().await.unwrap();
        let mut got = Vec::new();
        client.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"bye");
        bridge.shutdown();
    }

    #[tokio::test]
    async fn unsupported_command_and_auth_rejected() {
        let (upstream, _captured) = start_mock_upstream(Mode::Echo).await;
        let bridge = start_bridge("127.0.0.1:0", UpstreamProxy::new(upstream))
            .await
            .unwrap();

        // BIND (0x02) instead of CONNECT.
        let mut client = TcpStream::connect(bridge.local_addr()).await.unwrap();
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greeting = [0u8; 2];
        client.read_exact(&mut greeting).await.unwrap();
        client
            .write_all(&[0x05, 0x02, 0x00, ATYP_IPV4, 127, 0, 0, 1, 0, 80])
            .await
            .unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[1], REP_COMMAND_NOT_SUPPORTED);
        drop(client);

        // Only username/password auth offered -> 0xFF.
        let mut client = TcpStream::connect(bridge.local_addr()).await.unwrap();
        client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
        let mut greeting = [0u8; 2];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [0x05, AUTH_NO_ACCEPTABLE]);
        bridge.shutdown();
    }

    #[tokio::test]
    async fn upstream_basic_auth_header_sent() {
        let (upstream, captured) = start_mock_upstream(Mode::Echo).await;
        let bridge = start_bridge(
            "127.0.0.1:0",
            UpstreamProxy::with_auth(upstream, "user", "pass"),
        )
        .await
        .unwrap();

        let echo_addr: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let (_client, rep) =
            socks5_connect(bridge.local_addr(), &ipv4_tail(echo_addr)).await;
        assert_eq!(rep, REP_SUCCESS);
        let requests = captured.lock().unwrap().requests.clone();
        // base64("user:pass")
        assert!(
            requests[0].contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"),
            "unexpected: {:?}",
            requests[0]
        );
        bridge.shutdown();
    }

    #[test]
    fn proxy_url_parsing() {
        let p = UpstreamProxy::from_proxy_url("http://hatch-egress-proxy:3128")
            .unwrap();
        assert_eq!(p.addr, "hatch-egress-proxy:3128");
        assert_eq!(p.username, None);

        let p = UpstreamProxy::from_proxy_url(
            "http://user:p%40ss@proxy.example:8080/",
        )
        .unwrap();
        assert_eq!(p.addr, "proxy.example:8080");
        assert_eq!(p.username.as_deref(), Some("user"));
        assert_eq!(p.password.as_deref(), Some("p@ss"));
        // Credentials must not leak through Debug.
        assert!(!format!("{p:?}").contains("p@ss"));

        assert!(UpstreamProxy::from_proxy_url("socks5://127.0.0.1:1080").is_err());
        assert!(UpstreamProxy::from_proxy_url("http://").is_err());
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"user:pass"), "dXNlcjpwYXNz");
    }
}
