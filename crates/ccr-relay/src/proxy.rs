//! The relay as a session's HTTPS proxy (`ccr_core::desktop_proxy`): what it does with a
//! `CONNECT` request.
//!
//! A `CONNECT` to `api.anthropic.com:443` is answered here, with the proxy's own certificate, and
//! the requests inside go the way the relay's other requests go. A `CONNECT` to any other host is
//! a tunnel: bytes are copied both ways and never read.
//! Either needs the relay's secret as the proxy password.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use ccr_core::desktop_proxy::{Files, PROXY_USER};
use ccr_core::relay_proto;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::graceful::Watcher;
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::{Fingerprint, State, fingerprint};

/// How long a client has to send its `CONNECT` request, and then its TLS greeting.
const HANDSHAKE_WITHIN: Duration = Duration::from_secs(15);

/// How long connecting to a tunnel's host may take.
const CONNECT_WITHIN: Duration = Duration::from_secs(20);

/// The longest `CONNECT` request read.
const MAX_HEAD: usize = 16 * 1024;

/// The proxy's certificate, read from its files when they change.
pub struct ProxyTls {
    files: Files,
    loaded: Mutex<Option<(Fingerprint, Arc<ServerConfig>)>>,
}

impl ProxyTls {
    pub fn new(files: Files) -> ProxyTls {
        ProxyTls {
            files,
            loaded: Mutex::new(None),
        }
    }

    /// The TLS setup for `api.anthropic.com`. Reads files, so only on a thread that may block.
    fn config(&self) -> Result<Arc<ServerConfig>> {
        let now = fingerprint(&self.files.cert).with_context(|| {
            format!(
                "the proxy's certificate {} is not there",
                self.files.cert.display()
            )
        })?;
        let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, config)) = loaded.as_ref()
            && *at == now
        {
            return Ok(config.clone());
        }
        let config = Arc::new(load(&self.files.cert, &self.files.key)?);
        *loaded = Some((now, config.clone()));
        Ok(config)
    }
}

fn load(cert: &Path, key: &Path) -> Result<ServerConfig> {
    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| anyhow::anyhow!("reading {}: {e}", cert.display()))?;
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| anyhow::anyhow!("reading {}: {e}", key.display()))?;
    let mut config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .context("setting up TLS")?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("the proxy's certificate and key do not fit")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Whether the connection starts with a `CONNECT` request. Reads nothing off the connection.
pub(crate) async fn is_connect(stream: &TcpStream) -> bool {
    const WORD: &[u8] = b"CONNECT ";
    let mut buf = [0u8; 8];
    let peeked = tokio::time::timeout(HANDSHAKE_WITHIN, async {
        loop {
            match stream.peek(&mut buf).await {
                Ok(0) | Err(_) => return 0,
                // Fewer bytes that already differ settle it; fewer that match so far do not.
                Ok(n) if n >= WORD.len() || buf[..n] != WORD[..n] => return n,
                Ok(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .unwrap_or(0);
    peeked >= WORD.len() && buf == *WORD
}

/// A `CONNECT` request's target and its `Proxy-Authorization` header.
struct Head {
    target: String,
    authorization: Option<String>,
}

/// Read the request up to its empty line. `None` when it is not a whole `CONNECT` request, is
/// too long, or bytes follow it: a client waits for the answer before it sends more.
async fn read_head(stream: &mut TcpStream) -> Option<Head> {
    let mut head = Vec::with_capacity(512);
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).await.ok().filter(|n| *n > 0)?;
        head.extend_from_slice(&buf[..n]);
        if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            if end + 4 != head.len() {
                return None;
            }
            break;
        }
        if head.len() > MAX_HEAD {
            return None;
        }
    }
    let text = std::str::from_utf8(&head).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target, version) = (first.next()?, first.next()?, first.next()?);
    if method != "CONNECT" || !version.starts_with("HTTP/1.") || first.next().is_some() {
        return None;
    }
    let mut authorization = None;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("proxy-authorization")
        {
            // Two of them is not a request the relay answers.
            if authorization.is_some() {
                return None;
            }
            authorization = Some(value.trim().to_string());
        }
    }
    Some(Head {
        target: target.to_string(),
        authorization,
    })
}

async fn answer(stream: &mut TcpStream, status: &str, extra: &str) {
    let text = format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\n\r\n");
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Serve one connection that starts with `CONNECT`.
pub(crate) async fn serve_connect(mut stream: TcpStream, state: Arc<State>, watcher: Watcher) {
    let Some(tls) = state.proxy.clone() else {
        return answer(&mut stream, "404 Not Found", "").await;
    };
    // A client that was not asked for the password yet (git, Claude Code) sends its CONNECT
    // again with it once the proxy asks, and may do so on the same connection.
    let mut asked = 0;
    let head = loop {
        let Ok(Some(head)) = tokio::time::timeout(HANDSHAKE_WITHIN, read_head(&mut stream)).await
        else {
            return answer(&mut stream, "400 Bad Request", "").await;
        };
        if relay_proto::proxy_authorized(head.authorization.as_deref(), PROXY_USER, &state.cfg) {
            break head;
        }
        asked += 1;
        let text = "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"cc-rotate\"\r\nContent-Length: 0\r\n\r\n";
        if asked > 2 || stream.write_all(text.as_bytes()).await.is_err() {
            let _ = stream.shutdown().await;
            return;
        }
    };
    let Some((host, port)) = relay_proto::connect_target(&head.target) else {
        return answer(&mut stream, "400 Bad Request", "").await;
    };
    state.touch();
    if !relay_proto::intercepts(host, port) {
        return tunnel(stream, host, port).await;
    }

    let config = match tokio::task::spawn_blocking(move || tls.config()).await {
        Ok(Ok(config)) => config,
        Ok(Err(e)) => {
            state.events.log(&format!("proxy: {e:#}"));
            return answer(&mut stream, "502 Bad Gateway", "").await;
        }
        Err(_) => return answer(&mut stream, "502 Bad Gateway", "").await,
    };
    if stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    let stream = match tokio::time::timeout(HANDSHAKE_WITHIN, acceptor.accept(stream)).await {
        Ok(Ok(stream)) => stream,
        // A session that does not trust the proxy's authority ends here.
        Ok(Err(_)) => {
            state.events.log("proxy: a TLS handshake failed");
            return;
        }
        Err(_) => return,
    };
    let service = crate::service(state, true);
    let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    builder.http1().timer(TokioTimer::new());
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
    let _ = watcher.watch(connection).await;
}

/// Copy bytes between the session and `host:port` until either side closes.
async fn tunnel(mut stream: TcpStream, host: &str, port: u16) {
    let upstream = tokio::time::timeout(CONNECT_WITHIN, TcpStream::connect((host, port))).await;
    let Ok(Ok(mut upstream)) = upstream else {
        return answer(&mut stream, "502 Bad Gateway", "").await;
    };
    let _ = upstream.set_nodelay(true);
    if stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
}
