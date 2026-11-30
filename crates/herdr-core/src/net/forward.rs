//! `net.forward`: listen on this machine's loopback and carry each
//! connection to a port on this or another machine. A forward lives until
//! `net.unforward` or until the connection that asked for it closes.

use super::*;
use crate::machines::Machine;
use serde_json::json;
use std::sync::atomic::AtomicIsize;
use tokio::net::TcpListener;

/// Forwards one core keeps at once, and connections one forward carries at once.
pub const MAX_FORWARDS: usize = 64;
pub const MAX_CONNECTIONS: usize = 64;

pub struct Forward {
    owner: usize,
    task: tokio::task::AbortHandle,
}

impl Forward {
    pub(super) fn owned_by(&self, conn: usize) -> bool {
        self.owner == conn
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts a forward for `conn`: its id and the port listening here.
pub async fn forward(core: &Arc<Core>, conn: &Arc<Conn>, port: u16, on: Option<&str>) -> Result<(u32, u16), RpcError> {
    if port == 0 {
        return Err(RpcError::invalid_params("port must be 1 to 65535"));
    }
    let there = match on {
        None => None,
        Some(on) => match crate::remote::route(core, "net.connect", &json!({"on": on}))? {
            Some((crate::remote::To::Machine(m), _)) => Some(m),
            _ => None,
        },
    };
    if let Some(m) = &there {
        crate::remote::carries(core, m, "net").await?;
    }
    if core.lock().net.forwards.len() >= MAX_FORWARDS {
        return Err(RpcError::new("busy", format!("{MAX_FORWARDS} forwards are open"), "net.unforward one first"));
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| RpcError::new("io", e.to_string(), ""))?;
    let local = listener.local_addr().map_err(|e| RpcError::new("io", e.to_string(), ""))?.port();
    let task = tokio::spawn(listen(core.clone(), listener, port, there)).abort_handle();
    let mut st = core.lock();
    st.net.next_forward += 1;
    let id = st.net.next_forward;
    st.net.forwards.insert(id, Forward { owner: key(conn), task });
    Ok((id, local))
}

pub fn unforward(core: &Core, id: u32) -> Result<(), RpcError> {
    match core.lock().net.forwards.remove(&id) {
        Some(_) => Ok(()),
        None => Err(RpcError::new("not_found", format!("no forward {id}"), "it ended with its connection")),
    }
}

/// Accepts until aborted; dropping the set ends every connection it carries.
async fn listen(core: Arc<Core>, listener: TcpListener, port: u16, there: Option<Machine>) {
    let mut open = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((tcp, _)) = accepted else { continue };
                if open.len() < MAX_CONNECTIONS {
                    open.spawn(carry_one(core.clone(), tcp, port, there.clone()));
                }
            }
            Some(_) = open.join_next(), if !open.is_empty() => {}
        }
    }
}

async fn carry_one(core: Arc<Core>, mut tcp: TcpStream, port: u16, there: Option<Machine>) {
    let Some(m) = there else {
        if let Ok(mut target) = dial(&core, port).await {
            let _ = tokio::io::copy_bidirectional(&mut tcp, &mut target).await;
        }
        return;
    };
    // A connection of our own: the line relays the stream there to it as to any client.
    let conn = Arc::new(Conn::default());
    if let Ok(reply) = crate::remote::pipe(&core, &conn, &m, json!({"port": port})).await {
        let here = reply["channel"].as_u64().unwrap_or_default() as u32;
        conn.with(|out| out.resume(here));
        relay(&core, &conn, here, tcp).await;
    }
    crate::remote::conn_gone(&core, &conn);
}

/// Our connection's channel `here` and the accepted socket, both ways, by credit.
async fn relay(core: &Core, conn: &Arc<Conn>, here: u32, tcp: TcpStream) {
    let (mut from_socket, mut to_socket) = tcp.into_split();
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
