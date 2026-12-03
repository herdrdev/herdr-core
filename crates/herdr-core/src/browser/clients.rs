//! A browser's clients: their streams, what they send (NUL-terminated CDP
//! messages, through the mux), what reaches them, and which one a person
//! is looking through (FOCUS on its stream).

use super::mux::{Client, Mux, Out};
use super::*;
use crate::wire::{self, Conn};

/// One CDP message from a client, at most; past it the stream is closed.
const MAX_MESSAGE: usize = wire::MAX_PAYLOAD;

#[derive(Default)]
pub struct Joined {
    mux: Mux,
    clients: HashMap<Client, Io>,
    /// The client a person has focused, if any.
    focused: Option<Client>,
}

impl Joined {
    pub fn count(&self) -> usize {
        self.clients.len()
    }

    pub fn focused(&self) -> bool {
        self.focused.is_some()
    }
}

struct Io {
    conn: Arc<Conn>,
    channel: u32,
    actor: Value,
    /// The start of a message not yet whole.
    partial: Vec<u8>,
}

/// Bytes a client sent that the browser has now taken: the client may send as many more.
pub struct Credit {
    conn: Arc<Conn>,
    channel: u32,
    bytes: u32,
}

impl Credit {
    pub fn give(self) {
        let n = self.bytes.to_le_bytes();
        self.conn.with(|out| out.control(wire::encode(self.channel, wire::CREDIT, &n)));
    }
}

fn key(conn: &Arc<Conn>) -> usize {
    crate::remote::conn_key(conn)
}

/// `browser.connect`: a new stream on `conn` speaking to the browser `id`.
pub fn connect(
    core: &Core,
    conn: &Arc<Conn>,
    id: &str,
    caller: Option<&str>,
) -> Result<crate::api::BrowserConnectResult, RpcError> {
    let mut st = core.lock();
    let b = st
        .browsers
        .open
        .get(id)
        .cloned()
        .ok_or_else(|| RpcError::new("not_found", format!("no browser {id:?} here"), "browser.open starts it"))?;
    b.admits(&actor(caller))?;
    let mut j = lock(&b.state);
    if j.clients.len() >= MAX_CLIENTS {
        return Err(RpcError::new("busy", format!("{MAX_CLIENTS} clients are on {id:?}"), "close one first"));
    }
    st.browsers.next_client += 1;
    let client = st.browsers.next_client;
    let channel = conn.new_channel();
    conn.with(|out| out.open_paused(channel));
    let attach = j.mux.join(client);
    let focused = j.focused.is_some();
    j.clients.insert(client, Io { conn: conn.clone(), channel, actor: actor(caller), partial: Vec::new() });
    drop(j);
    st.browsers.streams.insert((key(conn), channel), b.clone());
    drop(st);
    send(&b, vec![attach], None);
    event(core, id, "connected", actor(caller), json!({}));
    Ok(crate::api::BrowserConnectResult { channel, focused })
}

fn client_of(j: &Joined, conn: &Arc<Conn>, channel: u32) -> Option<Client> {
    j.clients.iter().find(|(_, io)| Arc::ptr_eq(&io.conn, conn) && io.channel == channel).map(|(c, _)| *c)
}

/// A client's frame on a browser stream. False: not one, or a frame (credit,
/// close) the connection handles as for any stream.
pub fn input(core: &Core, conn: &Arc<Conn>, channel: u32, kind: u8, payload: &[u8]) -> bool {
    let Some(b) = core.lock().browsers.streams.get(&(key(conn), channel)).cloned() else { return false };
    match kind {
        wire::DATA => {
            let mut navigated = Vec::new();
            let outs = {
                let mut j = lock(&b.state);
                let Some(client) = client_of(&j, conn, channel) else { return true };
                let io = j.clients.get_mut(&client).expect("found");
                io.partial.extend_from_slice(payload);
                let mut messages = Vec::new();
                while let Some(end) = io.partial.iter().position(|b| *b == 0) {
                    let frame: Vec<u8> = io.partial.drain(..=end).collect();
                    messages.push(serde_json::from_slice::<Value>(&frame[..end]));
                }
                if io.partial.len() > MAX_MESSAGE || messages.iter().any(Result::is_err) {
                    let reason = br#"{"reason":"not a CDP message"}"#;
                    drop(j);
                    leave(core, &b, conn, channel, reason);
                    return true;
                }
                let actor = io.actor.clone();
                let mut outs = Vec::new();
                for message in messages.into_iter().flatten() {
                    if message["method"] == "Page.navigate" {
                        navigated.push((actor.clone(), message["params"]["url"].clone()));
                    }
                    outs.extend(j.mux.from_client(client, message));
                }
                outs
            };
            let credit = Credit { conn: conn.clone(), channel, bytes: payload.len() as u32 };
            send(&b, outs, Some(credit));
            for (actor, url) in navigated {
                event(core, &b.id, "navigated", actor, json!({"url": url}));
            }
            true
        }
        wire::FOCUS => {
            let gained = payload.first() == Some(&1);
            let actor = {
                let mut j = lock(&b.state);
                let Some(client) = client_of(&j, conn, channel) else { return true };
                match (gained, j.focused) {
                    (true, _) => j.focused = Some(client),
                    (false, Some(c)) if c == client => j.focused = None,
                    _ => return true,
                }
                j.clients[&client].actor.clone()
            };
            event(core, &b.id, "focus", actor, json!({"focused": gained}));
            true
        }
        wire::CLOSE => {
            leave(core, &b, conn, channel, b"");
            false
        }
        _ => false,
    }
}

/// Messages from the mux go out: to the browser (the last one frees the
/// client's credit once written), or straight back to a client.
fn send(b: &Browser, outs: Vec<Out>, credit: Option<Credit>) {
    let mut credit = credit;
    let last_pipe = outs.iter().rposition(|o| matches!(o, Out::Pipe(_)));
    for (i, out) in outs.into_iter().enumerate() {
        match out {
            Out::Pipe(message) => {
                let mut bytes = message.to_string().into_bytes();
                bytes.push(0);
                let freed = if Some(i) == last_pipe { credit.take() } else { None };
                let _ = b.pipe.send((bytes, freed));
            }
            Out::To(client, message) => deliver(b, client, &message),
        }
    }
    if let Some(credit) = credit {
        credit.give();
    }
}

/// A message to one client. One that fell 4 MiB behind is closed: a CDP
/// stream cannot skip messages the way a screen can repaint.
fn deliver(b: &Browser, client: Client, message: &Value) {
    let mut bytes = message.to_string().into_bytes();
    bytes.push(0);
    let mut j = lock(&b.state);
    let Some(io) = j.clients.get(&client) else { return };
    let (conn, channel) = (io.conn.clone(), io.channel);
    let mut behind = false;
    conn.with(|out| {
        if out.queued(channel) + bytes.len() > wire::MAX_PENDING {
            behind = true;
            out.close(channel, br#"{"reason":"fell behind"}"#);
        } else {
            out.data(channel, &bytes);
        }
    });
    if behind {
        j.clients.remove(&client);
        let detach = j.mux.leave(client);
        drop(j);
        send(b, detach.into_iter().collect(), None);
    }
}

pub(super) fn from_browser(b: &Browser, message: Value) {
    let outs = lock(&b.state).mux.from_browser(message);
    send(b, outs, None);
}

/// A client stream ends here: its session in the browser ends with it.
fn leave(core: &Core, b: &Arc<Browser>, conn: &Arc<Conn>, channel: u32, reason: &[u8]) {
    core.lock().browsers.streams.remove(&(key(conn), channel));
    let (detach, actor) = {
        let mut j = lock(&b.state);
        let Some(client) = client_of(&j, conn, channel) else { return };
        let io = j.clients.remove(&client).expect("found");
        if j.focused == Some(client) {
            j.focused = None;
        }
        (j.mux.leave(client), io.actor)
    };
    if !reason.is_empty() {
        conn.with(|out| out.close(channel, reason));
    }
    send(b, detach.into_iter().collect(), None);
    event(core, &b.id, "disconnected", actor, json!({}));
}

pub(super) fn close_all(b: &Browser, why: &str) {
    let reason = json!({"reason": why}).to_string();
    let mut j = lock(&b.state);
    for (_, io) in j.clients.drain() {
        io.conn.with(|out| out.finish(io.channel, reason.as_bytes()));
    }
    j.focused = None;
}

/// A connection closed: its browser streams end.
pub fn conn_gone(core: &Core, conn: &Arc<Conn>) {
    let k = key(conn);
    let gone: Vec<(u32, Arc<Browser>)> = core
        .lock()
        .browsers
        .streams
        .iter()
        .filter(|((c, _), _)| *c == k)
        .map(|((_, ch), b)| (*ch, b.clone()))
        .collect();
    for (channel, b) in gone {
        leave(core, &b, conn, channel, b"");
    }
}
