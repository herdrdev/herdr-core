//! Localhost ports carried as byte streams. `net.connect` opens one TCP
//! connection to a port on this machine's loopback as a stream channel;
//! `net.forward` (`net/forward.rs`) listens here for a port on this or
//! another machine. Only loopback: hc is not a way into a machine's network.
//! Bytes are never dropped: each way waits for the other side's credit.

use crate::rpc::RpcError;
use crate::runtime::Core;
use crate::wire::{self, Conn};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

mod forward;
pub use forward::{Forward, forward, unforward};

/// Streams to ports here and the forwards listening here.
#[derive(Default)]
pub struct Net {
    /// What a client sends on a stream, by (connection, channel).
    inputs: HashMap<(usize, u32), Input>,
    forwards: HashMap<u32, Forward>,
    next_forward: u32,
}

struct Input {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Bytes received and not yet written to the port: at most one window.
    unacked: Arc<AtomicUsize>,
}

pub fn needs_framed() -> RpcError {
    RpcError::new("needs_framed", "a port stream needs a framed connection", "send hello with framed: true first")
}

fn key(conn: &Arc<Conn>) -> usize {
    crate::remote::conn_key(conn)
}

/// Connects to `port` on this machine's loopback.
pub async fn dial(core: &Core, port: u16) -> Result<TcpStream, RpcError> {
    if port == 0 {
        return Err(RpcError::invalid_params("port must be 1 to 65535"));
    }
    let config = crate::config::load(&core.paths.config)?;
    if !config.forward_ports.unwrap_or_default().contains(&port) {
        return Err(RpcError::new(
            "not_allowed",
            format!("port {port} on {} is not in its forward_ports", core.info.name),
            format!("on {}, add {port} to forward_ports in {}", core.info.name, core.paths.config.display()),
        ));
    }
    for host in ["127.0.0.1", "::1"] {
        if let Ok(Ok(tcp)) = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect((host, port))).await {
            return Ok(tcp);
        }
    }
    Err(RpcError::new(
        "not_found",
        format!("nothing listens on port {port} on {}", core.info.name),
        "start the server first, or check the port",
    ))
}

/// `net.connect` here: the port's bytes on a new channel of `conn`.
pub async fn connect(core: &Arc<Core>, conn: &Arc<Conn>, port: u16) -> Result<u32, RpcError> {
    let tcp = dial(core, port).await?;
    let channel = conn.new_channel();
    // Paused until the reply carrying the channel is out (see server.rs).
    conn.with(|out| out.open_paused(channel));
    carry(core.clone(), conn.clone(), channel, tcp);
    Ok(channel)
}

fn carry(core: Arc<Core>, conn: Arc<Conn>, channel: u32, tcp: TcpStream) {
    let (mut from_port, mut to_port) = tcp.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let unacked = Arc::new(AtomicUsize::new(0));
    let k = (key(&conn), channel);
    core.lock().net.inputs.insert(k, Input { tx, unacked: unacked.clone() });
    tokio::spawn(async move {
        let writing = async {
            while let Some(bytes) = rx.recv().await {
                if to_port.write_all(&bytes).await.is_err() {
                    return;
                }
                unacked.fetch_sub(bytes.len(), Ordering::Relaxed);
                let n = (bytes.len() as u32).to_le_bytes();
                conn.with(|out| out.control(wire::encode(channel, wire::CREDIT, &n)));
            }
        };
        let reading = async {
            let mut buf = vec![0; wire::CHUNK];
            loop {
                room(&conn, channel).await;
                match from_port.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => conn.with(|out| {
                        out.data(channel, &buf[..n]);
                    }),
                }
            }
        };
        tokio::select! {
            () = writing => {}
            () = reading => {}
        }
        // Ended here (not by the client): what is queued goes out, then CLOSE.
        if core.lock().net.inputs.remove(&k).is_some() {
            conn.with(|out| out.finish(channel, b""));
        }
    });
}

/// Returns once less than a window waits for the client on `channel`.
async fn room(conn: &Conn, channel: u32) {
    loop {
        let sent = conn.sent.notified();
        tokio::pin!(sent);
        sent.as_mut().enable();
        if conn.outbox().queued(channel) < wire::WINDOW {
            return;
        }
        sent.await;
    }
}

/// A client's frame for a port stream. False: not one of ours, or a frame
/// (credit, close) the connection handles as for any stream.
pub fn input(core: &Core, conn: &Arc<Conn>, channel: u32, kind: u8, payload: &[u8]) -> bool {
    let k = (key(conn), channel);
    let mut st = core.lock();
    let Some(input) = st.net.inputs.get(&k) else { return false };
    match kind {
        wire::DATA if input.unacked.fetch_add(payload.len(), Ordering::Relaxed) + payload.len() > wire::WINDOW => {
            st.net.inputs.remove(&k);
            conn.with(|out| out.close(channel, br#"{"reason":"sent past its credit"}"#));
            true
        }
        wire::DATA => {
            let _ = input.tx.send(payload.to_vec());
            true
        }
        wire::CLOSE => {
            st.net.inputs.remove(&k);
            false
        }
        _ => false,
    }
}

/// A connection closed: its port streams and the forwards it asked for end.
pub fn conn_gone(core: &Core, conn: &Arc<Conn>) {
    let k = key(conn);
    let mut st = core.lock();
    st.net.inputs.retain(|(c, _), _| *c != k);
    st.net.forwards.retain(|_, f| !f.owned_by(k));
}
