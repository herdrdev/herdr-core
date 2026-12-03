//! Byte streams relayed to other cores (`net.connect` there). Unlike a
//! viewer, a byte stream is not reattached: a lost line ends it, because
//! the bytes in flight are gone and a port's protocol cannot repaint.

use super::*;

/// Byte streams here relayed there: (connection, channel here) -> the line and channel there.
pub type Piped = HashMap<(usize, u32), (Arc<Line>, u32)>;

/// The line to `m`, unless the core at its end lacks `feature`.
pub async fn carries(core: &Core, m: &Machine, feature: &str) -> Result<Arc<Line>, RpcError> {
    let line = line(core, m).await?;
    needs(&line, m, feature)?;
    Ok(line)
}

fn needs(line: &Line, m: &Machine, feature: &str) -> Result<(), RpcError> {
    if line.features.iter().any(|f| f == feature) {
        return Ok(());
    }
    Err(RpcError::new(
        "needs_update",
        format!("{}'s hc is too old for {feature}", m.name),
        format!("hc machine update {}", m.name),
    ))
}

/// Opens a byte stream there (`net.connect`, `browser.connect`) and relays
/// its channel to a new channel on `conn`.
pub async fn pipe(core: &Core, conn: &Arc<Conn>, m: &Machine, method: &str, params: Value) -> Result<Value, RpcError> {
    let line = line(core, m).await?;
    needs(&line, m, method.split('.').next().unwrap_or_default())?;
    let here = conn.new_channel();
    conn.with(|out| out.open_paused(here));
    let deadline = deadline_for(core, method, &params);
    match line.call_into(&m.name, method, params, Some(((conn.clone(), here), false)), deadline).await {
        Ok(mut r) => {
            let there = r["channel"].as_u64().unwrap_or_default() as u32;
            conn.outbox().set_relayed(here, true);
            core.lock().piped.insert((conn_key(conn), here), (line, there));
            r["channel"] = here.into();
            Ok(r)
        }
        Err(e) => {
            conn.with(|out| out.close(here, b""));
            Err(e)
        }
    }
}

/// A client's frame for a relayed byte stream goes there as it is. False: not one.
pub(super) fn relay_in(st: &State, conn: &Arc<Conn>, here: u32, kind: u8, payload: &[u8]) -> bool {
    let Some((line, there)) = st.piped.get(&(conn_key(conn), here)) else { return false };
    if kind == wire::CREDIT && payload.len() == 4 {
        conn.with(|out| out.credit(here, u32::from_le_bytes(payload.try_into().unwrap()) as usize));
    }
    let _ = line.frames.send(wire::encode(*there, kind, payload));
    true
}

/// There took bytes from us: the client here may send that many more.
pub(super) fn credit(core: &Core, line: &Line, there: u32, payload: &[u8]) {
    let sink = lock(&line.streams).get(&there).map(|s| s.sink.clone());
    let Some((conn, here)) = sink else { return };
    if core.lock().piped.contains_key(&(conn_key(&conn), here)) {
        conn.with(|out| out.control(wire::encode(here, wire::CREDIT, payload)));
    }
}

/// The stream there ended: no longer relayed here, whichever kind it was.
pub(super) fn ended(core: &Core, conn: &Arc<Conn>, here: u32) {
    let mut st = core.lock();
    st.relayed.remove(&(conn_key(conn), here));
    st.piped.remove(&(conn_key(conn), here));
}

/// The line dropped: a byte stream ends now. False: not a byte stream.
pub(super) fn lost(core: &Core, conn: &Arc<Conn>, here: u32, machine: &str) -> bool {
    if core.lock().piped.remove(&(conn_key(conn), here)).is_none() {
        return false;
    }
    let reason = json!({"reason": format!("lost the line to {machine}")}).to_string();
    conn.with(|out| out.finish(here, reason.as_bytes()));
    true
}

/// A client's connection closed: its byte streams there end.
pub(super) fn conn_gone(st: &mut State, key: usize) {
    st.piped.retain(|(k, _), (line, there)| {
        if *k != key {
            return true;
        }
        lock(&line.streams).remove(there);
        let _ = line.frames.send(wire::encode(*there, wire::CLOSE, b""));
        false
    });
}
