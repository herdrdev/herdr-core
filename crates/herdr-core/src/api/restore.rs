//! `terminal.snapshots` and `terminal.restore`: terminals that ended because
//! their core or holder stopped, not their program, and bringing them back in
//! place on a person's request. Removing one is `terminal.rm`.

use super::*;
use crate::terminals::RESTORABLE;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, JsonSchema)]
pub struct Snapshot {
    pub address: String,
    pub name: Option<String>,
    /// The folder its program was last in.
    pub folder: String,
    /// What it ran.
    pub command: Vec<String>,
    /// holder_lost, stopped_by_restart, server_stop or host_shutdown.
    pub reason: String,
    pub ended_ms: Option<u64>,
    /// Its program saved a resume command (OSC 7577): a restore starts that instead of a shell.
    pub resumable: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct SnapshotsResult {
    /// Oldest end first.
    pub items: Vec<Snapshot>,
}

#[derive(Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RestoreRun {
    /// Start the saved resume command where there is one, else a shell.
    Resumable,
    /// A shell in its folder, always.
    None,
}

#[derive(Deserialize, JsonSchema)]
pub struct RestoreParams {
    /// Addresses from terminal.snapshots; all are restored or none.
    pub terminals: Vec<String>,
    pub run: RestoreRun,
}

#[derive(Serialize, JsonSchema)]
pub struct RestoreResult {
    /// Each terminal, live again and waiting for its program; a `restarted` event follows once it runs.
    #[schemars(with = "Vec<Public>")]
    pub items: Vec<serde_json::Value>,
}

fn restorable(t: &Terminal) -> bool {
    !t.is_live() && t.reason.as_deref().is_some_and(|r| RESTORABLE.contains(&r))
}

pub(super) async fn terminal_snapshots(core: Ctx<'_>, _: Empty) -> Result<SnapshotsResult, RpcError> {
    let st = core.lock();
    let mut items: Vec<(u64, u32, Snapshot)> = st
        .reg
        .terminals
        .values()
        .filter(|t| restorable(t))
        .map(|t| {
            let snapshot = Snapshot {
                address: t.address.clone(),
                name: t.name.clone(),
                folder: t.last_cwd.clone().unwrap_or_else(|| t.cwd.clone()),
                command: t.argv.clone(),
                reason: t.reason.clone().unwrap_or_default(),
                ended_ms: t.finished_ms,
                resumable: t.resume.as_ref().is_some_and(crate::resume::Resume::resumable),
            };
            (t.finished_ms.unwrap_or_default(), t.id(), snapshot)
        })
        .collect();
    items.sort_by_key(|(at, id, _)| (*at, *id));
    Ok(SnapshotsResult { items: items.into_iter().map(|(_, _, s)| s).collect() })
}

pub(super) async fn terminal_restore(core: Ctx<'_>, p: RestoreParams) -> Result<RestoreResult, RpcError> {
    let ids: Vec<u32> = p.terminals.iter().map(|a| resolve(core, a)).collect::<Result<_, _>>()?;
    let items = {
        let mut st = core.lock();
        not_stopping(&st)?;
        if let Some(t) = ids.iter().filter_map(|id| st.reg.terminals.get(id)).find(|t| !restorable(t)) {
            return Err(RpcError::new(
                "not_restorable",
                format!("{} did not end by a stop of its core or holder", t.address),
                "see terminal.snapshots",
            ));
        }
        let mut items = Vec::new();
        for id in &ids {
            let t = st.reg.terminals.get_mut(id).expect("checked above");
            if p.run == RestoreRun::None
                && let Some(resume) = t.resume.take()
            {
                crate::resume::remove_launch(&core.paths.state, resume.launch.as_deref());
            }
            t.state = "live".into();
            t.finished_ms = None;
            (t.holder, t.pid) = (None, None);
            (t.restoring, t.restart_after_ms, t.restart_delay_ms) = (true, 0, 0);
            items.push(serde_json::to_value(Public(t.clone())).unwrap_or_default());
        }
        core.save(&st);
        items
    };
    tokio::spawn(core.core.clone().recover_kept(false));
    Ok(RestoreResult { items })
}
