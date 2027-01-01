//! `terminal.send`, `terminal.keys`, and `terminal.interrupt`: delivering input
//! and one-way handoffs to live terminals.

use super::*;

pub(super) async fn terminal_send(core: Ctx<'_>, p: SendParams) -> Result<SendResult, RpcError> {
    if p.handoff && p.wait {
        return Err(RpcError::invalid_params("handoff does not wait"));
    }
    let timeout = wait_timeout(core, p.timeout)?; // checked before anything is typed
    let id = resolve(core, &p.terminal)?;
    let mode = if p.handoff { crate::notes::Tag::Handoff } else { crate::notes::Tag::Message };
    let text = core.tagged(p.caller.as_deref(), id, &p.text, mode);
    let only_if = p.only_if.map(|w| word(&w));
    let sent = core.send(id, &text, p.force, only_if.as_deref()).await?;
    if !p.handoff
        && let Some(child) = p.caller.as_deref().and_then(crate::terminals::parse_id)
    {
        let mut st = core.lock();
        if let Some(c) = st
            .reg
            .terminals
            .get_mut(&child)
            .filter(|c| c.parent.as_deref() == Some(crate::terminals::address(id).as_str()))
        {
            c.told_parent = true;
        }
    }
    if sent.status.as_deref() == Some("working") {
        let mut st = core.lock();
        let from = p
            .caller
            .as_deref()
            .and_then(crate::terminals::parse_id)
            .and_then(|c| st.reg.terminals.get(&c))
            .map(|t| t.address.clone())
            .or_else(|| p.caller.clone().filter(|c| c.contains('/')));
        st.messages.insert(id, from);
        drop(st);
        core.changed.notify_waiters();
    }
    core.saw(p.caller.as_deref(), id);
    let released =
        if p.handoff { core.release_parent(&mut core.lock(), p.caller.as_deref(), id).then_some(true) } else { None };
    if !p.handoff
        && core.can_wait
        && let Some(caller) = &p.caller
    {
        core.lock().last_send.insert((caller.clone(), id), sent.turn);
    }
    let wait = if p.wait && sent.started == Some(false) {
        Ok(Some(core.wait_result(id, false, "not_started", None)))
    } else if p.wait {
        let spec = WaitSpec { output: None, timeout, after_turn: Some(sent.turn) };
        tokio::select! {
            biased;
            () = crate::server::request_cancelled() => Err(crate::server::cancelled()),
            result = watched(core, p.caller.clone(), id, spec) => Ok(Some(result)),
        }
    } else {
        Ok(None)
    };
    if released.is_some() {
        core.flush_saved().await?;
    } else {
        core.flush_observed().await?;
    }
    Ok(SendResult { status: sent.status, turn: sent.turn, started: sent.started, wait: wait?, released })
}

pub(super) async fn terminal_keys(core: Ctx<'_>, p: KeysParams) -> Result<KeysResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let (status, turn) = core.keys(id, &p.keys).await?;
    core.saw(p.caller.as_deref(), id);
    core.flush_observed().await?;
    Ok(KeysResult { status, turn })
}

pub(super) async fn terminal_interrupt(core: Ctx<'_>, p: InterruptParams) -> Result<InterruptResult, RpcError> {
    use crate::input::Interrupted;
    let timeout = seconds(p.timeout)?.unwrap_or(Duration::from_secs(10));
    let id = resolve(core, &p.terminal)?;
    let (outcome, key) = core.interrupt(id, timeout).await?;
    let outcome = match outcome {
        Interrupted::Stopped => "stopped",
        Interrupted::Exited => "exited",
        Interrupted::StillWorking => "still_working",
        Interrupted::Unknown => "unknown",
    };
    core.flush_observed().await?;
    Ok(InterruptResult { outcome: outcome.into(), key })
}
