//! Peer lines, call routing, forwarding, and address localization.

use super::{CALLS_BACK, Line, LineState, forward_once, negotiate_size, put, save_peers};
use crate::machines::Machine;
use crate::rpc::RpcError;
use crate::runtime::{Core, State};
use crate::wire::Conn;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Whether a non-network SSH peer currently owns core identity `id`:
/// active reverse line, queued outbox messages, or any terminal here that may
/// still report or notify back to that SSH peer.
pub(crate) fn ssh_peer_claims(st: &State, id: &str) -> bool {
    let Some(peer) = st.peers.get(id) else { return false };
    if peer.network {
        return false;
    }
    if st.peer_lines.contains_key(id) || !peer.outbox.is_empty() {
        return true;
    }
    st.reg.terminals.values().any(|t| {
        (t.is_live() || (t.notify && t.news > t.seen.max(t.noted)))
            && t.parent
                .as_deref()
                .and_then(|p| p.split_once('/'))
                .is_some_and(|(prefix, _)| prefix == id || (!peer.name.is_empty() && prefix == peer.name))
    })
}

fn unambiguous_id(st: &State, id: &str) -> bool {
    !st.peers.iter().any(|(other, p)| other != id && p.name == id)
        && !st.machines.iter().any(|m| m.id != id && m.name == id)
}

/// A stale peer or a legacy saved alias can still hold a newly assigned name.
pub(crate) fn assign_peer_name(core: &Core, st: &mut State, id: &str, name: &str) {
    let displaced: Vec<_> =
        st.peers.iter().filter(|(other, p)| *other != id && p.name == name).map(|(other, _)| other.clone()).collect();
    for other in displaced {
        rename_peer(core, st, &other, &other);
    }
    rename_peer(core, st, id, name);
}

/// Use the machine's local spelling, including any network suffix.
pub(crate) fn rename_peer(core: &Core, st: &mut State, id: &str, name: &str) {
    let Some(peer) = st.peers.get_mut(id) else { return };
    if peer.name == name {
        return;
    }
    let old = std::mem::replace(&mut peer.name, name.to_owned());
    update_parents(core, st, id, &old, name);
    save_peers(core, st);
}

fn update_parents(core: &Core, st: &mut State, id: &str, old: &str, name: &str) {
    let legacy = unambiguous_id(st, id);
    let mut changed = Vec::new();
    for t in st.reg.terminals.values_mut() {
        if let Some((prefix, rest)) = t.parent.as_deref().and_then(|p| p.split_once('/'))
            && prefix != name
            && if prefix == id { legacy } else { prefix == old }
        {
            changed.push(t.clone());
            t.parent = Some(format!("{name}/{rest}"));
        }
    }
    if !changed.is_empty() {
        core.save(st);
        for was in changed {
            let id = was.id();
            let record = json!(crate::terminals::Public(st.reg.terminals[&id].clone()));
            core.emit_from(st, "created", id, record, Some(&was));
        }
        core.changed.notify_waiters();
    }
}

pub(crate) fn name_taken(core: &Core, st: &State, name: &str) -> bool {
    name == core.info.name || name == core.info.id || st.machines.iter().any(|m| m.name == name || m.id == name)
}

pub(crate) fn peer_conflict(st: &State, id: &str, name: &str) -> bool {
    st.peers
        .iter()
        .any(|(other, p)| other != id && (other == name || p.name == name) && (p.network || ssh_peer_claims(st, other)))
}

/// A core dialed in on `conn`: calls to it go out on the same connection,
/// and whatever waited in its outbox goes now.
pub fn peer_joined(core: &Arc<Core>, conn: &Arc<Conn>, hello: &Value) -> bool {
    let (Some(id), Some(name)) = (hello["core"]["id"].as_str(), hello["core"]["name"].as_str()) else { return true };
    let mut st = core.lock();
    if conn.network
        && (id == core.info.id
            || st.machines.iter().any(|machine| machine.id == id && !machine.is_network())
            || ssh_peer_claims(&st, id))
    {
        return false;
    }
    if !unambiguous_id(&st, id) || conn.peer_id.get_or_init(|| id.to_owned()) != id {
        return false;
    }
    let (frames, mut out) = mpsc::unbounded_channel::<Vec<u8>>();
    let line = Line::new(frames, hello, None);
    let c = conn.clone();
    tokio::spawn(async move {
        while let Some(frame) = out.recv().await {
            c.with(|o| o.control(frame));
        }
    });
    let name = if let Some(machine) = st.machines.iter().find(|m| m.id == id) {
        machine.name.clone()
    } else {
        let name = crate::addr::clean_name(name);
        if name_taken(core, &st, &name) || peer_conflict(&st, id, &name) { id.to_owned() } else { name }
    };
    let peer = st.peers.entry(id.into()).or_default();
    peer.network = conn.network;
    peer.calls_me = hello["calls_you"].as_str().unwrap_or(&core.info.name).into();
    for message in std::mem::take(&mut peer.outbox) {
        line.message(&message);
    }
    if let Some((previous, old)) = st.peer_lines.insert(id.into(), (conn.clone(), line)) {
        if !Arc::ptr_eq(&previous, conn) {
            previous.end.notify_one();
        }
        old.close();
    }
    let unchanged = st.peers[id].name == name;
    assign_peer_name(core, &mut st, id, &name);
    if unchanged {
        // Older cores could save the friendly name while leaving children under the ID.
        update_parents(core, &mut st, id, id, &name);
        save_peers(core, &st);
    }
    true
}

/// Keep callers and waits keyed by core ID across a rename. Translate only
/// when displaying a caller or recording a child's parent.
pub(crate) fn display_address(st: &State, address: &str) -> String {
    if let Some((id, rest)) = address.split_once('/')
        && let Some(name) =
            st.peers.get(id).map(|p| &p.name).or_else(|| st.machines.iter().find(|m| m.id == id).map(|m| &m.name))
    {
        return format!("{name}/{rest}");
    }
    address.to_owned()
}

/// Parent addresses travel by ID, which even older cores recognize as their own.
pub(crate) fn stable_address(st: &State, address: &str) -> String {
    if let Some((name, rest)) = address.split_once('/')
        && let Some((id, _)) = st.peers.iter().find(|(_, p)| p.name == name)
    {
        return format!("{id}/{rest}");
    }
    address.to_owned()
}

pub(crate) fn wire_parent(st: &State, record: &mut Value) {
    if let Some(parent) = record["parent"].as_str().filter(|p| p.contains('/')) {
        record["parent"] = stable_address(st, parent).into();
    }
}

pub fn from_peer(core: &Core, conn: Option<&Arc<Conn>>, mut params: Value) -> Value {
    let Some(conn) = conn else { return params };
    let Some(id) = conn.peer_id.get() else {
        if conn.network {
            params["caller"] = Value::Null;
        }
        return params;
    };
    let st = core.lock();
    let active = st.peer_lines.get(id).filter(|(current, _)| Arc::ptr_eq(current, conn));
    if let Some((_, line)) = active {
        negotiate_size(line, &mut params);
    }
    // Only the current connection can claim callers belonging to this core.
    if let Some(caller) = params["caller"].as_str()
        && (active.is_none() || caller.split_once('/').is_none_or(|(prefix, _)| prefix != id))
    {
        params["caller"] = Value::Null;
    }
    params
}

pub fn peer_left(core: &Core, conn: &Arc<Conn>) {
    let Some(id) = conn.peer_id.get() else { return };
    let mut st = core.lock();
    if st.peer_lines.get(id).is_some_and(|(current, _)| Arc::ptr_eq(current, conn))
        && let Some((_, line)) = st.peer_lines.remove(id)
    {
        line.close();
    }
}

/// A reply from a peer to one of our calls. False: not a peer's connection.
pub fn reply_in(core: &Core, conn: &Arc<Conn>, reply: Value) -> bool {
    let Some(id) = conn.peer_id.get() else { return false };
    let line = core.lock().peer_lines.get(id).filter(|(current, _)| Arc::ptr_eq(current, conn)).map(|(_, l)| l.clone());
    line.map(|l| l.take_reply(reply)).is_some()
}

/// Notes for a parent on a peer: sent now, or kept until its line is back.
pub fn tell_peer(core: &Core, st: &mut State, parent: &str, notes: &[String]) {
    let Some((prefix, local)) = parent.split_once('/') else { return };
    let Some(id) = st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix).map(|(id, _)| id.clone()) else {
        return;
    };
    let line = st.peer_lines.get(&id).map(|(_, l)| l.clone());
    let batch;
    let notes = if st.peers[&id].network {
        notes
    } else {
        batch = [notes.join("\n")];
        &batch
    };
    let mut queued = false;
    for note in notes {
        let message = json!({"jsonrpc": "2.0", "method": "notes", "params": {"parent": local, "text": note}});
        match &line {
            Some(line) => line.message(&message),
            None => {
                st.peers.get_mut(&id).expect("found").outbox.push(message);
                queued = true;
            }
        }
    }
    if queued {
        save_peers(core, st);
    }
}

/// A parent here finished: machines it started work on end its children that
/// asked to die with it (once the line is back, if it is down).
pub fn orphaned_afar(core: &Core, st: &mut State, parent: u32) {
    let afar = st.reg.terminals.get(&parent).map(|t| t.afar.clone()).unwrap_or_default();
    let network_id = st.network_id;
    let message = json!({"jsonrpc": "2.0", "method": "$/orphaned", "params": {"parent": format!("{}/{}", core.info.id, crate::terminals::address(parent))}});
    let targets: Vec<String> = st
        .machines
        .iter()
        .filter(|m| crate::remote::grant_key(network_id, m).is_some_and(|k| afar.contains(&k)))
        .map(|m| m.id.clone())
        .collect();
    for id in targets {
        match st.lines.get(&id) {
            Some(LineState::Connected(line)) => line.message(&message),
            _ => st.machine_outbox.entry(id).or_default().push(message.clone()),
        }
    }
}

/// From a peer: its terminal `parent` finished. Children here that asked to
/// die with it end.
pub async fn orphaned(core: &Arc<Core>, conn: Option<&Arc<Conn>>, params: &Value) -> Result<Value, RpcError> {
    let denied = || RpcError::new("denied", "only a core that dialed in says its terminals finished", "");
    let (id, terminal) = params["parent"].as_str().and_then(|parent| parent.split_once('/')).ok_or_else(denied)?;
    let caller = conn.ok_or_else(denied)?;
    let kids: Vec<u32> = {
        let mut st = core.lock();
        if st.peer_lines.get(id).is_none_or(|(current, _)| !Arc::ptr_eq(current, caller)) {
            return Err(denied());
        }
        let peer = st.peers.get(id).ok_or_else(denied)?;
        let address = format!("{}/{terminal}", peer.name);
        let legacy = format!("{id}/{terminal}");
        let unambiguous = unambiguous_id(&st, id);
        let kids: Vec<u32> = st
            .reg
            .terminals
            .values()
            .filter(|t| {
                t.is_live()
                    && t.die_with_parent
                    && t.parent.as_ref().is_some_and(|p| if p == &legacy { unambiguous } else { p == &address })
            })
            .map(|t| t.id())
            .collect();
        st.killing.extend(&kids);
        kids
    };
    core.kill(&kids).await;
    Ok(json!({}))
}

/// Resolve a parent on a dialing core directly to its stable wait key.
pub fn peer_address(core: &Core, address: &str) -> Option<String> {
    let (prefix, rest) = address.split_once('/')?;
    let st = core.lock();
    let id = match named(core, &st, prefix).ok()?? {
        To::Machine(m) => m.id,
        To::Peer { id, .. } => id,
    };
    st.peers.contains_key(&id).then(|| format!("{id}/{rest}"))
}

/// How terminals here are called on the peer `parent` lives on (`vps`).
pub fn called_there(st: &State, parent: &str) -> Option<(String, bool)> {
    let prefix = parent.split_once('/')?.0;
    st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix).map(|(_, p)| (p.calls_me.clone(), p.network))
}

pub fn conn_key(conn: &Arc<Conn>) -> usize {
    Arc::as_ptr(conn) as usize
}

/// Methods whose `terminal` names the terminal they act on.
const ON_A_TERMINAL: &[&str] = &[
    "terminal.attach",
    "terminal.get",
    "terminal.kill",
    "terminal.rm",
    "terminal.label",
    "terminal.keep",
    "terminal.read",
    "terminal.send",
    "terminal.keys",
    "terminal.interrupt",
    "terminal.wait",
    "terminal.put",
];

/// Where a call goes when it isn't here.
pub enum To {
    /// A machine this core added.
    Machine(Machine),
    /// A core that dialed in: only to the parents of its terminals here.
    Peer { id: String, name: String },
}

/// Resolve only outbound machines. Typed selectors never fall back to names.
pub(crate) fn outbound<'a>(st: &'a State, selector: &str, bare_ids: bool) -> Option<&'a Machine> {
    if selector.starts_with(crate::network::TARGET) {
        st.machines.iter().find(|m| m.target == selector && m.is_network())
    } else if let Some(id) = selector.strip_prefix(crate::addr::CORE_PREFIX) {
        if id.is_empty() || id.starts_with(crate::network::TARGET) {
            return None;
        }
        st.machines.iter().find(|m| m.id == id)
    } else {
        st.machines.iter().find(|m| m.name == selector || (bare_ids && m.id == selector))
    }
}

/// What an address prefix names: this core (`None`), a machine, or a peer.
pub(super) fn named(core: &Core, st: &State, prefix: &str) -> Result<Option<To>, RpcError> {
    if crate::addr::is_local(prefix, &core.info.id, &core.info.name) {
        return Ok(None);
    }
    if let Some(m) = outbound(st, prefix, true) {
        return Ok(Some(To::Machine(m.clone())));
    }
    if prefix.starts_with(crate::network::TARGET) || prefix.starts_with(crate::addr::CORE_PREFIX) {
        return Err(crate::machines::unknown(&st.machines, prefix));
    }
    match st.peers.iter().find(|(id, p)| *id == prefix || p.name == prefix) {
        Some((id, p)) => Ok(Some(To::Peer { id: id.clone(), name: p.name.clone() })),
        None => Err(crate::machines::unknown(&st.machines, prefix)),
    }
}

/// Where a call goes: here (`None`), or elsewhere with the params to send,
/// addresses as they are seen there.
pub fn route(core: &Core, method: &str, params: &Value) -> Result<Option<(To, Value)>, RpcError> {
    let st = core.lock();
    let mut params = params.clone();
    let to = if matches!(
        method,
        "terminal.run"
            | "terminal.list"
            | "machine.exec"
            | "file.read"
            | "file.write"
            | "file.edit"
            | "doc.get"
            | "doc.set"
    ) {
        let Some(on) = params["on"].as_str().map(String::from) else { return Ok(None) };
        params.as_object_mut().map(|p| p.remove("on"));
        match named(core, &st, &on)? {
            Some(To::Peer { name, .. }) => return Err(crate::machines::unknown(&st.machines, &name)),
            to => to,
        }
    } else if ON_A_TERMINAL.contains(&method) && params["children"].is_null() {
        let Some((prefix, local)) =
            params["terminal"].as_str().and_then(|t| t.split_once('/')).map(|(a, b)| (a.to_string(), b.to_string()))
        else {
            return Ok(None);
        };
        let to = named(core, &st, &prefix)?;
        if let Some(To::Peer { name, .. }) = &to
            && !CALLS_BACK.contains(&method)
        {
            return Err(RpcError::new("denied", format!("{name} only takes send, read, get and wait from here"), ""));
        }
        params["terminal"] = local.into();
        to
    } else {
        None
    };
    let Some(to) = to else { return Ok(None) };
    // Our callers travel by our id (the machine names them);
    // a peer names callers from here itself.
    if let (To::Machine(_), Some(caller)) = (&to, params["caller"].as_str()) {
        params["caller"] = format!("{}/{caller}", core.info.id).into();
    }
    Ok(Some((to, params)))
}

// A network handshake replaces the provisional id with the peer's core id.
// Follow the same member, even if an SSH machine later claims that core id.
pub(crate) fn current<'a>(st: &'a State, m: &Machine) -> Option<&'a Machine> {
    if m.is_network() {
        outbound(st, &m.target, false)
    } else {
        st.machines.iter().find(|saved| saved.id == m.id && !saved.is_network())
    }
}

/// Returns once the machine's line is past dialing (or `machine_timeout` passed).
pub async fn dialed(core: &Core, m: &Machine) {
    let wait = crate::config::load(&core.paths.config).unwrap_or_default().machine_timeout();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        {
            let st = core.lock();
            let state = current(&st, m).and_then(|saved| st.lines.get(&saved.id));
            if !matches!(state, Some(LineState::Connecting)) || tokio::time::Instant::now() >= deadline {
                return;
            }
        }
        let _ = tokio::time::timeout_at(deadline, changed).await;
    }
}

pub(super) async fn line(core: &Core, m: &Machine) -> Result<Arc<Line>, RpcError> {
    connected(core, m).await.map(|(_, line)| line)
}

/// Take the current identity and its line together, since both can change during the first dial.
pub(super) async fn connected(core: &Core, m: &Machine) -> Result<(Machine, Arc<Line>), RpcError> {
    dialed(core, m).await;
    let st = core.lock();
    let m = current(&st, m).ok_or_else(|| crate::machines::unknown(&st.machines, &m.name))?;
    match st.lines.get(&m.id) {
        Some(LineState::Connected(line)) => Ok((m.clone(), line.clone())),
        Some(LineState::NeedsLogin { .. }) => Err(RpcError::new(
            "unavailable",
            format!("{} needs a login typed by a person", m.name),
            if cfg!(windows) {
                format!("set up its SSH keys, then: hc machine login {}", m.name)
            } else {
                format!("in a terminal: hc machine login {}", m.name)
            },
        )),
        Some(LineState::NeedsUpdate { .. }) => Err(RpcError::new(
            "needs_update",
            format!("{}'s hc speaks another protocol generation", m.name),
            crate::machines::update_hint(&m.name, m.is_network()),
        )),
        Some(LineState::Unreachable { why, .. }) => Err(RpcError::new(
            "unavailable",
            format!("{} is unreachable: {why}", m.name),
            "hc machine ls shows when it comes back",
        )),
        _ => Err(RpcError::new("unavailable", format!("still connecting to {}", m.name), "try again in a moment")),
    }
}

/// Sends a call to `m` and returns the reply with addresses as this core sees them.
/// How long a call there may take: `machine_timeout`, plus the wait it asks
/// for when it waits (`wait`, a waited `run` or `send`), and template readiness.
pub(super) fn deadline_for(core: &Core, method: &str, params: &Value) -> Duration {
    let config = crate::config::load(&core.paths.config).unwrap_or_default();
    if method == "machine.exec" {
        // Its own timeout, then the time to end everything it started.
        let secs = params["timeout"].as_f64().unwrap_or(crate::exec::DEFAULT_TIMEOUT).clamp(0.0, 600.0);
        return config.machine_timeout() + Duration::from_secs_f64(secs) + Duration::from_secs(5);
    }
    let waits =
        method == "terminal.wait" || (params["wait"] == true && matches!(method, "terminal.run" | "terminal.send"));
    let wait = match params["timeout"].as_f64() {
        Some(secs) => secs,
        None => config.wait_timeout.unwrap_or(180.0),
    };
    // Only the remote core knows whether argv names one of its templates.
    let ready = if method == "terminal.run" { crate::templates::ready_timeout() } else { Duration::ZERO };
    config.machine_timeout()
        + ready
        + if waits { Duration::from_secs_f64(wait.clamp(0.0, 86_400.0)) } else { Duration::ZERO }
}

fn waits(method: &str, params: &Value) -> bool {
    method == "terminal.wait" || (params["wait"] == true && matches!(method, "terminal.run" | "terminal.send"))
}

pub(super) fn line_lost(e: &RpcError) -> bool {
    e.message.starts_with("lost the line")
}

/// A wait there outlives a dropped line: once the line is back it waits
/// again, until its own deadline. A run is found again by a label it was
/// started with; its output is read once it is done.
async fn forward_waiting(core: &Core, m: &Machine, method: &str, mut params: Value) -> Result<Value, RpcError> {
    let deadline = tokio::time::Instant::now() + deadline_for(core, method, &params);
    let mark = (method == "terminal.run").then(crate::platform::random_hex);
    if let Some(mark) = &mark {
        params["labels"]["hc.run"] = mark.clone().into();
    }
    let first = match forward_once(core, m, method, params.clone()).await {
        Err(e) if line_lost(&e) && method != "terminal.send" => e,
        done => return done,
    };
    let caller = params["caller"].clone();
    let mut target = params["terminal"].as_str().map(String::from);
    loop {
        if tokio::time::Instant::now() >= deadline || current(&core.lock(), m).is_none() {
            return Err(first);
        }
        tokio::select! {
            biased;
            () = crate::server::request_cancelled() => return Err(crate::server::cancelled()),
            () = dialed(core, m) => {}
        }
        if line(core, m).await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        if target.is_none()
            && let Some(mark) = &mark
        {
            let found = forward_once(core, m, "terminal.list", json!({"all": true, "labels": {"hc.run": mark}})).await;
            target = found.ok().and_then(|r| r["terminals"][0]["address"].as_str().map(String::from));
            if target.is_none() {
                return Err(first); // it never started there
            }
        }
        let Some(terminal) = target.as_deref() else { return Err(first) };
        let local =
            if params["children"].is_null() { terminal.split_once('/').map_or(terminal, |(_, t)| t) } else { terminal };
        let left = deadline.saturating_duration_since(tokio::time::Instant::now()).as_secs_f64();
        let wait = json!({"terminal": local, "timeout": left, "caller": caller, "children": params["children"]});
        let r = match forward_once(core, m, "terminal.wait", wait).await {
            Err(e) if line_lost(&e) => continue,
            other => other?,
        };
        return Ok(match method {
            "terminal.run" => {
                let mut record = forward_once(core, m, "terminal.get", json!({"terminal": local})).await?;
                let read = json!({"terminal": local, "lines": crate::api::FINISHED_LINES});
                let text =
                    forward_once(core, m, "terminal.read", read).await.map(|r| r["text"].clone()).unwrap_or_default();
                let id = crate::terminals::parse_id(local).unwrap_or_default();
                record["wait"] = r;
                record["output"] = crate::api::tail(text.as_str().unwrap_or_default().to_string(), id).into();
                record
            }
            "terminal.send" => json!({"status": r["status"], "turn": r["turn"], "wait": r}),
            _ => r,
        });
    }
}

pub async fn forward(core: &Core, m: &Machine, method: &str, params: Value) -> Result<Value, RpcError> {
    if method == "terminal.put" {
        return put::forward(core, m, params).await;
    }
    match waits(method, &params) {
        true => forward_waiting(core, m, method, params).await,
        false => forward_once(core, m, method, params).await,
    }
}

pub async fn forward_to(core: &Core, to: &To, method: &str, params: Value) -> Result<Value, RpcError> {
    match to {
        To::Machine(m) => forward(core, m, method, params).await,
        To::Peer { id, name } => {
            let found = core.lock().peer_lines.get(id).map(|(_, l)| l.clone());
            let line = found
                .ok_or_else(|| RpcError::new("unavailable", format!("{name} is not connected"), "try again later"))?;
            if super::run::requires_handoff(method, &params) && !line.features.iter().any(|f| f == "handoff") {
                let network = core.lock().peers.get(id).is_some_and(|p| p.network);
                return Err(RpcError::new(
                    "needs_update",
                    format!("{name}'s hc is older and does not support handoffs"),
                    crate::machines::update_hint(name, network),
                ));
            }
            let calls_me = core.lock().peers.get(id).map(|p| p.calls_me.clone()).unwrap_or_default();
            // Reverse calls have no incoming heartbeat monitor: leave room for
            // a walked-away draft, but still bound a stuck peer. Its config may
            // differ: never shorten the default allowance using our local cap.
            let draft = if method == "terminal.send" {
                crate::input::draft_timeout(&core.paths.config)
                    .max(crate::input::default_draft_timeout())
                    .max(crate::input::quiet())
                    + crate::server::heartbeat_every().min(Duration::from_secs(5))
            } else {
                Duration::ZERO
            };
            let deadline = deadline_for(core, method, &params) + draft;
            let reply = line.call(name, method, params, deadline).await?;
            Ok(if method.starts_with("doc.") { reply } else { localize(core, name, &[calls_me.as_str()], reply) })
        }
    }
}

/// Addresses from the core called `name`: its `t7` is `name/t7` here; ours
/// (by our id, our name, or an `alias` it calls us) are bare again.
pub fn localize(core: &Core, name: &str, aliases: &[&str], v: Value) -> Value {
    localize_in(core, &core.lock(), name, aliases, v)
}

pub(super) fn map_addresses(v: &mut Value, map: &dyn Fn(&str) -> String) {
    match v {
        Value::Object(o) => {
            for (k, v) in o.iter_mut() {
                match v {
                    Value::String(s) if ["address", "parent", "terminal", "from", "removed"].contains(&k.as_str()) => {
                        *s = map(s)
                    }
                    _ => map_addresses(v, map),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|v| map_addresses(v, map)),
        _ => {}
    }
}

pub(super) fn localize_in(core: &Core, st: &State, name: &str, aliases: &[&str], mut v: Value) -> Value {
    let map = |s: &str| match s.split_once('/') {
        None => format!("{name}/{s}"),
        Some((prefix, rest)) if prefix == core.info.id || prefix == core.info.name || aliases.contains(&prefix) => {
            rest.to_string()
        }
        Some((prefix, rest)) => match st.machines.iter().find(|m| m.id == prefix) {
            Some(m) => format!("{}/{rest}", m.name),
            None => s.to_string(),
        },
    };
    map_addresses(&mut v, &map);
    v
}
