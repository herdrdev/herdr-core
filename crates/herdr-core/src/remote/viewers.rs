//! Viewer streams relayed to other cores, including reattachment.

use super::*;
use std::time::Instant;

/// A viewer here on a terminal there. It outlives a dropped line: when the
/// line is back, it is attached again on the same channel here.
#[derive(Clone)]
pub struct Relayed {
    pub automatic_input: bool,
    pub line: Arc<Line>,
    pub there: u32,
    pub conn: Arc<Conn>,
    pub machine: String,
    pub terminal: String,
    pub params: Value,
    pub active_at: Instant,
    pub size_pending: bool,
}

/// Why an opted-in stream was refused: a hop on the way lost resize support.
pub(super) const RESIZE_LOST: &str = "resize notifications lost";
pub(super) const SIZE_CONTROL_LOST: &str = "size control lost";

/// Viewers left waiting by a dropped line to `m` get their terminal back.
pub(super) async fn reattach(core: Arc<Core>, m: Machine, line: Arc<Line>) {
    let mut waiting: Vec<_> = core
        .lock()
        .relayed
        .iter()
        .filter(|(_, r)| r.machine == m.id && !Arc::ptr_eq(&r.line, &line))
        .map(|(k, r)| (*k, r.active_at, r.params["size_control"] == true))
        .collect();
    // Resume the most recent negotiated viewer first so it can reclaim a matching vacant grid.
    // Keep the opposite ordering for legacy peers that used the last resumed viewer.
    waiting.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| if a.2 { b.1.cmp(&a.1) } else { a.1.cmp(&b.1) }));
    for (key @ (_, here), was_active_at, _) in waiting {
        let Some(r) = core.lock().relayed.get(&key).cloned() else { continue };
        // Queued before the attach goes out, so nothing of the new line can come first.
        if r.params["line_changes"] == true {
            let number = line.number.load(Ordering::Relaxed);
            r.conn.with(|out| out.size_marker(here, wire::LINE, &number.to_le_bytes()));
        }
        // The screen is painted again; the viewer already has its history.
        let mut params = r.params.clone();
        params["history"] = 0.into();
        params["resumed"] = true.into();
        negotiate_size(&line, &mut params);
        let deadline = deadline_for(&core, "terminal.attach", &params);
        let required = ["size_control", "resize_notifications"].into_iter().find(|key| r.params[*key] == true);
        let sink = ((r.conn.clone(), here), required);
        let reply = line.call_into(&m.name, "terminal.attach", params, Some(sink), deadline).await;
        let lost_resize = matches!(&reply, Err(e) if e.message == RESIZE_LOST);
        let lost_size_control = matches!(&reply, Err(e) if e.message == SIZE_CONTROL_LOST);
        let mut st = core.lock();
        // Gone meanwhile (the viewer detached): nothing to resume.
        let Some(current) = st.relayed.get(&key).filter(|v| Arc::ptr_eq(&v.line, &r.line)) else {
            if let Ok(reply) = reply {
                close_remote_viewer(&line, &reply);
            }
            continue;
        };
        let reply = reply.ok();
        if r.automatic_input && reply.as_ref().is_some_and(|reply| !automatic_input(&line, reply)) {
            st.relayed.remove(&key);
            close_remote_viewer(&line, reply.as_ref().unwrap());
            r.conn.with(|out| out.close(here, b""));
            continue;
        }
        match reply.as_ref().and_then(|reply| reply["channel"].as_u64()) {
            Some(there) => {
                let there = there as u32;
                let terminal =
                    reply.as_ref().and_then(|r| r["terminal"]["address"].as_str()).unwrap_or(&current.terminal);
                let missed = current.active_at != was_active_at;
                let newer = missed
                    && st.relayed.values().any(|v| {
                        Arc::ptr_eq(&v.line, &line)
                            && v.terminal == terminal
                            && v.params["observe"] != true
                            && v.active_at > current.active_at
                    });
                let terminal = terminal.to_owned();
                let current = st.relayed.get_mut(&key).expect("still attached");
                current.line = line.clone();
                current.there = there;
                current.terminal = terminal;
                let changed_size =
                    current.params["cols"] != r.params["cols"] || current.params["rows"] != r.params["rows"];
                let size_control = current.params["size_control"] == true;
                current.size_pending = !size_control && changed_size;
                if current.params["display"] != r.params["display"] || size_control && changed_size {
                    let mut facts = current.params["display"].clone();
                    if size_control && changed_size {
                        facts["size"] = json!({"cols": current.params["cols"], "rows": current.params["rows"]});
                    }
                    let _ = line.frames.send(wire::encode(there, wire::FACTS, facts.to_string().as_bytes()));
                }
                // Only missed human activity can claim a negotiated stream.
                if !newer && (missed || current.size_pending) {
                    resend_size(current);
                    current.size_pending = false;
                }
            }
            None => {
                st.relayed.remove(&key);
                // A downgraded path must not deliver paints sized for the old
                // contract; any other failure still hands over what arrived.
                if lost_size_control {
                    r.conn.with(|out| out.close(here, br#"{"reason":"size_control_lost"}"#));
                } else if lost_resize {
                    r.conn.with(|out| out.close(here, b""));
                } else {
                    r.conn.with(|out| out.finish(here, b""));
                }
            }
        }
    }
}

fn resend_size(viewer: &Relayed) {
    let cols = viewer.params["cols"].as_u64().unwrap_or_default() as u16;
    let rows = viewer.params["rows"].as_u64().unwrap_or_default() as u16;
    let size = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
    let _ = viewer.line.frames.send(wire::encode(viewer.there, wire::RESIZE, &size));
}

fn close_remote_viewer(line: &Line, reply: &Value) {
    if let Some(there) = reply["channel"].as_u64() {
        lock(&line.streams).remove(&(there as u32));
        let _ = line.frames.send(wire::encode(there as u32, wire::CLOSE, b""));
    }
}

pub(super) fn automatic_input(line: &Line, reply: &Value) -> bool {
    line.features.iter().any(|f| f == "automatic_input") && reply["automatic_input"] == true
}

pub(super) fn negotiate_size(line: &Line, params: &mut Value) {
    for feature in ["size_control", "resize_notifications"] {
        if params[feature] == true && !line.features.iter().any(|f| f == feature) {
            params[feature] = false.into();
        }
    }
}

/// Opens a viewer here on a terminal there: the stream channel there is
/// relayed to a new channel on this connection, both ways.
pub async fn attach(core: &Core, conn: &Arc<Conn>, m: &Machine, mut params: Value) -> Result<Value, RpcError> {
    let line = line(core, m).await?;
    negotiate_size(&line, &mut params);
    let here = conn.new_channel();
    conn.with(|out| out.open_paused(here));
    let deadline = deadline_for(core, "terminal.attach", &params);
    match line.call_into(&m.name, "terminal.attach", params.clone(), Some(((conn.clone(), here), None)), deadline).await
    {
        Ok(mut r) => {
            let there = r["channel"].as_u64().unwrap_or_default() as u32;
            let enabled = params["observe"] == true
                && params["resize_notifications"] == true
                && r["resize_notifications"] == true;
            r["resize_notifications"] = enabled.into();
            params["resize_notifications"] = enabled.into();
            let size_control = params["size_control"] == true && r["size_control"] == true;
            r["size_control"] = size_control.into();
            params["size_control"] = size_control.into();
            r["line_changes"] = (params["line_changes"] == true).into();
            let automatic_input = automatic_input(&line, &r);
            r["automatic_input"] = automatic_input.into();
            let viewer = Relayed {
                automatic_input,
                line,
                there,
                conn: conn.clone(),
                machine: m.id.clone(),
                terminal: r["terminal"]["address"]
                    .as_str()
                    .or_else(|| params["terminal"].as_str())
                    .unwrap_or_default()
                    .into(),
                params,
                active_at: Instant::now(),
                size_pending: false,
            };
            conn.outbox().set_relayed(here, true);
            core.lock().relayed.insert((conn_key(conn), here), viewer);
            r["channel"] = here.into();
            Ok(localize(core, &m.name, &[], r))
        }
        Err(e) => {
            conn.with(|out| out.close(here, b""));
            Err(e)
        }
    }
}

/// A viewer's frame for a relayed stream goes there. False: not relayed.
pub fn relay_in(core: &Core, conn: &Arc<Conn>, here: u32, kind: u8, payload: &[u8]) -> bool {
    // Local channels never relay: their credit must not wait while output is parsed.
    if !conn.outbox().is_relayed(here) {
        return false;
    }
    let mut st = core.lock();
    let key = (conn_key(conn), here);
    if kind == wire::CLOSE {
        let Some(r) = st.relayed.remove(&key) else { return false };
        lock(&r.line.streams).remove(&r.there);
        let _ = r.line.frames.send(wire::encode(r.there, wire::CLOSE, b""));
        conn.with(|out| out.close(here, b""));
        return true;
    }
    let Some(r) = st.relayed.get_mut(&key) else { return false };
    let resize = match (kind, payload) {
        (wire::RESIZE, &[c0, c1, r0, r1]) => Some((u16::from_le_bytes([c0, c1]), u16::from_le_bytes([r0, r1]))),
        _ => None,
    }
    .filter(|&(cols, rows)| cols > 0 && rows > 0);
    if r.params["observe"] != true
        && (kind == wire::DATA && !payload.is_empty()
            || resize.is_some()
            || (kind == wire::FOCUS && payload.first() == Some(&1)))
    {
        r.active_at = Instant::now();
        if r.size_pending && resize.is_none() {
            resend_size(r);
            r.size_pending = false;
        }
    }
    // What a reattach after a dropped line brings back.
    if let Some((cols, rows)) = resize {
        r.params["cols"] = cols.into();
        r.params["rows"] = rows.into();
        r.size_pending = false;
    } else if kind == wire::FACTS
        && let Ok(mut facts) = serde_json::from_slice::<serde_json::Map<String, Value>>(payload)
    {
        if r.params["size_control"] == true
            && let Some(size) =
                facts.remove("size").and_then(|size| serde_json::from_value::<crate::holder_proto::Size>(size).ok())
            && size.cols > 0
            && size.rows > 0
        {
            r.params["cols"] = size.cols.into();
            r.params["rows"] = size.rows.into();
        }
        for (name, value) in facts.into_iter().filter(|(name, value)| name != "size" && !value.is_null()) {
            r.params["display"][name] = value;
        }
    }
    // Read here: our stream to the viewer may send more, and so may the one there to us.
    if kind == wire::CREDIT && payload.len() == 4 {
        conn.with(|out| out.credit(here, u32::from_le_bytes(payload.try_into().unwrap()) as usize));
    }
    // While the line is down this goes nowhere: typing into a gap is lost, not queued.
    let _ = r.line.frames.send(wire::encode(r.there, kind, payload));
    true
}

/// A viewer's connection closed: its relayed streams there end.
pub fn conn_gone(core: &Core, conn: &Arc<Conn>) {
    let key = conn_key(conn);
    let mut st = core.lock();
    let gone: Vec<(u32, Arc<Line>, u32)> = st
        .relayed
        .iter()
        .filter(|((k, _), _)| *k == key)
        .map(|((_, here), r)| (*here, r.line.clone(), r.there))
        .collect();
    for (here, line, there) in gone {
        st.relayed.remove(&(key, here));
        lock(&line.streams).remove(&there);
        let _ = line.frames.send(wire::encode(there, wire::CLOSE, b""));
    }
}
