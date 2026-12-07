//! Loopback TCP fallback for Unix environments that block `AF_UNIX` sockets.
//!
//! Each listener binds `127.0.0.1:0`, writes a `0600` endpoint record at the
//! normal socket path containing the port and a fresh 256-bit secret, and
//! authenticates every connection with a mutual HMAC-SHA256 challenge-response
//! before any RPC or holder frame flows.

use aws_lc_rs::hmac;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Semaphore, mpsc};

const ENDPOINT_PREFIX: &str = "hc-tcp1 ";
const MAX_ENDPOINT_BYTES: usize = 128;
const HANDSHAKE_MAGIC: [u8; 4] = *b"HCT1";
const SERVER_TAG: &[u8] = b"herdr-local-tcp/1 server\0";
const CLIENT_TAG: &[u8; 25] = b"herdr-local-tcp/1 client\0";
const SERVER_OK: u8 = b'O';
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const ASYNC_MAX_HANDSHAKES: usize = 64;
const ASYNC_ACCEPT_QUEUE: usize = 64;
const SYNC_MAX_HANDSHAKES: usize = 16;
const SYNC_ACCEPT_QUEUE: usize = 32;

pub(super) fn force_tcp() -> bool {
    std::env::var_os("HC_TRANSPORT").is_some_and(|v| v == "tcp")
}

pub(super) fn should_fallback(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(libc::EPERM | libc::EACCES | libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT))
}

pub(super) fn is_tcp_endpoint(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "refusing symlink endpoint"))
        }
        Ok(meta) => Ok(meta.is_file()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn fill_random(buf: &mut [u8]) -> io::Result<()> {
    aws_lc_rs::rand::fill(buf).map_err(|_| io::Error::other("system CSPRNG unavailable"))
}

fn compute_mac(key: &hmac::Key, tag: &[u8], nc: &[u8; 16], ns: &[u8; 16]) -> hmac::Tag {
    let mut ctx = hmac::Context::with_key(key);
    ctx.update(tag);
    ctx.update(nc);
    ctx.update(ns);
    ctx.sign()
}

fn verify_mac(key: &hmac::Key, tag: &[u8], nc: &[u8; 16], ns: &[u8; 16], mac: &[u8; 32]) -> bool {
    let mut msg = Vec::with_capacity(tag.len() + 32);
    msg.extend_from_slice(tag);
    msg.extend_from_slice(nc);
    msg.extend_from_slice(ns);
    hmac::verify(key, &msg, mac).is_ok()
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (dst, pair) in out.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        let s = std::str::from_utf8(pair).ok()?;
        *dst = u8::from_str_radix(s, 16).ok()?;
    }
    Some(out)
}

fn validate_parent_dir(path: &Path) -> io::Result<&Path> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let meta = std::fs::symlink_metadata(parent)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "endpoint parent must be a real directory"));
    }
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "endpoint parent is not owned by current user"));
    }
    if meta.mode() & 0o002 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "refusing world-writable endpoint directory"));
    }
    Ok(parent)
}

fn publish_exclusive(tmp: &Path, path: &Path) -> io::Result<()> {
    match super::rename_noreplace(tmp, path) {
        Ok(()) => Ok(()),
        #[cfg(not(target_os = "macos"))]
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EPERM | libc::EINVAL)) => {
            // Some sandboxes/filesystems disallow renameat2; link() still fails with EEXIST if taken.
            std::fs::hard_link(tmp, path)?;
            if let Err(unlink_err) = std::fs::remove_file(tmp) {
                let _ = std::fs::remove_file(path);
                return Err(unlink_err);
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn write_endpoint(path: &Path, port: u16, secret: &[u8; 32], replace: bool) -> io::Result<()> {
    if port == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "loopback port must be nonzero"));
    }
    let parent = validate_parent_dir(path)?;
    let mut suffix = [0u8; 8];
    fill_random(&mut suffix)?;
    let tmp = parent.join(format!(".hc-ep.{}.{}", std::process::id(), encode_hex(&suffix)));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let write_res = (|| -> io::Result<()> {
        if file.metadata()?.mode() & 0o7777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let line = format!("{ENDPOINT_PREFIX}{port} {}\n", encode_hex(secret));
        file.write_all(line.as_bytes())?;
        file.flush()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    let publish = if replace {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || meta.is_dir() {
                    Err(io::Error::new(io::ErrorKind::InvalidInput, "refusing to replace symlink or directory"))
                } else if meta.uid() != unsafe { libc::geteuid() } {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, "refusing to replace foreign endpoint"))
                } else {
                    std::fs::rename(&tmp, path)
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => std::fs::rename(&tmp, path),
            Err(err) => Err(err),
        }
    } else {
        publish_exclusive(&tmp, path)
    };
    if let Err(err) = publish {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn read_endpoint(path: &Path) -> io::Result<(u16, [u8; 32])> {
    let _ = validate_parent_dir(path)?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let meta = file.metadata()?;
    let euid = unsafe { libc::geteuid() };
    if !meta.is_file() || meta.uid() != euid || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "endpoint file failed ownership/mode check"));
    }
    if meta.len() > MAX_ENDPOINT_BYTES as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "endpoint file too large"));
    }
    let mut buf = [0u8; MAX_ENDPOINT_BYTES + 1];
    let mut n = 0;
    loop {
        match file.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => {
                n += k;
                if n > MAX_ENDPOINT_BYTES {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "endpoint file too large"));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    let text = std::str::from_utf8(&buf[..n]).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8"))?;
    let line = text.strip_suffix('\n').unwrap_or(text);
    let rest = line
        .strip_prefix(ENDPOINT_PREFIX)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unrecognized endpoint record"))?;
    let (port_s, hex) =
        rest.split_once(' ').ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed endpoint record"))?;
    let port: u16 = port_s
        .parse()
        .ok()
        .filter(|&p| p != 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid endpoint port"))?;
    let secret = decode_hex_32(hex).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid secret"))?;
    Ok((port, secret))
}

fn remaining_timeout(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "loopback handshake timed out"))
}

fn set_deadlines(stream: &TcpStream, deadline: Instant) -> io::Result<()> {
    let rem = remaining_timeout(deadline)?;
    stream.set_read_timeout(Some(rem))?;
    stream.set_write_timeout(Some(rem))?;
    Ok(())
}

fn clear_deadlines(stream: &TcpStream) -> io::Result<()> {
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    Ok(())
}

fn client_handshake(stream: &mut TcpStream, secret: &[u8; 32], deadline: Instant) -> io::Result<()> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let mut nc = [0u8; 16];
    fill_random(&mut nc)?;

    set_deadlines(stream, deadline)?;
    let mut hello = [0u8; 20];
    hello[..4].copy_from_slice(&HANDSHAKE_MAGIC);
    hello[4..].copy_from_slice(&nc);
    stream.write_all(&hello)?;

    set_deadlines(stream, deadline)?;
    let mut reply = [0u8; 48];
    stream.read_exact(&mut reply)?;
    let ns: [u8; 16] = reply[..16].try_into().unwrap();
    let mac_s: [u8; 32] = reply[16..].try_into().unwrap();
    if !verify_mac(&key, SERVER_TAG, &nc, &ns, &mac_s) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "loopback server authentication failed"));
    }

    set_deadlines(stream, deadline)?;
    let mac_c = compute_mac(&key, CLIENT_TAG, &nc, &ns);
    stream.write_all(mac_c.as_ref())?;

    set_deadlines(stream, deadline)?;
    let mut ok = [0u8; 1];
    stream.read_exact(&mut ok)?;
    if ok[0] != SERVER_OK {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "loopback server rejected handshake"));
    }
    clear_deadlines(stream)?;
    Ok(())
}

fn server_handshake_sync(stream: &mut TcpStream, secret: &[u8; 32], deadline: Instant) -> io::Result<()> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);

    set_deadlines(stream, deadline)?;
    let mut hello = [0u8; 20];
    stream.read_exact(&mut hello)?;
    if hello[..4] != HANDSHAKE_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad loopback handshake magic"));
    }
    let nc: [u8; 16] = hello[4..].try_into().unwrap();
    let mut ns = [0u8; 16];
    fill_random(&mut ns)?;

    set_deadlines(stream, deadline)?;
    let mac_s = compute_mac(&key, SERVER_TAG, &nc, &ns);
    let mut reply = [0u8; 48];
    reply[..16].copy_from_slice(&ns);
    reply[16..].copy_from_slice(mac_s.as_ref());
    stream.write_all(&reply)?;

    set_deadlines(stream, deadline)?;
    let mut mac_c = [0u8; 32];
    stream.read_exact(&mut mac_c)?;
    if !verify_mac(&key, CLIENT_TAG, &nc, &ns, &mac_c) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "loopback client authentication failed"));
    }

    set_deadlines(stream, deadline)?;
    stream.write_all(&[SERVER_OK])?;
    clear_deadlines(stream)?;
    Ok(())
}

async fn server_handshake_async(stream: &mut tokio::net::TcpStream, secret: &[u8; 32]) -> io::Result<()> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let mut hello = [0u8; 20];
    stream.read_exact(&mut hello).await?;
    if hello[..4] != HANDSHAKE_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad loopback handshake magic"));
    }
    let nc: [u8; 16] = hello[4..].try_into().unwrap();
    let mut ns = [0u8; 16];
    fill_random(&mut ns)?;

    let mac_s = compute_mac(&key, SERVER_TAG, &nc, &ns);
    let mut reply = [0u8; 48];
    reply[..16].copy_from_slice(&ns);
    reply[16..].copy_from_slice(mac_s.as_ref());
    stream.write_all(&reply).await?;

    let mut mac_c = [0u8; 32];
    stream.read_exact(&mut mac_c).await?;
    if !verify_mac(&key, CLIENT_TAG, &nc, &ns, &mac_c) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "loopback client authentication failed"));
    }
    stream.write_all(&[SERVER_OK]).await?;
    Ok(())
}

pub(super) fn connect(path: &Path) -> io::Result<TcpStream> {
    let (port, secret) = read_endpoint(path)?;
    let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut stream = TcpStream::connect_timeout(&addr, remaining_timeout(deadline)?)?;
    let _ = stream.set_nodelay(true);
    client_handshake(&mut stream, &secret, deadline)?;
    Ok(stream)
}

pub(super) struct BoundTcp {
    listener: TcpListener,
    secret: [u8; 32],
}

pub(super) fn bind(path: &Path, replace: bool) -> io::Result<BoundTcp> {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let mut secret = [0u8; 32];
    fill_random(&mut secret)?;
    write_endpoint(path, port, &secret, replace)?;
    Ok(BoundTcp { listener, secret })
}

pub(super) struct AsyncTcpListener {
    rx: mpsc::Receiver<(OwnedReadHalf, OwnedWriteHalf)>,
    task: tokio::task::JoinHandle<()>,
}

impl AsyncTcpListener {
    pub(super) fn serve(bound: BoundTcp) -> io::Result<Self> {
        bound.listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(bound.listener)?;
        let secret = bound.secret;
        let (tx, rx) = mpsc::channel(ASYNC_ACCEPT_QUEUE);
        let permits = Arc::new(Semaphore::new(ASYNC_MAX_HANDSHAKES));
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("core: loopback accept failed: {err}");
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                };
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = stream.set_nodelay(true);
                    if let Ok(Ok(())) =
                        tokio::time::timeout(HANDSHAKE_TIMEOUT, server_handshake_async(&mut stream, &secret)).await
                    {
                        let _ = tx.send(stream.into_split()).await;
                    }
                });
            }
        });
        Ok(Self { rx, task })
    }

    pub(super) async fn accept(&mut self) -> io::Result<(OwnedReadHalf, OwnedWriteHalf)> {
        self.rx.recv().await.ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "loopback listener task stopped"))
    }
}

impl Drop for AsyncTcpListener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Blocking loopback listener for holders: runs bounded-concurrency handshakes
/// off the accept loop so slow or unauthenticated peers never stall or kill it.
#[derive(Debug)]
pub(super) struct SyncTcpListener {
    rx: std::sync::mpsc::Receiver<TcpStream>,
}

impl SyncTcpListener {
    pub(super) fn bind(path: &Path) -> io::Result<Self> {
        let bound = bind(path, false)?;
        let (tx, rx) = std::sync::mpsc::sync_channel(SYNC_ACCEPT_QUEUE);
        let inflight = Arc::new(AtomicUsize::new(0));
        let secret = bound.secret;
        let listener = bound.listener;
        std::thread::spawn(move || {
            for accepted in listener.incoming() {
                let mut stream = match accepted {
                    Ok(stream) => stream,
                    Err(err) => {
                        eprintln!("holder: loopback accept failed: {err}");
                        std::thread::sleep(Duration::from_millis(25));
                        continue;
                    }
                };
                if inflight
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < SYNC_MAX_HANDSHAKES).then_some(n + 1))
                    .is_err()
                {
                    drop(stream);
                    continue;
                }
                let inflight = inflight.clone();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    struct Guard(Arc<AtomicUsize>);
                    impl Drop for Guard {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    let _guard = Guard(inflight);
                    let _ = stream.set_nodelay(true);
                    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
                    if server_handshake_sync(&mut stream, &secret, deadline).is_ok() {
                        let _ = tx.send(stream);
                    }
                });
            }
        });
        Ok(Self { rx })
    }

    pub(super) fn accept(&self) -> io::Result<TcpStream> {
        self.rx.recv().map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "loopback listener closed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_dir(name: &str) -> PathBuf {
        let dir = crate::test_tmp().join(format!("hc-tcp-{name}-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn loopback_endpoint_roundtrip_and_mode() {
        let dir = test_dir("roundtrip");
        let path = dir.join("holder.sock");
        let listener = SyncTcpListener::bind(&path).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o777, 0o600);

        let server = std::thread::spawn(move || {
            let mut s = listener.accept().unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"ping");
            s.write_all(b"pong").unwrap();
        });

        let mut client = connect(&path).unwrap();
        client.write_all(b"ping").unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"pong");
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn holder_bind_refuses_existing_endpoint_file() {
        let dir = test_dir("exclusive");
        let path = dir.join("holder.sock");
        let _first = SyncTcpListener::bind(&path).unwrap();
        let err = SyncTcpListener::bind(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn client_rejects_impostor_on_reused_port_without_leaking_secret() {
        let dir = test_dir("impostor");
        let path = dir.join("core.sock");
        let impostor = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = impostor.local_addr().unwrap().port();
        let secret = [0x42u8; 32];
        write_endpoint(&path, port, &secret, true).unwrap();

        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let fake = std::thread::spawn(move || {
            let (mut s, _) = impostor.accept().unwrap();
            let mut hello = [0u8; 20];
            s.read_exact(&mut hello).unwrap();
            // Send bogus server nonce + bogus MAC.
            let _ = s.write_all(&[0x99u8; 48]);
            // Verify client does not send anything further (no secret/MAC leak).
            let mut extra = [0u8; 1];
            let extra_read = s.read(&mut extra).unwrap_or(0);
            seen_tx.send((hello, extra_read)).unwrap();
        });

        let err = connect(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let (hello, extra_read) = seen_rx.recv().unwrap();
        assert_eq!(&hello[..4], &HANDSHAKE_MAGIC);
        assert_eq!(extra_read, 0);
        fake.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn server_ignores_unauthenticated_and_stalled_peers_and_serves_valid_client() {
        let dir = test_dir("dos");
        let path = dir.join("holder.sock");
        let listener = SyncTcpListener::bind(&path).unwrap();
        let (port, _) = read_endpoint(&path).unwrap();
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));

        // 1) Stalled peer that never sends a byte.
        let _stalled = TcpStream::connect(addr).unwrap();
        // 2) Bad magic peer.
        let mut bogus = TcpStream::connect(addr).unwrap();
        let _ = bogus.write_all(b"GET / HTTP/1.1\r\n\r\n  ");

        // Valid client must still connect immediately without being blocked by the stalled peer.
        let server = std::thread::spawn(move || {
            let mut s = listener.accept().unwrap();
            s.write_all(b"ok").unwrap();
        });
        let mut client = connect(&path).unwrap();
        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ok");
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn endpoint_refuses_symlinks_and_loose_permissions() {
        let dir = test_dir("perms");
        let target = dir.join("real.sock");
        write_endpoint(&target, 12345, &[0x11; 32], true).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(read_endpoint(&target).unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        let link = dir.join("link.sock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(is_tcp_endpoint(&link).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn async_listener_serves_authenticated_client_despite_stalled_peer() {
        let dir = test_dir("async");
        let path = dir.join("core.sock");
        let bound = bind(&path, true).unwrap();
        let (port, _) = read_endpoint(&path).unwrap();
        let mut listener = AsyncTcpListener::serve(bound).unwrap();

        let _stalled = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut bad = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let _ = bad.write_all(&[0u8; 20]).await;

        let path_clone = path.clone();
        let client_task = tokio::task::spawn_blocking(move || {
            let mut client = connect(&path_clone).unwrap();
            client.write_all(b"hi").unwrap();
            let mut out = [0u8; 2];
            client.read_exact(&mut out).unwrap();
            out
        });

        let (mut r, mut w) = tokio::time::timeout(Duration::from_secs(2), listener.accept()).await.unwrap().unwrap();
        let mut msg = [0u8; 2];
        r.read_exact(&mut msg).await.unwrap();
        assert_eq!(&msg, b"hi");
        w.write_all(b"ok").await.unwrap();
        assert_eq!(&client_task.await.unwrap(), b"ok");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
