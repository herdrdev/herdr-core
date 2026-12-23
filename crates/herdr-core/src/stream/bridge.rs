use super::*;
use crate::{
    api::{CoreInfo, StreamCheck, StreamOpen},
    exec,
    network::Peer,
    platform, rpc,
    runtime::Core,
};
use iroh::endpoint::{RecvStream, SendStream};
use serde_json::json;
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex},
};
use tokio::net::TcpStream;
use tokio::time::timeout;

static ACTIVE: Mutex<Vec<(iroh::EndpointId, bool)>> = Mutex::new(Vec::new());

struct Slot((iroh::EndpointId, bool));
impl Slot {
    fn take(peer: iroh::EndpointId, outgoing: bool) -> Result<Self, RpcError> {
        let id = (peer, outgoing);
        let mut active = ACTIVE.lock().unwrap();
        if active.len() >= 128 || active.iter().filter(|p| **p == id).count() >= 32 {
            return Err(unavailable("too many active streams"));
        }
        active.push(id);
        Ok(Self(id))
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        let mut active = ACTIVE.lock().unwrap();
        let index = active.iter().position(|p| *p == self.0).unwrap();
        active.swap_remove(index);
    }
}

fn unavailable(error: impl std::fmt::Display) -> RpcError {
    RpcError::new("unavailable", error.to_string(), "")
}

fn validate(p: &StreamOpen) -> Result<(), RpcError> {
    match p.kind.as_str() {
        "tcp" if p.port.is_some() && p.argv.is_none() && p.line.is_none() && p.cwd.is_none() => Ok(()),
        "exec"
            if p.port.is_none()
                && matches!((&p.argv, &p.line), (Some(_), None) | (None, Some(_)))
                && p.argv.as_ref().is_none_or(|a| !a.is_empty()) =>
        {
            Ok(())
        }
        _ => Err(RpcError::invalid_params("give tcp with port or exec with argv or line")),
    }
}

struct Open {
    _slot: Slot,
    tx: SendStream,
    rx: BufReader<RecvStream>,
    exec: bool,
}

async fn open(peer: &Peer, p: StreamOpen) -> Result<Open, RpcError> {
    validate(&p)?;
    let session = peer.session.as_deref().ok_or_else(|| unavailable("missing stream session"))?;
    if !peer.trusted() || p.session.as_deref().is_some_and(|s| s != session) {
        return Err(unavailable("stream session changed"));
    }
    let slot = Slot::take(peer.remote_id(), true)?;
    let mut request = serde_json::to_value(&p).map_err(unavailable)?;
    request.as_object_mut().unwrap().retain(|k, v| k != "on" && !v.is_null());
    request["stream"] = 1.into();
    request["session"] = session.into();
    let (mut tx, rx) = peer.conn.open_bi().await.map_err(unavailable)?;
    let _ = tx.set_priority(-1);
    line(&mut tx, &request).await.map_err(unavailable)?;
    let mut rx = BufReader::new(rx);
    let reply = header(&mut rx, SETUP).await.map_err(unavailable)?;
    if let Some(e) = reply.get("error") {
        return Err(RpcError::from_json(e));
    }
    if reply["ok"] != true {
        return Err(unavailable("remote stream rejected"));
    }
    Ok(Open { _slot: slot, tx, rx, exec: p.kind == "exec" })
}

pub(crate) async fn local(
    core: &Arc<Core>,
    request: Value,
    mut read: BufReader<platform::AsyncRead>,
    mut write: platform::AsyncWrite,
) -> io::Result<()> {
    let reply = |result| rpc::response(request["id"].clone(), result);
    let setup = async {
        if request.get("id").is_none() || request.to_string().len() >= LINE {
            return Err(RpcError::invalid_request("invalid stream request"));
        }
        if request["method"] == "stream.check" {
            let p: StreamCheck = rpc::parse_params(request["params"].clone())?;
            let peer = crate::remote::stream_peer(core, &p.on).await?;
            return Ok((peer, None));
        }
        let p: StreamOpen = rpc::parse_params(request["params"].clone())?;
        let peer = crate::remote::stream_peer(core, &p.on).await?;
        let opened = tokio::select! {
            biased;
            () = peer.closed() => return Err(unavailable("stream session ended")),
            opened = open(&peer,p) => opened?,
        };
        Ok((peer, Some(opened)))
    };
    let result = tokio::select! {
        biased;
        _ = eof(&mut read) => return Ok(()),
        () = exec::stopping(core) => return Ok(()),
        r = timeout(SETUP, setup) => r.unwrap_or_else(|_| Err(unavailable("stream setup timed out"))),
    };
    let (peer, opened) = match result {
        Ok(v) => v,
        Err(e) => return line(&mut write, &reply(Err(e))).await,
    };
    let run = async {
        let Some(mut opened) = opened else {
            line(&mut write, &reply(Ok(json!({"ready":true,"session":peer.session})))).await?;
            let _ = eof(&mut read).await;
            return Ok(());
        };
        line(&mut write, &reply(Ok(json!({"ready":true})))).await?;
        let result = async {
            bridge(&mut read, &mut write, &mut opened).await?;
            let _ = opened.tx.finish();
            if !opened.exec {
                drain_tcp(&mut opened.rx).await?;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = opened.tx.reset(1u32.into());
        }
        result
    };
    tokio::select! {
        biased;
        () = peer.closed() => Ok(()),
        () = exec::stopping(core) => Ok(()),
        r = run => r,
    }
}

// Dropping the receive half sends STOP_SENDING. Allow final TCP writes to
// reach the service, but don't let a missing FIN hold the slot indefinitely.
async fn drain_tcp(read: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
    let mut byte = [0];
    if timeout(Duration::from_secs(5), read.read(&mut byte)).await?? != 0 {
        return Err(io::Error::other("data after EOF"));
    }
    Ok(())
}

async fn relay<'a, R: AsyncRead + Unpin>(
    read: &'a mut R,
    write: &mut (impl AsyncWrite + Unpin),
    exec: bool,
) -> io::Result<&'a mut R> {
    loop {
        let (channel, kind, bytes) = match frame(read, exec).await? {
            Frame::Data(channel, data) => (channel, wire::DATA, data),
            Frame::Eof => (1, wire::CLOSE, Vec::new()),
            Frame::Exit(_, payload) => (0, wire::CLOSE, payload),
        };
        write.write_all(&wire::encode(channel, kind, &bytes)).await?;
        if kind == wire::CLOSE {
            return Ok(read);
        }
    }
}

fn remote_stopped(e: &io::Error) -> bool {
    matches!(
        e.get_ref().and_then(|source| source.downcast_ref::<iroh::endpoint::WriteError>()),
        Some(iroh::endpoint::WriteError::Stopped(_))
    )
}

async fn bridge(
    read: &mut BufReader<platform::AsyncRead>,
    write: &mut platform::AsyncWrite,
    opened: &mut Open,
) -> io::Result<()> {
    let upload = relay(read, &mut opened.tx, false);
    let download = relay(&mut opened.rx, write, opened.exec);
    tokio::pin!(upload, download);
    tokio::select! {
        biased;
        result = &mut download => {
            let remote = result?;
            if !opened.exec {
                tokio::select! {
                    biased;
                    r = upload => { r?; }
                    r = eof(remote) => return r,
                }
            }
        }
        result = &mut upload => {
            // Only QUIC STOP_SENDING can precede a successful early exit.
            if opened.exec && result.as_ref().is_err_and(remote_stopped) {
                download.await?;
            } else {
                let local = result?;
                tokio::select! {
                    r = eof(local) => return r,
                    r = download => { r?; }
                }
            }
        }
    }
    Ok(())
}

pub(super) async fn connect(port: u16) -> Result<TcpStream, RpcError> {
    use io::ErrorKind::*;
    let first = match TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
        Ok(s) => return Ok(s),
        Err(e)
            if matches!(
                e.kind(),
                ConnectionRefused | AddrNotAvailable | HostUnreachable | NetworkUnreachable | Unsupported
            ) || platform::unsupported_family(&e) =>
        {
            e
        }
        Err(e) => return Err(unavailable(format!("127.0.0.1:{port}: {e}"))),
    };
    TcpStream::connect((Ipv6Addr::LOCALHOST, port))
        .await
        .map_err(|e| unavailable(format!("127.0.0.1:{port}: {first}; [::1]:{port}: {e}")))
}

enum Target {
    Tcp(TcpStream),
    Exec(Box<exec::Tree>),
}

pub(crate) async fn serve(
    core: Arc<Core>,
    peer: Peer,
    identity: CoreInfo,
    mut message: Value,
    mut read: BufReader<RecvStream>,
    mut tx: SendStream,
) {
    let _ = tx.set_priority(-1);
    let stopped = tx.stopped();
    let allowed = || peer.trusted() && crate::network::identity_available(&core, &identity) && !core.lock().stopping;
    let setup = async {
        let slot = Slot::take(peer.remote_id(), false)?;
        let obj = message.as_object_mut().unwrap();
        obj.remove("stream");
        if obj.insert("on".into(), "".into()).is_some() {
            return Err(RpcError::invalid_params("no routing"));
        }
        let p: StreamOpen = rpc::parse_params(message)?;
        validate(&p)?;
        if !allowed() {
            return Err(unavailable("stream access lost"));
        }
        let target = if let Some(port) = p.port {
            Target::Tcp(connect(port.get()).await?)
        } else {
            let tree = exec::streaming(&core, p.argv.unwrap_or_default(), p.line.as_deref(), p.cwd.as_deref(), allowed)
                .await?;
            Target::Exec(Box::new(tree))
        };
        Ok((slot, target))
    };
    let run = async {
        let result = tokio::select! {
            biased;
            _ = eof(&mut read) => return Err(io::Error::other("caller disconnected during setup")),
            r = timeout(SETUP, setup) => r.unwrap_or_else(|_| Err(unavailable("stream setup timed out"))),
        };
        let (_slot, target) = match result {
            Ok(v) => v,
            Err(e) => return line(&mut tx, &json!({"error":e.to_json()})).await,
        };
        line(&mut tx, &json!({"ok":true})).await?;
        match target {
            Target::Tcp(socket) => tcp(socket, &mut read, &mut tx).await,
            Target::Exec(tree) => command(*tree, &mut read, &mut tx).await,
        }
    };
    let result = tokio::select! {
        biased;
        () = peer.closed() => None,
        () = exec::stopping(&core) => None,
        _ = stopped => None,
        r = run => Some(r),
    };
    if matches!(result, Some(Ok(()))) {
        let _ = tx.finish();
    } else {
        let _ = tx.reset(1u32.into());
    }
}

async fn command(mut tree: exec::Tree, read: &mut BufReader<RecvStream>, tx: &mut SendStream) -> io::Result<()> {
    let child = tree.child();
    let stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let wait = async {
        platform::exited(tree.child()).await;
        tree.end().await;
        tree.child().wait().await
    };
    let drain = async {
        let (mut out, mut err) = (true, true);
        let mut out_buf = vec![0; MAX];
        let mut err_buf = vec![0; MAX];
        while out || err {
            let (channel, n, buf) = tokio::select! {
                n = stdout.read(&mut out_buf), if out => (1, n?, &out_buf),
                n = stderr.read(&mut err_buf), if err => (2, n?, &err_buf),
            };
            if n == 0 {
                if channel == 1 { out = false } else { err = false }
            } else {
                AsyncWriteExt::write_all(tx, &wire::encode(channel, wire::DATA, &buf[..n])).await?;
            }
        }
        Ok::<_, io::Error>(())
    };
    let finish = async {
        let (status, ()) = tokio::try_join!(wait, drain)?;
        let status = json!({"code":status.code(),"signal":platform::exit_signal(&status)});
        Ok::<_, io::Error>(status)
    };
    let status = tokio::select! {
        result = finish => result?,
        result = input(read, stdin) => return result,
    };
    AsyncWriteExt::write_all(tx, &wire::encode(0, wire::CLOSE, status.to_string().as_bytes())).await
}

#[test]
fn stream_limits_are_released_on_drop() {
    let mut held = Vec::new();
    for _ in 0..2 {
        let peer = iroh::SecretKey::generate().public();
        for outgoing in [true, false] {
            for _ in 0..32 {
                held.push(Slot::take(peer, outgoing).unwrap())
            }
            assert!(Slot::take(peer, outgoing).is_err());
        }
    }
    let other = iroh::SecretKey::generate().public();
    assert!(Slot::take(other, true).is_err());
    drop(held);
    assert!(Slot::take(other, true).is_ok());
}

#[tokio::test(start_paused = true)]
async fn missing_fin_cannot_hold_a_finished_tcp_stream() {
    let (_held, mut reader) = tokio::io::duplex(1);
    let start = tokio::time::Instant::now();
    assert_eq!(drain_tcp(&mut reader).await.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    assert!(drain_tcp(&mut &b"x"[..]).await.is_err());
    drain_tcp(&mut tokio::io::empty()).await.unwrap();
}

#[test]
fn only_a_quic_stop_can_leave_an_exec_waiting_for_output() {
    for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset] {
        assert!(!remote_stopped(&io::Error::from(kind)));
    }
    assert!(remote_stopped(&iroh::endpoint::WriteError::Stopped(1u32.into()).into()));
}
