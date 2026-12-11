//! Minimal HTTP/HTTPS CONNECT proxy support for `HttpClient` and `iroh` relays.
//!
//! Reads standard `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY` environment variables
//! (never proxying loopback hosts) and establishes an HTTP `CONNECT` tunnel before
//! end-to-end TLS runs.

use super::net;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rustls::pki_types::ServerName;
use std::collections::BTreeMap;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

const MAX_CONNECT_HEADER_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProxySpec {
    pub(crate) raw_url: String,
    pub(crate) https: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) basic_auth: Option<String>,
}

pub(crate) enum ProxyStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for ProxyStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ProxyStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

pub(crate) fn for_target(https: bool, target_host: &str, target_port: u16) -> io::Result<Option<ProxySpec>> {
    let env = |k: &str| std::env::var(k).ok();
    for_target_with_env(https, target_host, target_port, env)
}

fn for_target_with_env(
    https: bool,
    target_host: &str,
    target_port: u16,
    env: impl Fn(&str) -> Option<String>,
) -> io::Result<Option<ProxySpec>> {
    if net::is_loopback_host(target_host) {
        return Ok(None);
    }
    if let Some(no_proxy) = env("NO_PROXY").or_else(|| env("no_proxy"))
        && matches_no_proxy(&no_proxy, target_host, target_port)
    {
        return Ok(None);
    }
    let vars: &[&str] =
        if https { &["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] } else { &["HTTP_PROXY", "http_proxy"] };
    for name in vars {
        if let Some(raw) = env(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
            let spec = parse_proxy_url(&raw).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid {name} URL (only http:// and https:// proxies are supported)"),
                )
            })?;
            return Ok(Some(spec));
        }
    }
    Ok(None)
}

pub(crate) fn parse_proxy_url(raw: &str) -> Option<ProxySpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return None;
    }
    let normalized = if trimmed.contains("://") { trimmed.to_string() } else { format!("http://{trimmed}") };
    let (https, rest) = if let Some(r) = normalized.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = normalized.strip_prefix("http://") {
        (false, r)
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, hp)) => (Some(u), hp),
        None => (None, authority),
    };
    let (host, port) = parse_host_port(hostport, if https { 443 } else { 80 })?;
    let basic_auth = userinfo.map(|u| {
        let (user, pass) = u.split_once(':').unwrap_or((u, ""));
        let mut raw_creds = percent_decode(user);
        raw_creds.push(b':');
        raw_creds.extend_from_slice(&percent_decode(pass));
        STANDARD.encode(raw_creds)
    });
    Some(ProxySpec { raw_url: normalized, https, host, port, basic_auth })
}

fn parse_host_port(hostport: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = hostport.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        let port = if after.is_empty() {
            default_port
        } else {
            after.strip_prefix(':')?.parse::<u16>().ok().filter(|&p| p != 0)?
        };
        return Some((host.to_string(), port));
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok().filter(|&p| p != 0)?),
        None => (hostport, default_port),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port))
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(s) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(s, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn matches_no_proxy(no_proxy: &str, target_host: &str, target_port: u16) -> bool {
    let target = target_host
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(target_host.trim())
        .trim_end_matches('.')
        .to_ascii_lowercase();
    for entry in no_proxy.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if entry == "*" {
            return true;
        }
        let (host_pat, port_pat) = if let Some(rest) = entry.strip_prefix('[') {
            match rest.split_once(']') {
                Some((h, after)) => (h, after.strip_prefix(':')),
                None => continue,
            }
        } else if entry.matches(':').count() == 1 {
            let (h, p) = entry.split_once(':').unwrap();
            (h, Some(p))
        } else {
            (entry, None)
        };
        if let Some(p) = port_pat
            && p.parse::<u16>().ok() != Some(target_port)
        {
            continue;
        }
        let pat = host_pat.trim_start_matches('.').trim_end_matches('.').to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if target == pat || target.ends_with(&format!(".{pat}")) {
            return true;
        }
    }
    false
}

pub(crate) async fn connect_tunnel(proxy: &ProxySpec, target_host: &str, target_port: u16) -> io::Result<ProxyStream> {
    let tcp = TcpStream::connect((proxy.host.as_str(), proxy.port))
        .await
        .map_err(|e| io::Error::new(e.kind(), format!("proxy connect {}:{}: {e}", proxy.host, proxy.port)))?;
    let _ = tcp.set_nodelay(true);
    let mut stream = if proxy.https {
        let mut cfg = net::tls_client_config(BTreeMap::new(), net::cloud_provider())?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let name = ServerName::try_from(proxy.host.clone())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid proxy TLS server name"))?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect(name, tcp)
            .await
            .map_err(|e| io::Error::other(format!("proxy TLS handshake {}:{}: {e}", proxy.host, proxy.port)))?;
        ProxyStream::Tls(Box::new(tls))
    } else {
        ProxyStream::Plain(tcp)
    };

    let authority = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = &proxy.basic_auth {
        req.push_str("Proxy-Authorization: Basic ");
        req.push_str(auth);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    // Read one byte at a time until CRLFCRLF so we never over-read the inner TLS stream.
    let mut resp = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !resp.ends_with(b"\r\n\r\n") {
        if resp.len() >= MAX_CONNECT_HEADER_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "proxy CONNECT response headers too large"));
        }
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "proxy closed connection during CONNECT"));
        }
        resp.push(byte[0]);
    }
    let header = std::str::from_utf8(&resp)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 proxy CONNECT response"))?;
    let status_line = header.lines().next().unwrap_or("");
    let code = status_line.split_whitespace().nth(1).and_then(|s| s.parse::<u16>().ok());
    if code != Some(200) {
        return Err(io::Error::other(format!(
            "proxy {}:{} rejected CONNECT to {authority}: {status_line}",
            proxy.host, proxy.port
        )));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_resolution_respects_scheme_no_proxy_and_loopback() {
        let env = |k: &str| match k {
            "HTTPS_PROXY" => Some("http://user%40x:p%3Ass@proxy.internal:8080".into()),
            "HTTP_PROXY" => Some("http://plain.internal:3128".into()),
            "NO_PROXY" => Some("localhost,.corp.local,skip.example.com:8443".into()),
            _ => None,
        };
        let p = for_target_with_env(true, "cloud.herdr.dev", 443, env).unwrap().unwrap();
        assert_eq!(p.host, "proxy.internal");
        assert_eq!(p.port, 8080);
        assert_eq!(p.basic_auth.as_deref(), Some(STANDARD.encode("user@x:p:ss").as_str()));

        assert!(for_target_with_env(true, "127.0.0.1", 443, env).unwrap().is_none());
        assert!(for_target_with_env(true, "::1", 443, env).unwrap().is_none());
        assert!(for_target_with_env(true, "localhost", 443, env).unwrap().is_none());
        assert!(for_target_with_env(true, "api.corp.local", 443, env).unwrap().is_none());
        assert!(for_target_with_env(true, "skip.example.com", 8443, env).unwrap().is_none());
        assert!(for_target_with_env(true, "skip.example.com", 443, env).unwrap().is_some());

        let bad_env = |k: &str| (k == "HTTPS_PROXY").then(|| "socks5://proxy.internal:1080".into());
        assert_eq!(
            for_target_with_env(true, "cloud.herdr.dev", 443, bad_env).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[tokio::test]
    async fn connect_tunnel_sends_connect_and_auth_and_preserves_inner_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                sock.read_exact(&mut b).await.unwrap();
                req.push(b[0]);
            }
            let text = String::from_utf8(req).unwrap();
            assert!(text.starts_with("CONNECT cloud.herdr.dev:443 HTTP/1.1\r\n"));
            assert!(text.contains(&format!("Proxy-Authorization: Basic {}\r\n", STANDARD.encode("u:p"))));
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nhello-tunnel").await.unwrap();
        });

        let spec = parse_proxy_url(&format!("http://u:p@127.0.0.1:{port}")).unwrap();
        let mut stream = connect_tunnel(&spec, "cloud.herdr.dev", 443).await.unwrap();
        let mut inner = [0u8; 12];
        stream.read_exact(&mut inner).await.unwrap();
        assert_eq!(&inner, b"hello-tunnel");
        server.await.unwrap();
    }
}
