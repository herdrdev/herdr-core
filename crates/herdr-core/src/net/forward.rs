//! `net.forward`: listen here and carry each connection to a port on this or
//! another machine. A forward lives until `net.unforward`, until the
//! connection that asked for it closes, or until the line to its machine is
//! lost. Each one is logged when it opens and when it ends.

use super::*;
use crate::api::{NetForwardParams, NetForwardResult};
use crate::machines::Machine;
use crate::remote::Line;
use serde_json::json;
use std::io::Write;
use std::sync::atomic::AtomicIsize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;

/// Forwards one core keeps at once, and connections one forward carries at once.
pub const MAX_FORWARDS: usize = 64;
pub const MAX_CONNECTIONS: usize = 64;

pub struct Forward {
    owner: usize,
    task: tokio::task::AbortHandle,
    /// What the log says about it: who asked, for which machine and port.
    what: String,
    since: std::time::Instant,
    socket: Option<std::path::PathBuf>,
}

impl Forward {
    pub(super) fn owned_by(&self, conn: usize) -> bool {
        self.owner == conn
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(path) = &self.socket {
            let _ = std::fs::remove_file(path);
        }
        let secs = self.since.elapsed().as_secs();
        let _ = writeln!(std::io::stderr(), "core: forward {} ended after {secs} s", self.what);
    }
}

trait Duplex: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Duplex for T {}

enum Listener {
    Loopback(TcpListener),
    Private(crate::platform::PrivateListener),
}

impl Listener {
    async fn accept(&self) -> std::io::Result<Box<dyn Duplex>> {
        Ok(match self {
            Listener::Loopback(l) => Box::new(l.accept().await?.0),
            Listener::Private(l) => Box::new(l.accept().await?.0),
        })
    }
}

/// Starts a forward for `conn`.
pub async fn forward(core: &Arc<Core>, conn: &Arc<Conn>, p: NetForwardParams) -> Result<NetForwardResult, RpcError> {
    let port = p.at.port;
    if port == 0 {
        return Err(RpcError::invalid_params("port must be 1 to 65535"));
    }
    let config = crate::config::load(&core.paths.config)?;
    if p.private && !p.socket && config.shared_host == Some(true) {
        return Err(RpcError::new(
            "shared_host",
            format!("{} is marked shared_host: other accounts could reach a 127.0.0.1 forward", core.info.name),
            "ask for socket: true (a 0600 socket), or leave private off to accept that",
        ));
    }
    let there = match p.at.on.as_deref() {
        None => None,
        Some(on) => match crate::remote::route(core, "net.connect", &json!({"on": on}))? {
            Some((crate::remote::To::Machine(m), _)) => Some(m),
            _ => None,
        },
    };
    let line = match &there {
        Some(m) => Some(crate::remote::carries(core, m, "net").await?),
        None => None,
    };
    let io = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::Unsupported => RpcError::new("unsupported", e.to_string(), "leave socket off here"),
        _ => RpcError::new("io", e.to_string(), ""),
    };
    let id = {
        let mut st = core.lock();
        if st.net.forwards.len() >= MAX_FORWARDS {
            return Err(RpcError::new("busy", format!("{MAX_FORWARDS} forwards are open"), "net.unforward one first"));
        }
        st.net.next_forward += 1;
        st.net.next_forward
    };
    let (listener, result, socket) = if p.socket {
        let dir = core.paths.socket.parent().map_or_else(|| core.paths.state.clone(), |d| d.join("forwards"));
        let path = dir.join(format!("{id}.sock"));
        let listener = Listener::Private(crate::platform::private_listener(&path).map_err(io)?);
        let shown = path.display().to_string();
        (listener, NetForwardResult { id, url: None, port: None, socket: Some(shown) }, Some(path))
    } else {
        let tcp = TcpListener::bind(("127.0.0.1", 0)).await.map_err(io)?;
        let local = tcp.local_addr().map_err(io)?.port();
        let url = Some(format!("http://127.0.0.1:{local}"));
        (Listener::Loopback(tcp), NetForwardResult { id, url, port: Some(local), socket: None }, None)
    };
    let machine = there.as_ref().map_or_else(|| core.info.name.clone(), |m| m.name.clone());
    let actor = p.caller.as_deref().unwrap_or("a client");
    let what = format!("{id} ({actor} -> {machine}:{port})");
    let _ = writeln!(std::io::stderr(), "core: forward {what} opened");
    let task = tokio::spawn(listen(core.clone(), listener, port, there, line, id)).abort_handle();
    let since = std::time::Instant::now();
    core.lock().net.forwards.insert(id, Forward { owner: key(conn), task, what, since, socket });
    Ok(result)
}

pub fn unforward(core: &Core, id: u32) -> Result<(), RpcError> {
    let gone = core.lock().net.forwards.remove(&id);
    match gone {
        Some(_) => Ok(()),
        None => Err(RpcError::new("not_found", format!("no forward {id}"), "it ended with its connection or line")),
    }
}

/// Accepts until aborted or the line is lost; dropping the set ends every connection it carries.
async fn listen(
    core: Arc<Core>,
    listener: Listener,
    port: u16,
    there: Option<Machine>,
    line: Option<Arc<Line>>,
    id: u32,
) {
    let mut open = tokio::task::JoinSet::new();
    let lost = async {
        match &line {
            Some(line) => line.lost().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(lost);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok(stream) = accepted else { continue };
                if open.len() < MAX_CONNECTIONS {
                    open.spawn(carry_one(core.clone(), stream, port, there.clone()));
                }
            }
            Some(_) = open.join_next(), if !open.is_empty() => {}
            () = &mut lost => break,
        }
    }
    drop(listener);
    // Taken out (and dropped) apart from the lock: its Drop logs and removes its socket.
    let gone = core.lock().net.forwards.remove(&id);
    drop(gone);
}

async fn carry_one(core: Arc<Core>, mut stream: Box<dyn Duplex>, port: u16, there: Option<Machine>) {
    let Some(m) = there else {
        if let Ok(mut target) = dial(&core, port).await {
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
        }
        return;
    };
    // A connection of our own: the line relays the stream there to it as to any client.
    let conn = Arc::new(Conn::default());
    if let Ok(reply) = crate::remote::pipe(&core, &conn, &m, "net.connect", json!({"port": port})).await {
        let here = reply["channel"].as_u64().unwrap_or_default() as u32;
        conn.with(|out| out.resume(here));
        relay(&core, &conn, here, stream).await;
    }
    crate::remote::conn_gone(&core, &conn);
}

/// Our connection's channel `here` and the accepted socket, both ways, by credit.
async fn relay(core: &Core, conn: &Arc<Conn>, here: u32, stream: Box<dyn Duplex>) {
    let (mut from_socket, mut to_socket) = tokio::io::split(stream);
    // What there may still take before it acknowledges.
    let credit = AtomicIsize::new(wire::WINDOW as isize);
    let credited = tokio::sync::Notify::new();
    let delivering = async {
        loop {
            let woken = conn.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            loop {
                let next = conn.outbox().next_frame();
                let Some(frame) = next else { break };
                let (_, kind, len) = wire::decode_header(frame[..wire::HEADER].try_into().unwrap()).unwrap_or_default();
                let payload = &frame[wire::HEADER..wire::HEADER + len];
                match kind {
                    wire::DATA => {
                        if to_socket.write_all(payload).await.is_err() {
                            return;
                        }
                        crate::remote::relay_in(core, conn, here, wire::CREDIT, &(len as u32).to_le_bytes());
                    }
                    wire::CREDIT if len == 4 => {
                        credit.fetch_add(u32::from_le_bytes(payload.try_into().unwrap()) as isize, Ordering::Relaxed);
                        credited.notify_one();
                    }
                    wire::CLOSE => return,
                    _ => {}
                }
            }
            woken.await;
        }
    };
    let sending = async {
        let mut buf = vec![0; wire::CHUNK];
        loop {
            while credit.load(Ordering::Relaxed) <= 0 {
                credited.notified().await;
            }
            let room = (credit.load(Ordering::Relaxed) as usize).min(buf.len());
            match from_socket.read(&mut buf[..room]).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    credit.fetch_sub(n as isize, Ordering::Relaxed);
                    crate::remote::relay_in(core, conn, here, wire::DATA, &buf[..n]);
                }
            }
        }
    };
    tokio::select! {
        () = delivering => {}
        () = sending => {}
    }
}
