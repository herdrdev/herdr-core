//! Sleeping terminals: programs stopped where they are and their memory moved to
//! swap until someone uses them again.

use super::*;
use crate::runtime::State;
use tokio::sync::oneshot;

/// Moving a big program's memory to a slow disk takes a while; the holder gives up sooner.
pub(crate) const ANSWER: Duration = Duration::from_secs(45);

pub(super) async fn terminal_sleep(core: Ctx<'_>, p: TerminalParams) -> Result<SleepResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let address = crate::terminals::address(id);
    if p.caller.as_deref() == Some(&address) {
        return Err(RpcError::invalid_params("a terminal can't put itself to sleep: this call would never return"));
    }
    let report = core.set_asleep(id, true).await?;
    if !report.asleep {
        let why = report.error.unwrap_or_else(|| "it was used, or ended, before it fell asleep".into());
        return Err(RpcError::new("unavailable", format!("{address} is awake: {why}"), ""));
    }
    let (ram_before, ram_after) = report.ram.unzip();
    Ok(SleepResult { terminal: address, asleep: true, ram_before, ram_after })
}

pub(super) async fn terminal_wake(core: Ctx<'_>, p: TerminalParams) -> Result<SleepResult, RpcError> {
    let id = resolve(core, &p.terminal)?;
    let address = crate::terminals::address(id);
    let report = core.set_asleep(id, false).await?;
    if let Some(why) = report.error.filter(|_| report.asleep) {
        return Err(RpcError::new("unavailable", format!("{address} is still asleep: {why}"), ""));
    }
    Ok(SleepResult { terminal: address, asleep: report.asleep, ram_before: None, ram_after: None })
}

impl Core {
    /// Asks a terminal's holder to put it to sleep or wake it; what the holder observed.
    async fn set_asleep(&self, id: u32, asleep: bool) -> Result<proto::Asleep, RpcError> {
        let address = crate::terminals::address(id);
        let unavailable = |why: &str| RpcError::new("unavailable", format!("{address}: {why}"), "");
        let (tx, rx) = oneshot::channel();
        let request = {
            let mut st = self.lock();
            let t = &st.reg.terminals.get(&id).filter(|t| t.is_live());
            let t = t.ok_or_else(|| RpcError::new("finished", format!("{address} has finished"), ""))?;
            t.check_program()?;
            if asleep && crate::status::state(t) == Some("working") {
                let hint = format!("hc wait {address}, then try again");
                return Err(RpcError::new("unavailable", format!("{address} is working"), hint));
            }
            match st.link(id) {
                Some(link) if link.sleeps => {}
                Some(_) => return Err(unavailable("it was started by an older hc that can't put it to sleep")),
                None => return Err(unavailable("its holder is not connected")),
            }
            let request = now_ms().max(st.last_sleep_request + 1);
            st.last_sleep_request = request;
            st.sleeps.insert(request, (id, tx));
            st.link(id).expect("just found").send(&proto::json_frame(
                proto::SLEEP,
                id,
                &proto::Sleep { asleep, request },
            ));
            request
        };
        let answer = tokio::time::timeout(ANSWER, rx).await;
        self.lock().sleeps.remove(&request);
        match answer {
            Ok(Ok(report)) => Ok(report),
            Ok(Err(_)) => Err(unavailable("it ended meanwhile")),
            Err(_) => Err(unavailable("its holder did not answer")),
        }
    }

    /// Someone uses a terminal: wakes it, also when it's still falling asleep.
    /// Call before sending the input. Its record changes once the holder answers.
    pub(crate) fn wake(&self, st: &State, id: u32) {
        let falling_asleep = || st.sleeps.values().any(|(t, _)| *t == id);
        if (st.reg.terminals.get(&id).is_some_and(|t| t.asleep) || falling_asleep())
            && let Some(link) = st.link(id)
        {
            link.send(&proto::json_frame(proto::SLEEP, id, &proto::Sleep { asleep: false, request: 0 }));
        }
    }

    /// A holder says whether a terminal sleeps now.
    pub(crate) fn asleep(&self, st: &mut State, id: u32, report: proto::Asleep) {
        self.record_asleep(st, id, report.asleep);
        if let Some((_, tx)) = st.sleeps.remove(&report.request) {
            let _ = tx.send(report);
        }
    }

    pub(crate) fn record_asleep(&self, st: &mut State, id: u32, asleep: bool) {
        let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.asleep != asleep) else { return };
        t.asleep = asleep;
        self.emit(st, "sleep", id, json!({ "asleep": asleep }));
        self.save_soon();
    }
}
